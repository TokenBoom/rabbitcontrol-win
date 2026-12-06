//! RabbitControl Windows 视频解码器（Media Foundation / D3D11VA）。
//!
//! - codec：H.264 / HEVC / AV1 都认（输入子类型见 [`input_subtype`]），按本机实际装了的
//!   解码 MFT 来——硬件解码器优先，其次系统自带的软件解码器（`AV1VideoExtension`、
//!   `HEVCVideoExtension`、`Microsoft H264 Video Decoder MFT` 这类），逐个尝试直到有一个
//!   能完成初始化，全部失败才报错。
//! - 零拷贝：`IMFDXGIDeviceManager` 绑定 [`rc_d3d11::SharedDevice`]。解出的帧拷进本解码器
//!   自有的 NV12 纹理环（4 张轮流用）——交给上层的纹理指针由解码器持有，调用方只读、
//!   不负责释放；一张纹理最早在 4 帧之后才会被改写。
//! - 低延迟：`MF_LOW_LATENCY` + `CODECAPI_AVLowLatencyMode`；异步 MFT（硬件解码器都是）
//!   按 `METransformNeedInput` / `METransformHaveOutput` 事件驱动。
//! - 2 帧深流水线（[`Decoder::submit_decode`] / [`Decoder::recv_decoded`]）：解码耗时和
//!   下一帧的到达重叠，高分辨率下单帧解码超过管线的同步预算也不会被判成解码失败。
//!   管线自己把在途上限压在 2 帧、队列满了按过期丢帧，所以解码器不按截止时间拒收：
//!   延迟由管线的有界队列兜底，连续性交给解码器。
//!
//! COM：Media Foundation 要求调用线程初始化过 COM 套间。解码器可能被移交给别的线程
//! 使用，所以按线程各做一次配对的套间初始化（线程退出时释放）。
//!
//! 显卡上的解码会话跟着 MFT 的激活对象走：解码器丢弃时调 `IMFActivate::ShutdownObject`
//! 才真正收回（`rc_win32core::mf::ActivatedMft`），只释放 `IMFTransform` 会漏。

#![deny(missing_docs)]
#![allow(unsafe_code)] // FFI 边界

mod ffmpeg;
mod ffmpeg_ffi;
pub mod probe;
mod ring;

use std::collections::VecDeque;
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_d3d11::SharedDevice;
use rc_decode::{DecodeOutput, DecodeSubmitStatus, Decoder};
use rc_encode::Codec;
use rc_types::{Error, FrameKind, Resolution, Result, Timestamp};
use ring::TextureRing;
use windows::core::{Interface, GUID, VARIANT};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVDecNumWorkerThreads, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFDXGIBuffer,
    IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample, METransformHaveOutput,
    METransformNeedInput, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoFormat_NV12, MFT_CATEGORY_VIDEO_DECODER, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MF_EVENT_FLAG_NO_WAIT, MF_EVENT_TYPE,
    MF_E_NOTACCEPTING, MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE,
    MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
};

/// 码流 → Media Foundation 输入子类型（H.264 / HEVC / AV1 三种都认）。
pub fn input_subtype(codec: Codec) -> GUID {
    match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
        Codec::Av1 => MFVideoFormat_AV1,
    }
}

/// 实际选中的解码 MFT（能力上报与诊断用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderInfo {
    /// 解的 codec。
    pub codec: Codec,
    /// MFT 的友好名称。
    pub mft: String,
    /// 硬件（驱动内）MFT；软件解码器为 `false`。
    pub hardware: bool,
    /// 异步事件驱动的 MFT（硬件解码器都是）；同步 MFT 为 `false`。
    pub asynchronous: bool,
    /// 认 D3D11 设备（绑了设备后画面直接落在显卡纹理上）。微软自家的解码器都认，
    /// 配合显卡有对应的解码档就是硬解（DXVA）——所以「是不是硬解」不能看 `hardware`，
    /// 要看这个加显卡的回答（`dxva_profiles`）。
    pub d3d11_aware: bool,
}

/// 能解这种 codec 的 DXVA 解码档（`D3D11_DECODER_PROFILE_*`），给显卡侧的能力核对用：
/// 显卡报出来的档里有其中任何一个，就说明显卡能硬解这种码流。
pub fn dxva_profiles(codec: Codec) -> &'static [GUID] {
    use windows::Win32::Graphics::Direct3D11 as d3d;
    match codec {
        Codec::H264 => &[
            d3d::D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
            d3d::D3D11_DECODER_PROFILE_H264_VLD_WITHFMOASO_NOFGT,
            d3d::D3D11_DECODER_PROFILE_H264_VLD_STEREO_PROGRESSIVE_NOFGT,
            d3d::D3D11_DECODER_PROFILE_H264_VLD_STEREO_NOFGT,
            d3d::D3D11_DECODER_PROFILE_H264_VLD_MULTIVIEW_NOFGT,
        ],
        Codec::Hevc => &[
            // 本项目只出 8 位 4:2:0 的 Main 档码流，认 Main / Main10 就够
            d3d::D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
            d3d::D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10,
        ],
        Codec::Av1 => &[
            d3d::D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0,
            d3d::D3D11_DECODER_PROFILE_AV1_VLD_PROFILE1,
            d3d::D3D11_DECODER_PROFILE_AV1_VLD_PROFILE2,
        ],
    }
}

/// 事件 / 输出轮询间隔。
const EVENT_POLL: Duration = Duration::from_millis(1);
/// 等 MFT 要输入的最长时间（它消化完上一帧就会要）。
const INPUT_WAIT: Duration = Duration::from_millis(50);
/// 同步解码（一进一出）时等输出的最长时间：关键帧首当其冲要建参考链，给得更宽。
const OUTPUT_WAIT: Duration = Duration::from_millis(50);
const OUTPUT_WAIT_KEYFRAME: Duration = Duration::from_millis(100);

thread_local! {
    /// 本线程的 COM 套间：首次使用时初始化，线程退出时配对释放。
    static THREAD_COM: rc_win32core::ComApartment = rc_win32core::ComApartment::init(
        rc_win32core::ApartmentModel::MultiThreaded,
    )
    .expect("解码线程初始化 COM 套间失败");
}

/// 保证当前线程已初始化 COM 套间。
fn ensure_com() {
    THREAD_COM.with(|_| ());
}

/// MF 解码器配置。
#[derive(Debug, Clone, Copy)]
pub struct MfDecoderConfig {
    /// 码流编解码器。
    pub codec: Codec,
    /// 协商出来的画面尺寸（控制端的管线配置）。
    ///
    /// 两个商店解码扩展认死理：`HEVCVideoExtension` 要输入类型带 `MF_MT_FRAME_SIZE`，
    /// `AV1VideoExtension` 给的输出类型不带尺寸、要应用补上——不带就报
    /// `MF_E_ATTRIBUTENOTFOUND` / `MF_E_INVALIDMEDIATYPE`，根本配不起来。这只是声明值：
    /// 首帧之后解码器按码流里的真实尺寸要求重设输出类型（`MF_E_TRANSFORM_STREAM_CHANGE`）。
    pub frame_size: Resolution,
    /// 支持的最大分辨率（保留给后续的分辨率校验；当前不限制）。
    pub max_resolution: Resolution,
    /// 把解码器限成单线程（能力探测用）：解码的 CPU 开销全落在调用线程上，实测才量得准。
    /// 支持这个设置的解码器才会生效，其余的本来就只在调用线程上解。
    pub single_thread: bool,
}

impl Default for MfDecoderConfig {
    fn default() -> Self {
        Self {
            codec: Codec::H264,
            frame_size: Resolution::new(1920, 1080),
            max_resolution: Resolution::new(4096, 4096),
            single_thread: false,
        }
    }
}

/// Windows 视频解码器（封装 Media Foundation 与 FFmpeg D3D11VA 双后端）。
pub struct MfDecoder {
    backend: DecoderBackend,
}

enum DecoderBackend {
    MediaFoundation(Box<InnerMfDecoder>),
    Ffmpeg(Box<ffmpeg::FfmpegDecoder>),
}

/// Media Foundation 硬件解码器内部实现。
struct InnerMfDecoder {
    codec: Codec,
    info: DecoderInfo,
    /// 声明给解码器的画面尺寸（见 [`MfDecoderConfig::frame_size`]）。
    frame_size: Resolution,
    /// 画面尺寸：输出类型里的 `MF_MT_FRAME_SIZE`（首帧后重新协商时更新）。显卡解码器常按
    /// 16 行对齐分配输出纹理（1080p → 1920×1088），**不能用纹理尺寸当画面尺寸**：渲染器
    /// 按它做 letterbox，HUD、静止补帧的校验也都拿它当帧尺寸。
    picture_size: Option<(u32, u32)>,
    /// 异步 MFT 的事件队列；同步 MFT 为 `None`。
    events: Option<IMFMediaEventGenerator>,
    /// MFT 本体与它的激活对象。声明在事件队列之后：队列先释放，轮到它时才调
    /// `ShutdownObject` 收回显卡上的解码会话（不调会漏，见 `rc_win32core::mf` 模块文档）。
    mft: rc_win32core::mf::ActivatedMft,
    /// 等待某类事件时顺手取到的其它事件，按原顺序留待后续使用。
    queued_events: VecDeque<MF_EVENT_TYPE>,
    /// 解码帧落地用的 NV12 纹理环（尺寸变化时重建）。
    ring: TextureRing,
    waiting_keyframe: bool,
    /// 流水线解码：已提交、尚未被领走的帧 token（FIFO，与解码顺序一致）。
    in_flight: VecDeque<u64>,
    /// 已解出、尚未被领走的画面，与 `in_flight` 队首一一对应。
    ready: VecDeque<DecodeOutput>,
    /// 解码器限成单线程（见 [`MfDecoderConfig::single_thread`]）。
    single_thread: bool,
    /// Media Foundation 运行时引用（全进程配对 `MFStartup` / `MFShutdown`）。
    mf_guard: Option<rc_win32core::mf::MfGuard>,
}

// COM 指针只在一次调用的线程上使用；Send 为满足 Decoder 契约的一次性移交。
unsafe impl Send for InnerMfDecoder {}

fn mfw(e: windows::core::Error) -> Error {
    Error::InvalidConfig(format!("{e:?}"))
}

fn invalid(context: &str) -> impl Fn(windows::core::Error) -> Error + '_ {
    move |e| {
        tracing::warn!("[decoder] {context}：{e}");
        Error::InvalidConfig(format!("{context}：{e}"))
    }
}

/// 画面尺寸：输出类型的 `MF_MT_FRAME_SIZE`，再和最小显示光圈取交集（有的解码器把帧尺寸报成
/// 对齐后的尺寸，可见区域在光圈里）。读不到、或者尺寸为 0，返回 `None`，调用方退回纹理尺寸。
fn picture_size_of(media_type: &IMFMediaType) -> Option<(u32, u32)> {
    // SAFETY: 媒体类型有效；光圈的值是 16 字节的 MFVideoArea（两个 MFOffset 共 8 字节 + SIZE 8 字节），
    // 按裸字节读
    unsafe {
        let size = media_type.GetUINT64(&MF_MT_FRAME_SIZE).ok()?;
        let (mut width, mut height) = ((size >> 32) as u32, size as u32);
        let mut area = [0u8; 16];
        if media_type
            .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None)
            .is_ok()
        {
            // SIZE { cx: i32, cy: i32 } 在偏移 8 起
            let extent = |from: usize| {
                i32::from_le_bytes([area[from], area[from + 1], area[from + 2], area[from + 3]])
            };
            let (cx, cy) = (extent(8), extent(12));
            if cx > 0 && cy > 0 {
                width = width.min(cx as u32);
                height = height.min(cy as u32);
            }
        }
        (width > 0 && height > 0).then_some((width, height))
    }
}

impl MfDecoder {
    /// 构造解码器。HEVC/AV1 优先使用 FFmpeg D3D11VA，H.264 优先使用 Media Foundation，
    /// 任一路径不可用时自动回退至另一后端。
    pub fn new(cfg: MfDecoderConfig) -> Result<Self> {
        rc_win32core::enable_high_res_timer();
        let _setup = rc_win32core::mf::lock_transform_setup();
        Self::new_locked(cfg)
    }

    /// 构造解码器本体（调用方需已持有建立锁）。
    pub(crate) fn new_locked(cfg: MfDecoderConfig) -> Result<Self> {
        let backend = match cfg.codec {
            Codec::Hevc | Codec::Av1 => match ffmpeg::FfmpegDecoder::new(cfg) {
                Ok(dec) => DecoderBackend::Ffmpeg(Box::new(dec)),
                Err(ff_err) => {
                    tracing::debug!(
                        "[decoder] {:?} FFmpeg 解码器不可用，回退 Media Foundation：{ff_err}",
                        cfg.codec
                    );
                    DecoderBackend::MediaFoundation(Box::new(InnerMfDecoder::new_locked(cfg)?))
                }
            },
            Codec::H264 => match InnerMfDecoder::new_locked(cfg) {
                Ok(dec) => DecoderBackend::MediaFoundation(Box::new(dec)),
                Err(mf_err) => match ffmpeg::FfmpegDecoder::new(cfg) {
                    Ok(dec) => {
                        tracing::info!(
                            "[decoder] H.264 Media Foundation 不可用，已回退 FFmpeg：{mf_err}"
                        );
                        DecoderBackend::Ffmpeg(Box::new(dec))
                    }
                    Err(_) => return Err(mf_err),
                },
            },
        };
        Ok(Self { backend })
    }

    /// 实际选中的解码器信息。
    pub fn info(&self) -> &DecoderInfo {
        match &self.backend {
            DecoderBackend::MediaFoundation(dec) => dec.info(),
            DecoderBackend::Ffmpeg(dec) => dec.info(),
        }
    }

    pub(crate) fn used_hw_surface(&self) -> bool {
        match &self.backend {
            DecoderBackend::MediaFoundation(_) => false,
            DecoderBackend::Ffmpeg(dec) => dec.used_hw_surface(),
        }
    }
}

impl InnerMfDecoder {
    fn new_locked(cfg: MfDecoderConfig) -> Result<Self> {
        let input_subtype = input_subtype(cfg.codec);
        ensure_com();
        let mf_guard = rc_win32core::mf::MfGuard::startup().map_err(Error::InvalidConfig)?;
        let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
        let _ = cfg.max_resolution;

        let candidates = rc_win32core::mf::enumerate_transforms(
            MFT_CATEGORY_VIDEO_DECODER,
            Some(input_subtype),
            Some(MFVideoFormat_NV12),
            rc_win32core::mf::enum_all_sorted(),
        )
        .map_err(|err| Error::InvalidConfig(format!("{:?} 解码 MFT 枚举失败：{err}", cfg.codec)))?;
        tracing::debug!(
            "[decoder] {:?} 候选解码 MFT：{}",
            cfg.codec,
            candidates
                .iter()
                .map(|(info, _)| info.friendly_name.as_str())
                .collect::<Vec<_>>()
                .join(" / ")
        );
        let mut last_error = Error::InvalidConfig(format!("未找到 {:?} 解码 MFT", cfg.codec));
        for (info, activate) in candidates {
            let mft = match rc_win32core::mf::ActivatedMft::activate(activate) {
                Ok(mft) => mft,
                Err(err) => {
                    tracing::debug!("[decoder] 跳过 {:?} 候选：{err}", cfg.codec);
                    continue;
                }
            };
            let mut decoder = Self {
                codec: cfg.codec,
                frame_size: cfg.frame_size,
                picture_size: None,
                info: DecoderInfo {
                    codec: cfg.codec,
                    mft: info.friendly_name.clone(),
                    hardware: info.hardware,
                    asynchronous: false,
                    d3d11_aware: false,
                },
                events: None,
                mft,
                queued_events: VecDeque::new(),
                ring: TextureRing::new(Arc::clone(&shared)),
                waiting_keyframe: true,
                in_flight: VecDeque::new(),
                ready: VecDeque::new(),
                single_thread: cfg.single_thread,
                mf_guard: None,
            };
            match decoder.setup() {
                Ok(()) => {
                    decoder.info.asynchronous = decoder.events.is_some();
                    tracing::info!(
                        "[decoder] 选用解码 MFT：{}（{} · {}）",
                        decoder.info.mft,
                        if decoder.info.hardware {
                            "硬件"
                        } else {
                            "软件"
                        },
                        if decoder.info.asynchronous {
                            "异步事件驱动"
                        } else {
                            "同步"
                        }
                    );
                    decoder.mf_guard = Some(mf_guard);
                    return Ok(decoder);
                }
                Err(err) => {
                    tracing::warn!("[decoder] {} 不可用：{err}", info.friendly_name);
                    last_error = err;
                }
            }
        }
        Err(last_error)
    }

    /// 实际选中的解码 MFT。
    pub fn info(&self) -> &DecoderInfo {
        &self.info
    }

    /// 把枚举出的 MFT 配置到可以开始解码：异步解锁、低延迟、D3D 设备、输入输出类型。
    fn setup(&mut self) -> Result<()> {
        unsafe {
            let attributes = self
                .mft
                .transform()
                .GetAttributes()
                .map_err(invalid("读取 MFT 属性失败"))?;
            let asynchronous = attributes
                .GetUINT32(&MF_TRANSFORM_ASYNC)
                .map(|value| value != 0)
                .unwrap_or(false);
            if asynchronous {
                // 硬件解码 MFT 是异步 MFT，必须解锁后才能设置类型 / 处理消息
                attributes
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                    .map_err(invalid("异步 MFT 解锁失败"))?;
                self.events = Some(
                    self.mft
                        .transform()
                        .cast::<IMFMediaEventGenerator>()
                        .map_err(invalid("异步 MFT 没有事件队列"))?,
                );
            }
            self.info.d3d11_aware = attributes
                .GetUINT32(&MF_SA_D3D11_AWARE)
                .map(|value| value != 0)
                .unwrap_or(false);
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            if let Ok(codec) = self.mft.transform().cast::<ICodecAPI>() {
                let _ = codec.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
                if self.single_thread {
                    // 能力探测用：限成单线程，解码的 CPU 开销就全落在调用线程上，量得准
                    let _ = codec.SetValue(&CODECAPI_AVDecNumWorkerThreads, &VARIANT::from(1u32));
                }
            }

            let mut manager = None;
            let mut token = 0u32;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)
                .map_err(invalid("DXGIDeviceManager 失败"))?;
            let manager = manager.ok_or_else(|| Error::InvalidConfig("未返回设备管理器".into()))?;
            manager
                .ResetDevice(&self.ring.shared().device(), token)
                .map_err(invalid("ResetDevice 失败"))?;
            self.mft
                .transform()
                .ProcessMessage(
                    MFT_MESSAGE_SET_D3D_MANAGER,
                    Interface::as_raw(&manager) as usize,
                )
                .map_err(invalid("SET_D3D_MANAGER 失败"))?;

            // 输入类型：按 codec（解码器：输入先于输出协商）
            let in_type: IMFMediaType = MFCreateMediaType().map_err(invalid("创建输入类型失败"))?;
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(invalid("设置输入主类型失败"))?;
            in_type
                .SetGUID(&MF_MT_SUBTYPE, &input_subtype(self.codec))
                .map_err(invalid("设置输入子类型失败"))?;
            in_type
                .SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    (u64::from(self.frame_size.width) << 32) | u64::from(self.frame_size.height),
                )
                .map_err(invalid("设置输入画面尺寸失败"))?;
            self.mft
                .transform()
                .SetInputType(0, &in_type, 0)
                .map_err(invalid("SetInputType 失败"))?;
            self.set_nv12_output_type()?;

            self.mft
                .transform()
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(invalid("通告流开始失败"))?;
            self.mft
                .transform()
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(invalid("通告开始推流失败"))?;
        }
        Ok(())
    }

    /// 从 MFT 自报的可用输出类型里选 NV12 并设置（盲设新类型会被拒绝）。
    fn set_nv12_output_type(&mut self) -> Result<()> {
        let set = 'found: {
            for index in 0..16u32 {
                // SAFETY: MFT 有效；枚举到的类型只在本轮循环内使用
                let available =
                    match unsafe { self.mft.transform().GetOutputAvailableType(0, index) } {
                        Ok(available) => available,
                        Err(_) => break 'found None, // 枚举结束
                    };
                // SAFETY: 媒体类型有效
                let is_nv12 = unsafe {
                    available
                        .GetGUID(&MF_MT_SUBTYPE)
                        .map(|subtype| subtype == MFVideoFormat_NV12)
                        .unwrap_or(false)
                };
                if !is_nv12 {
                    continue;
                }
                unsafe {
                    // 输出类型不带尺寸（AV1VideoExtension）：按声明尺寸补上，
                    // 首帧后它还会按真实尺寸要求重设
                    let declared = available.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
                    if declared == 0 {
                        available
                            .SetUINT64(
                                &MF_MT_FRAME_SIZE,
                                (u64::from(self.frame_size.width) << 32)
                                    | u64::from(self.frame_size.height),
                            )
                            .map_err(invalid("补输出画面尺寸失败"))?;
                    }
                    self.mft
                        .transform()
                        .SetOutputType(0, &available, 0)
                        .map_err(invalid("SetOutputType 失败"))?;
                }
                break 'found Some(available);
            }
            None
        };
        let Some(media_type) = set else {
            return Err(Error::InvalidConfig("解码器未提供 NV12 输出类型".into()));
        };
        // 画面尺寸记下来：拷进纹理环时只拷画面那一块（见 `copy_to_ring`）
        self.picture_size = picture_size_of(&media_type);
        Ok(())
    }

    /// 等到指定类型的 MFT 事件；其它事件按序留存。超时返回 `Error::Timeout`。
    fn wait_event(&mut self, want: MF_EVENT_TYPE, limit: Instant) -> Result<()> {
        let Some(events) = self.events.clone() else {
            return Ok(());
        };
        let mut wait_start: Option<Instant> = None;
        loop {
            if let Some(position) = self.queued_events.iter().position(|kind| *kind == want) {
                self.queued_events.remove(position);
                return Ok(());
            }
            match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    let kind = unsafe { event.GetType() }.map_err(invalid("取事件类型失败"))?;
                    let kind = MF_EVENT_TYPE(kind as i32);
                    if kind == want {
                        return Ok(());
                    }
                    // 不能丢：等待输出期间到达的 NeedInput 等事件后面还要用
                    self.queued_events.push_back(kind);
                }
                Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    let now = Instant::now();
                    if now >= limit {
                        return Err(Error::Timeout(INPUT_WAIT));
                    }
                    let start = *wait_start.get_or_insert(now);
                    // 前 300 微秒短让出，覆盖显卡硬件帧常见完成窗口后再睡眠，避免切核延迟
                    if now.saturating_duration_since(start) < Duration::from_micros(300) {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(EVENT_POLL);
                    }
                }
                Err(err) => {
                    return Err(invalid("事件等待失败")(err));
                }
            }
        }
    }

    /// 没等到输出时的结果：还没解出过关键帧就继续等关键帧，否则就是「这一帧没画面」。
    fn no_output(&self) -> DecodeOutput {
        if self.waiting_keyframe {
            DecodeOutput::NeedKeyframe
        } else {
            DecodeOutput::Nothing
        }
    }

    /// 喂一帧码流给 MFT。等关键帧期间拒收 P 帧，返回 `Ok(false)`。
    fn feed(&mut self, data: &[u8], kind: FrameKind, limit: Instant) -> Result<bool> {
        if data.is_empty() {
            return Ok(false);
        }
        if kind == FrameKind::Idr {
            self.waiting_keyframe = false;
        } else if self.waiting_keyframe {
            return Ok(false);
        }
        ensure_com();
        unsafe {
            let buffer = MFCreateMemoryBuffer(data.len() as u32).map_err(mfw)?;
            let mut destination: *mut u8 = ptr::null_mut();
            // Lock 的两个长度都是出参：`pcbMaxLength` 是缓冲区容量，`pcbCurrentLength`
            // 是已填充长度（新建缓冲为 0）。取错成后者会让第一帧就误报「缓冲不足」。
            let mut capacity = 0u32;
            buffer
                .Lock(&mut destination, Some(&mut capacity), None)
                .map_err(mfw)?;
            if (data.len() as u32) > capacity || destination.is_null() {
                let _ = buffer.Unlock();
                return Err(Error::InvalidConfig("输入样本缓冲不足".into()));
            }
            ptr::copy_nonoverlapping(data.as_ptr(), destination, data.len());
            buffer.SetCurrentLength(data.len() as u32).map_err(mfw)?;
            buffer.Unlock().map_err(mfw)?;
            let sample: IMFSample = MFCreateSample().map_err(mfw)?;
            sample.AddBuffer(&buffer).map_err(mfw)?;

            // 异步 MFT 必须等到 NeedInput 才能喂，否则被拒收
            if self.events.is_some() {
                self.wait_event(METransformNeedInput, Instant::now() + INPUT_WAIT)?;
            }
            match self.mft.transform().ProcessInput(0, &sample, 0) {
                Ok(()) => {}
                Err(err) if err.code() == MF_E_NOTACCEPTING => {
                    // 同步解码器在上一帧输出没取走时会拒收：先把在途的输出收进 `ready` 再试一次
                    let drained = !self.in_flight.is_empty() && self.collect_output(limit)?;
                    if !drained {
                        return Err(invalid("ProcessInput 失败")(err));
                    }
                    self.mft
                        .transform()
                        .ProcessInput(0, &sample, 0)
                        .map_err(invalid("ProcessInput 重试失败"))?;
                }
                Err(err) => return Err(invalid("ProcessInput 失败")(err)),
            }
        }
        Ok(true)
    }

    /// 等到并取出一帧输出放进 `ready`；到 `limit` 仍没有返回 `Ok(false)`。
    fn collect_output(&mut self, limit: Instant) -> Result<bool> {
        loop {
            if self.events.is_some() {
                match self.wait_event(METransformHaveOutput, limit) {
                    Ok(()) => {}
                    Err(err) if !err.is_fatal() => return Ok(false),
                    Err(err) => return Err(err),
                }
            }
            match self.take_output()? {
                Some(output) => {
                    self.ready.push_back(output);
                    return Ok(true);
                }
                // 同步 MFT 未喂入新帧不会自行产出输出，直接返回免除无效轮询等待
                None if self.events.is_some() && Instant::now() < limit => {
                    std::thread::sleep(EVENT_POLL)
                }
                None => return Ok(false),
            }
        }
    }

    /// 领走最早的一帧输出及其 token。
    fn take_ready(&mut self) -> Result<(u64, DecodeOutput)> {
        let token = self
            .in_flight
            .pop_front()
            .ok_or_else(|| Error::InvalidConfig("解码输出没有对应的在途帧".into()))?;
        let output = self
            .ready
            .pop_front()
            .ok_or_else(|| Error::InvalidConfig("在途帧没有解码输出".into()))?;
        Ok((token, output))
    }

    /// 向 MFT 要一帧输出并拷进纹理环；`Ok(None)` 表示暂时没有可取的输出。
    fn take_output(&mut self) -> Result<Option<DecodeOutput>> {
        loop {
            let mut out = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            let result = unsafe {
                self.mft
                    .transform()
                    .ProcessOutput(0, std::slice::from_mut(&mut out), &mut status)
            };
            match result {
                Ok(()) => {
                    // pSample 是 ManuallyDrop：取出后由 sample 独占，避免双重释放
                    let sample: Option<IMFSample> =
                        unsafe { std::mem::ManuallyDrop::take(&mut out.pSample) };
                    let Some(sample) = sample else {
                        return Err(Error::InvalidConfig("解码 MFT 未返回样本".into()));
                    };
                    let (texture, width, height) = unsafe { self.copy_to_ring(&sample)? };
                    if width == 0 || height == 0 {
                        continue;
                    }
                    self.waiting_keyframe = false;
                    return Ok(Some(DecodeOutput::Frame(rc_decode::DecodedFrame {
                        // 纹理由纹理环持有：只交出借用指针，不转移引用计数
                        texture: rc_capture::FrameTexture::D3D11(Interface::as_raw(&texture)),
                        // 管线记延迟用的是自己的会话时钟，这里只是解码器本地的完成时刻
                        decode_done_ts: Timestamp(rc_win32core::host_time_us() as u32),
                        width,
                        height,
                    })));
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // 首帧之后 MFT 才知道真实尺寸，要求重新协商输出类型
                    self.set_nv12_output_type()?;
                }
                Err(err) => {
                    return Err(invalid("ProcessOutput 失败")(err));
                }
            }
        }
    }

    /// 把解码样本的 D3D11 纹理拷进纹理环的下一张（子资源下标取自样本），返回这张纹理。
    ///
    /// 安全性：样本缓冲经 `IMFDXGIBuffer` 取出的纹理引用在拷贝期间保持存活。
    unsafe fn copy_to_ring(&mut self, sample: &IMFSample) -> Result<(ID3D11Texture2D, u32, u32)> {
        let buffer = sample
            .GetBufferByIndex(0)
            .map_err(invalid("取解码样本缓冲失败"))?;
        let Ok(dxgi_buffer) = buffer.cast::<IMFDXGIBuffer>() else {
            // 软件解码器可能直接给系统内存里的 NV12（没经 D3D11）：上传到纹理环
            return self.upload_from_memory(&buffer);
        };
        let mut source: Option<ID3D11Texture2D> = None;
        dxgi_buffer
            .GetResource(
                &ID3D11Texture2D::IID,
                &mut source as *mut _ as *mut *mut core::ffi::c_void,
            )
            .map_err(invalid("GetResource 失败"))?;
        let source = source.ok_or_else(|| Error::InvalidConfig("GetResource 未返回".into()))?;
        let subresource = dxgi_buffer
            .GetSubresourceIndex()
            .map_err(invalid("GetSubresourceIndex 失败"))?;

        // 画面尺寸以输出类型为准，只拷画面那一块。显卡解码器常按 16 行对齐分配输出纹理
        // （微软的 H.264 解码器解 1080p 给的是 1920×1088），按纹理尺寸拷会把底下对齐出来的
        // 几行也当成画面：渲染器按帧尺寸做 letterbox，整幅会被压扁、底部多出几行。
        // 没拿到输出类型的尺寸（或它比纹理还大）就退回纹理尺寸
        let (texture_width, texture_height) = TextureRing::texture_size(&source);
        let (width, height) = self
            .picture_size
            .map(|(width, height)| (width.min(texture_width), height.min(texture_height)))
            .unwrap_or((texture_width, texture_height));
        let target = self
            .ring
            .copy_subresource(&source, subresource, width, height)?;
        Ok((target, width, height))
    }

    /// 解码样本落在系统内存里（不经 D3D11 的软件解码器）：按输出类型里的尺寸与行距
    /// 把 NV12 两个平面原样上传到纹理环。MF 的 NV12 缓冲 Y 平面在前、UV 平面紧随其后、
    /// 行距相同，正好是 `UpdateSubresource` 对平面格式要求的排布。
    ///
    /// 安全性：`Lock` 期间指针有效，拷完立刻 `Unlock`；缓冲在函数内一直被 `sample` 持有。
    unsafe fn upload_from_memory(
        &mut self,
        buffer: &IMFMediaBuffer,
    ) -> Result<(ID3D11Texture2D, u32, u32)> {
        let (width, height, stride) = self.output_frame_layout()?;
        if stride <= 0 {
            return Err(Error::InvalidConfig(format!(
                "解码器输出行距 {stride}（自下而上），暂不支持"
            )));
        }
        let mut data: *mut u8 = ptr::null_mut();
        let mut capacity = 0u32;
        let mut current = 0u32;
        buffer
            .Lock(&mut data, Some(&mut capacity), Some(&mut current))
            .map_err(invalid("锁定解码样本缓冲失败"))?;
        let needed = stride as usize * height as usize * 3 / 2;
        if data.is_null() || (current as usize) < needed {
            let _ = buffer.Unlock();
            return Err(Error::InvalidConfig(format!(
                "解码样本缓冲太小：要 {needed} 字节，只有 {current}"
            )));
        }
        let uploaded = self
            .ring
            .upload_nv12_packed(data, stride as u32, width, height);
        buffer.Unlock().map_err(invalid("解锁解码样本缓冲失败"))?;
        let target = uploaded?;
        Ok((target, width, height))
    }

    /// 输出类型里的（宽，高，行距）；行距没写按宽度算。
    fn output_frame_layout(&self) -> Result<(u32, u32, i32)> {
        let media_type = unsafe { self.mft.transform().GetOutputCurrentType(0) }
            .map_err(invalid("读取输出类型失败"))?;
        let (size, stride) = unsafe {
            (
                media_type
                    .GetUINT64(&MF_MT_FRAME_SIZE)
                    .map_err(invalid("输出类型没有帧尺寸"))?,
                // 行距没写按宽度算
                media_type
                    .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                    .map_or(0, |value| value as i32),
            )
        };
        let (width, height) = ((size >> 32) as u32, size as u32);
        Ok((
            width,
            height,
            if stride == 0 { width as i32 } else { stride },
        ))
    }
}

impl InnerMfDecoder {
    fn decode(
        &mut self,
        data: &[u8],
        kind: FrameKind,
        _deadline_ts: Timestamp,
    ) -> Result<DecodeOutput> {
        let limit = Instant::now()
            + if kind == FrameKind::Idr {
                OUTPUT_WAIT_KEYFRAME
            } else {
                OUTPUT_WAIT
            };
        if !self.feed(data, kind, limit)? {
            return Ok(self.no_output());
        }
        self.in_flight.push_back(0);
        // 同步路径没有流水线缓冲：这一帧没在预算内解出、队列里又没有更早解好的画面，
        // 才算「没画面」；token 留在队列里，随下一帧一起按先进先出领走。
        if !self.collect_output(limit)? && self.ready.is_empty() {
            return Ok(self.no_output());
        }
        self.take_ready().map(|(_, output)| output)
    }

    fn needs_keyframe(&self) -> bool {
        self.waiting_keyframe
    }

    fn flush(&mut self) -> Result<()> {
        unsafe {
            self.mft
                .transform()
                .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)
                .map_err(invalid("冲刷解码器失败"))?;
            // 异步 MFT 冲刷后停在「流未开始」状态，要重新通告才开始发 NeedInput
            if self.events.is_some() {
                self.mft
                    .transform()
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                    .map_err(invalid("重新通告流开始失败"))?;
            }
        }
        self.queued_events.clear();
        self.in_flight.clear();
        self.ready.clear();
        self.waiting_keyframe = true;
        Ok(())
    }

    fn supports_pipelined_decode(&self) -> bool {
        // 仅异步事件驱动 MFT 走多帧在途流水线，同步 MFT 走单帧同步解码
        self.events.is_some()
    }

    fn submit_decode(
        &mut self,
        token: u64,
        data: &[u8],
        kind: FrameKind,
        _deadline_ts: Timestamp,
    ) -> Result<DecodeSubmitStatus> {
        if !self.feed(data, kind, Instant::now() + INPUT_WAIT)? {
            return Ok(DecodeSubmitStatus::NeedKeyframe);
        }
        self.in_flight.push_back(token);
        Ok(DecodeSubmitStatus::Submitted)
    }

    fn recv_decoded(&mut self, timeout: Duration) -> Result<Option<(u64, Result<DecodeOutput>)>> {
        if self.in_flight.is_empty() {
            return Ok(None);
        }
        // 队首还没解出就等它；已经解好的立刻领走，不看 timeout
        if self.ready.is_empty() && !self.collect_output(Instant::now() + timeout)? {
            return Ok(None);
        }
        let (token, output) = self.take_ready()?;
        Ok(Some((token, Ok(output))))
    }

    fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }
}

impl Decoder for MfDecoder {
    fn decode(
        &mut self,
        data: &[u8],
        kind: FrameKind,
        deadline_ts: Timestamp,
    ) -> Result<DecodeOutput> {
        match &mut self.backend {
            DecoderBackend::MediaFoundation(dec) => dec.decode(data, kind, deadline_ts),
            DecoderBackend::Ffmpeg(dec) => dec.decode(data, kind),
        }
    }

    fn needs_keyframe(&self) -> bool {
        match &self.backend {
            DecoderBackend::MediaFoundation(dec) => dec.needs_keyframe(),
            DecoderBackend::Ffmpeg(dec) => dec.needs_keyframe(),
        }
    }

    fn flush(&mut self) -> Result<()> {
        match &mut self.backend {
            DecoderBackend::MediaFoundation(dec) => dec.flush(),
            DecoderBackend::Ffmpeg(dec) => dec.flush(),
        }
    }

    fn supports_pipelined_decode(&self) -> bool {
        match &self.backend {
            DecoderBackend::MediaFoundation(dec) => dec.supports_pipelined_decode(),
            DecoderBackend::Ffmpeg(_) => false,
        }
    }

    fn submit_decode(
        &mut self,
        token: u64,
        data: &[u8],
        kind: FrameKind,
        deadline_ts: Timestamp,
    ) -> Result<DecodeSubmitStatus> {
        match &mut self.backend {
            DecoderBackend::MediaFoundation(dec) => {
                dec.submit_decode(token, data, kind, deadline_ts)
            }
            DecoderBackend::Ffmpeg(_) => Err(Error::InvalidConfig(
                "FFmpeg 同步解码器不支持流水线提交".into(),
            )),
        }
    }

    fn recv_decoded(&mut self, timeout: Duration) -> Result<Option<(u64, Result<DecodeOutput>)>> {
        match &mut self.backend {
            DecoderBackend::MediaFoundation(dec) => dec.recv_decoded(timeout),
            DecoderBackend::Ffmpeg(_) => Ok(None),
        }
    }

    fn in_flight_count(&self) -> usize {
        match &self.backend {
            DecoderBackend::MediaFoundation(dec) => dec.in_flight_count(),
            DecoderBackend::Ffmpeg(_) => 0,
        }
    }
}

/// 构造解码器。
pub fn new_decoder(cfg: MfDecoderConfig) -> Result<MfDecoder> {
    MfDecoder::new(cfg)
}

/// 这个 codec 在本机能不能解码：把解码器真正配起来（选 MFT、设类型、绑设备）再拆掉。
///
/// 成功返回实际选中的 MFT。能力上报以它为准——装了 `AV1VideoExtension` 才算能解 AV1，
/// 不按型号猜。声明尺寸按 [`MfDecoderConfig::frame_size`] 的默认值。
pub fn probe_decoder(codec: Codec) -> Result<DecoderInfo> {
    probe_decoder_at(codec, MfDecoderConfig::default().frame_size)
}

/// 同 [`probe_decoder`]，按指定的画面尺寸去配——能力探测用它从高档往低档逐级试。
pub fn probe_decoder_at(codec: Codec, frame_size: Resolution) -> Result<DecoderInfo> {
    let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
        .map_err(Error::InvalidConfig)?;
    // 整个探测期间持有 MFT 建立锁（建 → 配 → 销毁）：守卫声明在最前面，最后才释放
    let _setup = rc_win32core::mf::lock_transform_setup();
    let decoder = MfDecoder::new_locked(MfDecoderConfig {
        codec,
        frame_size,
        ..MfDecoderConfig::default()
    })?;
    Ok(decoder.info().clone())
}

/// 显卡能硬解这种码流的最高分辨率：在 `ladder`（高档在前）里找第一个满足两件事的尺寸——
/// 显卡有对应的 DXVA 解码档（[`dxva_profiles`]），并且在该尺寸下真建得出硬件解码器
/// （[`SharedDevice::can_create_video_decoder`]）。都不满足返回 `None`，那就是只能软解。
///
/// Media Foundation 的解码 MFT 绑了 D3D11 设备后就走这些档。`info` 是实际选中的解码 MFT
/// 的 [`DecoderInfo`]：它得认 D3D11 设备（`d3d11_aware`），否则显卡再行也用不上。
pub fn gpu_decode_ceiling(
    codec: Codec,
    info: &DecoderInfo,
    device: &SharedDevice,
    ladder: &[Resolution],
) -> Option<Resolution> {
    if !info.d3d11_aware {
        return None;
    }
    let supported = device.video_decoder_profiles();
    let profiles: Vec<GUID> = dxva_profiles(codec)
        .iter()
        .filter(|profile| supported.contains(profile))
        .copied()
        .collect();
    ladder.iter().copied().find(|size| {
        profiles
            .iter()
            .any(|profile| device.can_create_video_decoder(profile, size.width, size.height))
    })
}

/// 真解一段码流量出来的数：`calls` 是解出的帧数，判定用 [`ThreadWork::runs_off_cpu`]。
pub type DecodeMeasure = rc_win32core::thread::ThreadWork;

/// 实测解码统计结果，包含线程耗时与是否产出 D3D11 硬件表面。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecodeProbeMeasure {
    /// 实测线程墙钟与 CPU 耗时统计。
    pub work: DecodeMeasure,
    /// 解码过程中实际产出了 D3D11 硬件解码表面。
    pub hw_surface: bool,
}

/// 真解一段码流并记录耗时与硬件表面使用情况（见 [`measure_decode`]）。
pub fn measure_decode_detail(
    codec: Codec,
    frame_size: Resolution,
    stream: &[(Vec<u8>, bool)],
) -> Result<DecodeProbeMeasure> {
    let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
        .map_err(Error::InvalidConfig)?;
    // 整段解码期间持有 MFT 建立锁；守卫声明在最前面，最后才释放
    let _setup = rc_win32core::mf::lock_transform_setup();
    let mut decoder = MfDecoder::new_locked(MfDecoderConfig {
        codec,
        frame_size,
        single_thread: true,
        ..MfDecoderConfig::default()
    })?;
    let mut measure = DecodeMeasure::default();
    for (data, keyframe) in stream {
        let kind = if *keyframe {
            FrameKind::Idr
        } else {
            FrameKind::P
        };
        let cpu_started = rc_win32core::thread_cpu_time();
        let wall_started = Instant::now();
        let output = decoder.decode(data, kind, Timestamp(0))?;
        // 解出一帧才算一次调用；没画面的那几次（解码器攒着没吐）不计入
        if matches!(output, DecodeOutput::Frame(_)) {
            measure.add(
                wall_started.elapsed(),
                rc_win32core::thread_cpu_time().saturating_sub(cpu_started),
            );
        }
    }
    if measure.calls == 0 {
        return Err(Error::InvalidConfig(format!("{codec:?}: 一帧都没解出来")));
    }
    Ok(DecodeProbeMeasure {
        work: measure,
        hw_surface: decoder.used_hw_surface(),
    })
}

/// 真解一段码流（`rc_encode_mf::encode_test_stream` 的产物），量调用线程的 CPU 时间与墙钟时间。
///
/// 探测用的解码器限成单线程（支持这个设置的），解码的 CPU 开销就全落在调用线程上，量得准。
/// 「显卡支持 + 解码器认 D3D11」证明不了解码真走了显卡——实测里 HEVC 扩展解码器就满足这两条、
/// 却在 CPU 上解——所以解码档按这里量出来的算。
pub fn measure_decode(
    codec: Codec,
    frame_size: Resolution,
    stream: &[(Vec<u8>, bool)],
) -> Result<DecodeMeasure> {
    measure_decode_detail(codec, frame_size, stream).map(|detail| detail.work)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_subtype_follows_the_codec() {
        assert_eq!(input_subtype(Codec::H264), MFVideoFormat_H264);
        assert_eq!(input_subtype(Codec::Hevc), MFVideoFormat_HEVC);
        assert_eq!(input_subtype(Codec::Av1), MFVideoFormat_AV1);
    }

    /// 实机：三种 codec 的解码器各自能不能配起来（没有的 codec 允许失败，但不许 panic）。
    /// `cargo test -p rc-decode-mf probe_all_codecs -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn probe_all_codecs() {
        let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
            .expect("COM");
        let _ = SharedDevice::get().expect("D3D11");
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            match probe_decoder(codec) {
                Ok(info) => eprintln!(
                    "{codec:?}: {} ({})",
                    info.mft,
                    if info.hardware { "硬件" } else { "软件" }
                ),
                Err(err) => eprintln!("{codec:?}: 不可用（{err}）"),
            }
        }
    }
}
