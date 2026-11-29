//! Media Foundation 视频编码器（H.264 / HEVC / AV1），按本机实际有的 MFT 分档。
//!
//! **硬件异步 MFT**（NVIDIA / Intel / AMD 驱动带的那类）：`MF_TRANSFORM_ASYNC_UNLOCK` 之后按
//! `METransformNeedInput` → `ProcessInput` → `METransformHaveOutput` → `ProcessOutput`
//! 的事件序驱动；输入经 `MFCreateDXGISurfaceBuffer` 零拷贝。事件队列以
//! `GetEvent(NO_WAIT)` 加 1ms 轮询消费；等待某类事件时顺手取到的其它事件入队留存
//! （提前到达的下一个 NeedInput 丢了的话，下一帧就再也等不到输入机会）。
//!
//! **软件同步 MFT**（系统自带的 `H264 Encoder MFT` 这类）：没有事件，`ProcessInput` 完直接
//! `ProcessOutput`；输入要把 NV12 纹理读回内存再喂。它们有两个实测出来的脾气，见
//! [`MfEncoder::take_output`]（输出样本要调用方自己给）和 [`MfEncoder::build`]（不设
//! `MF_LOW_LATENCY` 会攒十几帧才出第一帧）。
//!
//! 候选按「硬件在前」枚举，逐个**真正配起来**（设类型、设参数、起流），第一个成功的留下——
//! 配不起来的 MFT 等于没有。是什么档、叫什么名字，记在 [`EncoderInfo`] 里如实上报；
//! 哪一档真能用由 [`probe_encoder`] 真编一帧试出来。
//!
//! # 截止时间（E5，契约模型）
//!
//! `deadline_ts` 与帧时间戳同属注入的会话时间域：预算 = `deadline_ts − 帧时间戳`，
//! 从进入 [`Encoder::encode`] 起算。等到输出之前超时，输入已被 MFT 吃掉但输出被弃，
//! 解码端的参考链断了，所以请求下一帧强制 IDR，并在下一帧之前先把那份迟到的输出
//! 取走丢弃（不取走 MFT 不再要输入）。
//!
//! # 输出
//!
//! H.264 / HEVC 是 Annex-B（自带 `00 00 00 01` 起始码），AV1 是 OBU。是否关键帧先按码流
//! 判定（解码端看的就是它），码流判不了看样本上的 `MFSampleExtension_VideoEncodePictureType`
//! （见 [`detect_keyframe`]），都不行才回退到「本帧请求过 IDR」。首个输出之后编码器
//! 可能要求更换输出类型（`MF_E_TRANSFORM_STREAM_CHANGE`），按它给的第一种设上再取。
//!
//! COM：Media Foundation 要求调用线程初始化过 COM 套间。编码器可能被移交给别的线程
//! 使用，所以按线程各做一次配对的套间初始化（线程退出时释放）。

#![allow(unsafe_code)] // MF / D3D11 FFI 边界

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_capture::CapturedFrame;
use rc_d3d11::SharedDevice;
use rc_encode::{BitstreamFormat, Codec, EncodedFrame, Encoder, EncoderCaps, EncoderConfig};
use rc_types::{Error, FrameKind, Resolution, Result, Timestamp};
use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Resource, ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncH264PictureType_IDR, eAVEncH265VProfile_Main_420_8,
    eAVScenarioInfo_DisplayRemoting, CODECAPI_AVEncCommonLowLatency,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVEncVideoMaxNumRefFrame, CODECAPI_AVLowLatencyMode,
    CODECAPI_AVScenarioInfo, ICodecAPI, IMFActivate, IMFMediaBuffer, IMFMediaEventGenerator,
    IMFMediaType, IMFMediaTypeHandler, IMFSample, IMFTransform, METransformHaveOutput,
    METransformNeedInput, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
    MFSampleExtension_VideoEncodePictureType, MFVideoFormat_AV1, MFVideoFormat_H264,
    MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MF_EVENT_FLAG_NO_WAIT, MF_EVENT_TYPE,
    MF_E_BUFFERTOOSMALL, MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE,
    MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VIDEO_MAX_MB_PER_SEC,
};

use rc_win32core::mf::{MfGuard, MftInfo};

/// 事件轮询间隔。
const EVENT_POLL: Duration = Duration::from_millis(1);
/// 取走迟到输出的等待上限（它本来就已经产生了）。
const LATE_OUTPUT_WAIT: Duration = Duration::from_millis(200);
/// 调用方提供的输出缓冲起步大小（4 MiB，再加半秒码率）：一帧码流再大也到不了这个数，
/// 真不够（`MF_E_BUFFERTOOSMALL`）就翻倍。
const OUTPUT_BUFFER_MIN: u32 = 4 * 1024 * 1024;
/// 输出缓冲的上限：再大的码流单帧也用不着。
const OUTPUT_BUFFER_MAX: u32 = 64 * 1024 * 1024;
/// 一个宏块的像素数（16×16）：驱动的吞吐上限按宏块报。
const PIXELS_PER_MACROBLOCK: u64 = 16 * 16;
/// 硬件编码档的保守吞吐上限（px/s，依次是 H.264 / HEVC / AV1）；驱动没报时用。
const DEFAULT_HW_PIXEL_RATE: [u64; 3] = [280_000_000, 600_000_000, 400_000_000];
/// 软件编码档的保守吞吐上限（px/s，约等于 1080p30）：CPU 编码慢，报高了协商会选它扛不动的档。
pub const SW_PIXEL_RATE: u64 = 62_000_000;
/// 软件编码档的保守最大分辨率（1080p）：CPU 编码扛不动更大的画面。
const SW_MAX_RESOLUTION: Resolution = Resolution::new(1920, 1080);

/// 硬件编码档的保守最大分辨率（盖住 4K）。驱动不报这个数：实际能不能到这一档，由
/// rc-platform-win 的能力探测按分辨率阶梯逐级试出来；这里只是上限。
fn hw_max_resolution() -> Resolution {
    Resolution::new(4096, 2304)
}

thread_local! {
    /// 本线程的 COM 套间：首次使用时初始化，线程退出时配对释放。
    static THREAD_COM: rc_win32core::ComApartment = rc_win32core::ComApartment::init(
        rc_win32core::ApartmentModel::MultiThreaded,
    )
    .expect("编码线程初始化 COM 套间失败");
}

/// 保证当前线程已初始化 COM 套间。
fn ensure_com() {
    THREAD_COM.with(|_| ());
}

/// 本后端能编的 codec → Media Foundation 输出子类型。
pub fn output_subtype(codec: Codec) -> GUID {
    match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
        Codec::Av1 => MFVideoFormat_AV1,
    }
}

/// 各 codec 输出的码流格式：AV1 是 OBU，其余 Annex-B。
pub fn bitstream_format(codec: Codec) -> BitstreamFormat {
    match codec {
        Codec::Av1 => BitstreamFormat::Obu,
        _ => BitstreamFormat::AnnexB,
    }
}

/// 实际选中的编码 MFT 与它的档位（能力上报与诊断用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderInfo {
    /// 编的 codec。
    pub codec: Codec,
    /// MFT 的友好名称。
    pub mft: String,
    /// 硬件（驱动内）MFT；软件编码器为 `false`。
    pub hardware: bool,
    /// 驱动报的吞吐上限（px/s，`MF_VIDEO_MAX_MB_PER_SEC` × 256）；没报为 `None`。
    pub reported_pixel_rate: Option<u64>,
    /// 编码器支持按需强制关键帧（`CODECAPI_AVEncVideoForceKeyFrame`）。不支持的话只能靠
    /// 固定 GOP 定期出关键帧——丢包后的恢复最多要等一个 GOP。
    pub force_keyframe: bool,
}

impl EncoderInfo {
    /// 这台编码器的吞吐上限（px/s）。硬件档：驱动报了取「驱动的数值」与「档位保守值」里
    /// 较小的那个，没报用保守值；软件档一律按保守值——CPU 编码慢是事实，不采信自报。
    pub fn pixel_rate(&self) -> u64 {
        let ceiling = self.default_pixel_rate();
        if !self.hardware {
            return ceiling;
        }
        self.reported_pixel_rate
            .filter(|rate| *rate > 0)
            .map_or(ceiling, |rate| rate.min(ceiling))
    }

    /// 这台编码器的最大分辨率（按档位的保守值）。
    pub fn max_resolution(&self) -> Resolution {
        if self.hardware {
            hw_max_resolution()
        } else {
            SW_MAX_RESOLUTION
        }
    }

    /// 档位的保守吞吐上限（px/s）：软件档约 1080p30；硬件档依次是 H.264 / HEVC / AV1。
    fn default_pixel_rate(&self) -> u64 {
        if !self.hardware {
            return SW_PIXEL_RATE;
        }
        DEFAULT_HW_PIXEL_RATE[match self.codec {
            Codec::H264 => 0,
            Codec::Hevc => 1,
            Codec::Av1 => 2,
        }]
    }
}

/// 软件编码档肯接的尺寸：不超过 1080p。
fn software_tier_accepts(size: Resolution) -> bool {
    size.width <= SW_MAX_RESOLUTION.width && size.height <= SW_MAX_RESOLUTION.height
}

/// 这个 codec 在本机有哪些编码 MFT（「NV12 进、该 codec 出」），硬件在前、软件在后。
///
/// 是异步还是同步不在这里分：建的时候问 MFT 自己（`MF_TRANSFORM_ASYNC`），枚举标志只用来
/// 把两边都枚举出来。稳定分组保住系统给的排序（T-rating 优先）。
fn encoder_candidates(codec: Codec) -> std::result::Result<Vec<(MftInfo, IMFActivate)>, String> {
    let mut candidates = rc_win32core::mf::enumerate_transforms(
        MFT_CATEGORY_VIDEO_ENCODER,
        Some(MFVideoFormat_NV12),
        Some(output_subtype(codec)),
        rc_win32core::mf::enum_all_sorted(),
    )?;
    candidates.sort_by_key(|(info, _)| !info.hardware);
    Ok(candidates)
}

/// Media Foundation 视频编码器（硬件异步或软件同步，见模块文档）。
pub struct MfEncoder {
    cfg: EncoderConfig,
    idr_pending: bool,
    info: EncoderInfo,
    /// 异步 MFT 的事件队列；同步 MFT 为 `None`。
    event_gen: Option<IMFMediaEventGenerator>,
    codec: ICodecAPI,
    /// 等待某类事件时顺手取到的其它事件，按原顺序留待后续使用。
    queued_events: VecDeque<MF_EVENT_TYPE>,
    /// 上一次等输出超时：那份迟到的输出还没取走，下一帧编码前先丢弃。
    late_output_pending: bool,
    /// 输出样本由谁提供（见 [`OutputSample`]）。
    output_sample_mode: OutputSample,
    /// 调用方提供的输出样本与它的缓冲容量（按需创建、逐帧复用）。
    output_sample: Option<(IMFSample, u32)>,
    /// MFT 本体与它的激活对象。声明在别的 COM 引用之后：事件队列、`ICodecAPI` 先释放，
    /// 轮到它时才调 `ShutdownObject` 收回显卡上的编码会话（不调会漏，见模块文档）。
    mft: rc_win32core::mf::ActivatedMft,
    /// 输入是 D3D11 纹理零拷贝（绑上了 D3D 管理器），还是要读回内存。
    gpu_input: bool,
    shared: Option<Arc<SharedDevice>>,
    /// 软件编码器的输入读回：暂存纹理与打包缓冲（按尺寸缓存）。
    readback: Nv12Readback,
    /// Media Foundation 运行时引用（全进程配对 `MFStartup` / `MFShutdown`）。
    _mf_guard: MfGuard,
    /// 输入样本时间基（100ns 单位递增，保证单调）。
    sample_time_100ns: i64,
    /// 帧时长（100ns），按 fps 推导。
    frame_duration_100ns: i64,
}

// COM 指针只在一次调用的线程上使用；Send 为满足 Encoder 契约的一次性移交
unsafe impl Send for MfEncoder {}

/// 输出样本由谁提供。
///
/// 按 MFT 的规矩传空、由它自己分配（硬件 / 异步 MFT 都这样）。但微软的软件编码器
/// （`H264 Encoder MFT`、`HEVCVideoExtensionEncoder`）不自己分配——传空报 `E_INVALIDARG`。
/// 所以传空被拒就换成调用方提供带缓冲的样本试一次：行就一直这样，不行还原。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputSample {
    /// 传空，MFT 自己分配。
    MftAllocates,
    /// 正在试「调用方提供」。
    TryingProvided,
    /// 调用方提供（试过，行）。
    Provided,
}

/// 编码器选型：候选 MFT 里要哪一档。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderTier {
    /// 硬件在前、软件兜底，第一个配得起来的留下（会话用这个）。
    Auto,
    /// 只要硬件 MFT（探测硬件档用）。
    Hardware,
    /// 只要软件 MFT（探测软件档用）。
    Software,
}

impl EncoderTier {
    /// 这个候选要不要跳过。
    fn skips(self, hardware: bool) -> bool {
        match self {
            Self::Auto => false,
            Self::Hardware => !hardware,
            Self::Software => hardware,
        }
    }
}

impl MfEncoder {
    /// 构造编码器（硬件在前、软件兜底）。违反延迟红线（E1/E2）的配置在构造期被拒绝。
    pub fn new(cfg: EncoderConfig) -> Result<Self> {
        Self::with_tier(cfg, EncoderTier::Auto)
    }

    /// 构造指定档位的编码器。候选 MFT 逐个真正配起来，第一个成功的留下；只要一档时，
    /// 那一档一个都配不起来就报错，不悄悄退到另一档。
    ///
    /// 枚举、建立、配置期间持有全进程的 MFT 建立锁（后台能力探测和会话的编码器不撞车，见
    /// [`rc_win32core::mf::lock_transform_setup`]）。
    pub fn with_tier(cfg: EncoderConfig, tier: EncoderTier) -> Result<Self> {
        let _setup = rc_win32core::mf::lock_transform_setup();
        Self::with_tier_locked(cfg, tier)
    }

    /// [`MfEncoder::with_tier`] 的本体，调用方必须已经持有 MFT 建立锁（探测全程持锁时用）。
    pub(crate) fn with_tier_locked(cfg: EncoderConfig, tier: EncoderTier) -> Result<Self> {
        cfg.validate()?;
        ensure_com();
        let shared = SharedDevice::get().ok();

        let candidates = encoder_candidates(cfg.codec).map_err(|err| {
            Error::InvalidConfig(format!("{:?} 编码 MFT 枚举失败：{err}", cfg.codec))
        })?;
        tracing::debug!(
            "[encoder] {:?} 候选编码 MFT：{}",
            cfg.codec,
            candidates
                .iter()
                .map(|(info, _)| info.friendly_name.as_str())
                .collect::<Vec<_>>()
                .join(" / ")
        );
        let mut last_error = Error::InvalidConfig(format!("未找到 {:?} 编码 MFT", cfg.codec));
        for (info, activate) in candidates {
            if tier.skips(info.hardware) {
                continue;
            }
            // 软件编码器只在 1080p 以内兜底：再大 CPU 扛不动，宁可在这里报错让上层降分辨率 /
            // 换 codec，也别硬撑着出幻灯片。明确只要软件档（探测、诊断）时不受这条限制。
            if !info.hardware && tier == EncoderTier::Auto && !software_tier_accepts(cfg.resolution)
            {
                tracing::debug!(
                    "[encoder] 不拿软件编码器 {} 扛 {}×{}：超出软件档（1080p）",
                    info.friendly_name,
                    cfg.resolution.width,
                    cfg.resolution.height
                );
                continue;
            }
            let mft = match rc_win32core::mf::ActivatedMft::activate(activate) {
                Ok(mft) => mft,
                Err(err) => {
                    tracing::debug!("[encoder] 跳过：{err}");
                    continue;
                }
            };
            let name = mft.info.friendly_name.clone();
            match Self::build(mft, &cfg, shared.clone()) {
                Ok(encoder) => {
                    tracing::info!(
                        "[encoder] 选用编码 MFT：{}（{} · {}）",
                        encoder.info.mft,
                        if encoder.info.hardware {
                            "硬件"
                        } else {
                            "软件"
                        },
                        if encoder.event_gen.is_some() {
                            "异步事件驱动"
                        } else {
                            "同步"
                        }
                    );
                    return Ok(encoder);
                }
                Err(err) => {
                    tracing::warn!("[encoder] {name} 不可用：{err}");
                    last_error = err;
                }
            }
        }
        Err(last_error)
    }

    /// 把一个激活好的 MFT 配到可以开始编码。
    fn build(
        mft: rc_win32core::mf::ActivatedMft,
        cfg: &EncoderConfig,
        shared: Option<Arc<SharedDevice>>,
    ) -> Result<Self> {
        // 配不起来直接 `?` 返回：`mft` 被丢弃，硬件会话随之收回
        let transform = mft.transform();
        let mf_guard = MfGuard::startup().map_err(Error::InvalidConfig)?;
        let subtype = output_subtype(cfg.codec);
        let frame_size = (u64::from(cfg.resolution.width) << 32) | u64::from(cfg.resolution.height);
        let frame_rate = (u64::from(cfg.fps.max(1)) << 32) | 1;
        unsafe {
            let attributes = transform
                .GetAttributes()
                .map_err(mf_err("获取 Transform 属性失败"))?;
            let asynchronous = attributes
                .GetUINT32(&MF_TRANSFORM_ASYNC)
                .map(|value| value != 0)
                .unwrap_or(false);
            if asynchronous {
                // 异步 MFT 必须显式解锁
                attributes
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                    .map_err(mf_err("异步 MFT 解锁失败"))?;
            }
            // 低延迟模式（E3 零输出延迟）：不设的话系统自带的 H.264 软件编码器默认码控带前瞻，
            // 实测攒 17 帧才出第一帧；设了第一帧就出。硬件 MFT 不认这个属性也无妨。
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
            let d3d_aware = attributes
                .GetUINT32(&MF_SA_D3D11_AWARE)
                .map(|value| value != 0)
                .unwrap_or(false);

            // D3D 管理器：绑上共享设备（与采集 / 解码同设备，零拷贝前提）。只给认 D3D 的 MFT
            // 发这个消息——硬件 MFT 必须绑成功（它只在 GPU 上取输入）；认 D3D 的软件编码器
            // 绑不上不算事，退到内存输入。
            let mut gpu_input = false;
            if let (Some(shared), true) = (shared.as_ref(), mft.info.hardware || d3d_aware) {
                let mut manager = None;
                let mut token = 0u32;
                MFCreateDXGIDeviceManager(&mut token, &mut manager)
                    .map_err(mf_err("创建 D3D 管理器失败"))?;
                let manager =
                    manager.ok_or_else(|| Error::InvalidConfig("D3D 管理器缺失".into()))?;
                manager
                    .ResetDevice(&shared.device(), token)
                    .map_err(mf_err("ResetDevice 失败"))?;
                let manager_unk = manager
                    .cast::<windows::core::IUnknown>()
                    .map_err(mf_err("D3D 管理器转接口失败"))?;
                let bound = transform.ProcessMessage(
                    MFT_MESSAGE_SET_D3D_MANAGER,
                    Interface::as_raw(&manager_unk) as usize,
                );
                match bound {
                    Ok(()) => gpu_input = true,
                    Err(err) if mft.info.hardware => {
                        return Err(mf_err("绑定 D3D 管理器失败")(err));
                    }
                    Err(err) => tracing::warn!(
                        "[encoder] {} 不接受 D3D 管理器，输入走内存：{err}",
                        mft.info.friendly_name
                    ),
                }
            }

            // 输出类型：按 codec 的子类型 + 码率 + 逐行（系统自带的软件编码器认死理，缺
            // MF_MT_INTERLACE_MODE 直接拒）；HEVC 指定 Main 档，其余让编码器取默认
            let out_type = MFCreateMediaType().map_err(mf_err("创建输出类型失败"))?;
            out_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(mf_err("设置输出主类型失败"))?;
            out_type
                .SetGUID(&MF_MT_SUBTYPE, &subtype)
                .map_err(mf_err("设置输出子类型失败"))?;
            out_type
                .SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate_bps)
                .map_err(mf_err("设置码率失败"))?;
            out_type
                .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
                .map_err(mf_err("设置输出尺寸失败"))?;
            out_type
                .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
                .map_err(mf_err("设置输出帧率失败"))?;
            out_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(mf_err("设置输出逐行扫描失败"))?;
            if cfg.codec == Codec::Hevc {
                let _ = out_type
                    .SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH265VProfile_Main_420_8.0 as u32);
            }
            transform
                .SetOutputType(0, &out_type, 0)
                .map_err(mf_err("设置输出类型失败"))?;
            let reported_pixel_rate = reported_pixel_rate(transform);

            // 输入类型：NV12（尺寸 / 帧率随配置）
            let in_type = MFCreateMediaType().map_err(mf_err("创建输入类型失败"))?;
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(mf_err("设置主类型失败"))?;
            in_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .map_err(mf_err("设置输入子类型失败"))?;
            in_type
                .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
                .map_err(mf_err("设置输入尺寸失败"))?;
            in_type
                .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
                .map_err(mf_err("设置输入帧率失败"))?;
            in_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(mf_err("设置逐行扫描失败"))?;
            transform
                .SetInputType(0, &in_type, 0)
                .map_err(mf_err("设置输入类型失败"))?;

            // 编码参数：CBR + 低延迟 + 单参考帧 + 无 B 帧 + GOP——不支持的键跳过
            // （部分驱动 / 软件编码器只实现 ICodecAPI 的子集，拒绝属常态）
            let codec: ICodecAPI = transform.cast().map_err(mf_err("获取 ICodecAPI 失败"))?;
            let _ = set_u32(
                &codec,
                &CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_CBR.0 as u32,
            );
            let _ = set_u32(&codec, &CODECAPI_AVEncCommonMeanBitRate, cfg.bitrate_bps);
            let _ = set_bool(&codec, &CODECAPI_AVEncCommonLowLatency);
            let _ = set_bool(&codec, &CODECAPI_AVLowLatencyMode);
            let _ = set_u32(&codec, &CODECAPI_AVEncVideoMaxNumRefFrame, 1);
            let _ = set_u32(&codec, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            if cfg.codec == Codec::Av1 {
                // 屏幕内容场景：让 AV1 用上调色板 / 块内拷贝这类工具（文字更清楚），
                // 参考 Chromium 对 Intel AV1 的做法；驱动不支持就跳过
                let _ = set_u32(
                    &codec,
                    &CODECAPI_AVScenarioInfo,
                    eAVScenarioInfo_DisplayRemoting.0 as u32,
                );
            }
            let force_keyframe = codec.IsSupported(&CODECAPI_AVEncVideoForceKeyFrame).is_ok();
            // GOP：配置要求了就按它的；无限 GOP 的前提是能按需要关键帧，不能的编码器
            // 每 2 秒出一个，丢包 / 解码端中途加入后最多等这么久
            let gop = match cfg.gop_len {
                0 if force_keyframe => 0,
                0 => cfg.fps.saturating_mul(2),
                gop => gop,
            };
            if gop > 0 {
                let _ = set_u32(&codec, &CODECAPI_AVEncMPVGOPSize, gop);
            }

            // 流启动
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(mf_err("通知开始流失败"))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(mf_err("通知流启动失败"))?;

            let event_gen = if asynchronous {
                Some(
                    transform
                        .cast::<IMFMediaEventGenerator>()
                        .map_err(mf_err("获取事件生成器失败"))?,
                )
            } else {
                None
            };

            Ok(Self {
                cfg: *cfg,
                idr_pending: false,
                info: EncoderInfo {
                    codec: cfg.codec,
                    mft: mft.info.friendly_name.clone(),
                    hardware: mft.info.hardware,
                    reported_pixel_rate,
                    force_keyframe,
                },
                event_gen,
                codec,
                queued_events: VecDeque::new(),
                late_output_pending: false,
                output_sample_mode: OutputSample::MftAllocates,
                output_sample: None,
                mft,
                gpu_input,
                shared,
                readback: Nv12Readback::default(),
                _mf_guard: mf_guard,
                sample_time_100ns: 0,
                frame_duration_100ns: 10_000_000 / cfg.fps.max(1) as i64,
            })
        }
    }

    /// 实际选中的编码 MFT 与档位。
    pub fn info(&self) -> &EncoderInfo {
        &self.info
    }

    /// 等到指定事件（1ms 轮询）；超过截止时间返回 `Error::Timeout`。同步 MFT 立刻返回。
    fn wait_event(&mut self, want: MF_EVENT_TYPE, deadline: Instant) -> Result<()> {
        let Some(events) = self.event_gen.clone() else {
            return Ok(());
        };
        loop {
            if let Some(position) = self.queued_events.iter().position(|kind| *kind == want) {
                self.queued_events.remove(position);
                return Ok(());
            }
            match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    let kind = unsafe { event.GetType() }.map_err(mf_err("取事件类型失败"))?;
                    let kind = MF_EVENT_TYPE(kind as i32);
                    if kind == want {
                        return Ok(());
                    }
                    // 其它事件（提前到达的 NeedInput、DrainComplete 等）留待后续
                    self.queued_events.push_back(kind);
                }
                Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    if Instant::now() >= deadline {
                        return Err(Error::Timeout(EVENT_POLL));
                    }
                    std::thread::sleep(EVENT_POLL);
                }
                Err(err) => {
                    return Err(mf_err("事件等待失败")(err));
                }
            }
        }
    }

    /// 编码器要求更换输出类型（首帧之后才知道真实类型）：按它给的第一种设上。
    fn accept_new_output_type(&mut self) -> Result<()> {
        unsafe {
            let available = self
                .mft
                .transform()
                .GetOutputAvailableType(0, 0)
                .map_err(mf_err("取新输出类型失败"))?;
            self.mft
                .transform()
                .SetOutputType(0, &available, 0)
                .map_err(mf_err("设置新输出类型失败"))
        }
    }

    /// 调用方提供的输出样本当前容量（还没建过按起步大小）。
    fn output_capacity(&self) -> u32 {
        self.output_sample.as_ref().map_or(
            OUTPUT_BUFFER_MIN.max(self.cfg.bitrate_bps / 2),
            |(_, capacity)| *capacity,
        )
    }

    /// 调用方提供的输出样本（容量变了就重建）。
    fn provided_output_sample(&mut self, capacity: u32) -> Result<IMFSample> {
        if self.output_sample.as_ref().map(|(_, current)| *current) != Some(capacity) {
            let buffer =
                unsafe { MFCreateMemoryBuffer(capacity) }.map_err(mf_err("创建输出缓冲失败"))?;
            let sample = unsafe { MFCreateSample() }.map_err(mf_err("创建输出样本失败"))?;
            unsafe { sample.AddBuffer(&buffer) }.map_err(mf_err("输出样本加缓冲失败"))?;
            self.output_sample = Some((sample, capacity));
        }
        let (sample, _) = self.output_sample.as_ref().expect("输出样本刚建好");
        // 上一帧的长度不能留着：编码器按当前长度判断还剩多少空间
        unsafe {
            if let Ok(buffer) = sample.GetBufferByIndex(0) {
                let _ = buffer.SetCurrentLength(capacity);
            }
        }
        Ok(sample.clone())
    }

    /// 向 MFT 要一帧输出。暂时没有（同步 MFT 还在攒帧）返回 `Ok(None)`。
    fn take_output(&mut self) -> Result<Option<TakenOutput>> {
        let mut retries = 0;
        loop {
            let provided = if self.output_sample_mode == OutputSample::MftAllocates {
                None
            } else {
                Some(self.provided_output_sample(self.output_capacity())?)
            };
            let mut output = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(provided),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            let result = unsafe {
                self.mft.transform().ProcessOutput(
                    0,
                    std::slice::from_mut(&mut output),
                    &mut status,
                )
            };
            match result {
                Ok(()) => {
                    self.accept_provided_output();
                    // pSample 是 ManuallyDrop：取出后由 sample 独占，避免双重释放
                    let sample: Option<IMFSample> =
                        unsafe { std::mem::ManuallyDrop::take(&mut output.pSample) };
                    let sample = sample.ok_or_else(|| Error::Capture {
                        recoverable: true,
                        msg: "编码器未返回样本".into(),
                    })?;
                    let picture_type =
                        unsafe { sample.GetUINT32(&MFSampleExtension_VideoEncodePictureType) }.ok();
                    let buffer = unsafe { sample.ConvertToContiguousBuffer() }
                        .map_err(mf_err("样本拼接失败"))?;
                    let data = unsafe { locked_bytes(&buffer)? };
                    return Ok(Some(TakenOutput { data, picture_type }));
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    self.accept_provided_output();
                    return Ok(None);
                }
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    if retries >= 2 {
                        return Err(Error::Capture {
                            recoverable: true,
                            msg: "编码器反复要求更换输出类型".into(),
                        });
                    }
                    retries += 1;
                    self.accept_new_output_type()?;
                }
                // 传空被拒：多半是不自己分配输出样本（E_INVALIDARG）。也可能是真的参数错——
                // 换成调用方提供试一次就知道
                Err(err)
                    if self.output_sample_mode == OutputSample::MftAllocates && retries == 0 =>
                {
                    tracing::debug!(
                        "[encoder] {} 不接受空输出样本，改由调用方提供试试：{err}",
                        self.info.mft
                    );
                    self.provided_output_sample(self.output_capacity())?;
                    self.output_sample_mode = OutputSample::TryingProvided;
                    retries += 1;
                }
                Err(err) if err.code() == MF_E_BUFFERTOOSMALL && retries < 8 => {
                    let grown = self
                        .output_capacity()
                        .saturating_mul(2)
                        .min(OUTPUT_BUFFER_MAX);
                    if grown == self.output_capacity() {
                        return Err(Error::Capture {
                            recoverable: true,
                            msg: format!("编码输出超过 {} MiB", OUTPUT_BUFFER_MAX >> 20),
                        });
                    }
                    self.provided_output_sample(grown)?;
                    retries += 1;
                }
                Err(err) => {
                    if self.output_sample_mode == OutputSample::TryingProvided {
                        self.output_sample_mode = OutputSample::MftAllocates;
                    }
                    return Err(Error::Capture {
                        recoverable: true,
                        msg: format!("ProcessOutput 失败：{err}"),
                    });
                }
            }
        }
    }

    /// 「调用方提供」试通了：固定下来。
    fn accept_provided_output(&mut self) {
        if self.output_sample_mode == OutputSample::TryingProvided {
            self.output_sample_mode = OutputSample::Provided;
        }
    }

    /// 把采集帧包成 MFT 输入样本：零拷贝走 DXGI 表面缓冲，否则读回内存。
    fn make_input_sample(&mut self, frame: &CapturedFrame) -> Result<IMFSample> {
        // 只借用、不接管引用计数：纹理归采集端（`resource_guard`）持有。之前这里把指针
        // transmute 成 COM 对象再随作用域 Drop，等于每帧多 Release 一次，采集端的纹理
        // 被提前销毁，第二帧起就是释放后使用。
        let rc_capture::FrameTexture::D3D11(raw) = &frame.texture else {
            return Err(Error::InvalidConfig(
                "编码器仅接受 D3D11 NV12 纹理输入".into(),
            ));
        };
        let texture = unsafe { ID3D11Texture2D::from_raw_borrowed(raw) }
            .ok_or_else(|| Error::InvalidConfig("采集帧纹理指针为空".into()))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let buffer: IMFMediaBuffer = unsafe {
            if self.gpu_input {
                MFCreateDXGISurfaceBuffer(
                    &ID3D11Texture2D::IID,
                    texture,
                    0,
                    windows::Win32::Foundation::FALSE,
                )
                .map_err(mf_err("DXGI 表面包装失败"))?
            } else {
                let shared = self.shared.as_ref().ok_or_else(|| {
                    Error::InvalidConfig("没有 D3D11 设备，软件编码器读不回画面".into())
                })?;
                let pixels = self
                    .readback
                    .copy_out(shared, texture, desc.Width, desc.Height)?;
                let buffer = MFCreateMemoryBuffer(pixels.len() as u32)
                    .map_err(mf_err("创建输入缓冲失败"))?;
                let mut destination = std::ptr::null_mut::<u8>();
                let mut capacity = 0u32;
                buffer
                    .Lock(&mut destination, Some(&mut capacity), None)
                    .map_err(mf_err("锁定输入缓冲失败"))?;
                if destination.is_null() || (capacity as usize) < pixels.len() {
                    let _ = buffer.Unlock();
                    return Err(Error::InvalidConfig("输入缓冲太小".into()));
                }
                std::ptr::copy_nonoverlapping(pixels.as_ptr(), destination, pixels.len());
                buffer
                    .SetCurrentLength(pixels.len() as u32)
                    .map_err(mf_err("设置输入长度失败"))?;
                buffer.Unlock().map_err(mf_err("解锁输入缓冲失败"))?;
                buffer
            }
        };
        let sample = unsafe { MFCreateSample() }.map_err(mf_err("创建样本失败"))?;
        unsafe {
            sample
                .AddBuffer(&buffer)
                .map_err(mf_err("样本加缓冲失败"))?;
            self.sample_time_100ns += self.frame_duration_100ns;
            sample
                .SetSampleTime(self.sample_time_100ns)
                .map_err(mf_err("设置样本时间失败"))?;
            sample
                .SetSampleDuration(self.frame_duration_100ns)
                .map_err(mf_err("设置样本时长失败"))?;
        }
        Ok(sample)
    }
}

/// 取走的一帧编码输出。
struct TakenOutput {
    data: Vec<u8>,
    /// 样本上的 `MFSampleExtension_VideoEncodePictureType`（`eAVEncH264PictureType`，IDR = 0）。
    picture_type: Option<u32>,
}

impl MfEncoder {
    /// 编一帧。第二个返回值是按码流 / 样本判定出来的「是不是关键帧」：`None` 表示判不了、
    /// 按请求算的（自测据此拒绝认不出关键帧的编码器）。
    fn encode_frame(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
        deadline_ts: Timestamp,
    ) -> Result<(EncodedFrame, Option<bool>)> {
        // E5：预算 = deadline_ts - 帧时间戳（同一注入时间域），从进入本函数起算
        let budget_us = deadline_ts.0.saturating_sub(frame.timestamp.0);
        if budget_us == 0 {
            return Err(Error::Timeout(Duration::ZERO));
        }
        let started = Instant::now();
        let deadline = started + Duration::from_micros(u64::from(budget_us));
        ensure_com();
        let force_idr = force_idr || std::mem::take(&mut self.idr_pending);

        // 上一次迟到的输出先取走丢弃：不取走，MFT 不会再要输入
        if std::mem::take(&mut self.late_output_pending) {
            self.wait_event(METransformHaveOutput, Instant::now() + LATE_OUTPUT_WAIT)?;
            self.take_output()?;
        }

        // NeedInput → ProcessInput。等不到输入机会说明 MFT 还没消化完：这帧没被吃掉，
        // 参考链无损，直接超时返回即可。
        self.wait_event(METransformNeedInput, deadline)
            .map_err(|_| Error::Timeout(started.elapsed()))?;

        let sample = self.make_input_sample(frame)?;
        if force_idr {
            // 紧贴 ProcessInput 之前设，类型必须是 VT_UI4 的 1（照 Chromium）。实测 VT_BOOL
            // 在 NVIDIA 和微软的 H.264 / HEVC 编码器上全都不生效——表面设成功，出来的还是
            // P 帧。驱动不支持也不要紧：关键帧按码流判定，真的不理的话下面会记下来、改走固定 GOP
            let _ = set_u32(&self.codec, &CODECAPI_AVEncVideoForceKeyFrame, 1);
        }
        unsafe {
            self.mft
                .transform()
                .ProcessInput(0, &sample, 0)
                .map_err(mf_err("ProcessInput 失败"))?;
        }

        // HaveOutput → ProcessOutput。输入已经被吃掉：等不到输出就超时返回，那份迟到
        // 的输出下一帧丢弃，并请求 IDR 重建参考链。
        if self.wait_event(METransformHaveOutput, deadline).is_err() {
            self.late_output_pending = true;
            self.idr_pending = true;
            return Err(Error::Timeout(started.elapsed()));
        }
        let Some(output) = self.take_output()? else {
            // 同步 MFT 攒着这一帧没吐：同样按「输出迟到」处理
            self.late_output_pending = true;
            self.idr_pending = true;
            return Err(Error::Timeout(started.elapsed()));
        };

        let elapsed_us = u32::try_from(started.elapsed().as_micros()).unwrap_or(u32::MAX);
        let detected = detect_keyframe(self.cfg.codec, &output.data, output.picture_type);
        // 请求了关键帧、码流却说不是：这个编码器嘴上说支持强制关键帧（IsSupported 通过），
        // 实际不理。记下来，改走固定 GOP 兜底（每 2 秒一个关键帧）。
        if force_idr && detected == Some(false) && self.info.force_keyframe {
            tracing::warn!(
                "[encoder] {} 不理强制关键帧请求，改走固定 GOP",
                self.info.mft
            );
            self.info.force_keyframe = false;
            let _ = set_u32(
                &self.codec,
                &CODECAPI_AVEncMPVGOPSize,
                self.cfg.fps.saturating_mul(2),
            );
        }
        let is_keyframe = detected.unwrap_or(force_idr);
        Ok((
            EncodedFrame {
                data: output.data,
                kind: if is_keyframe {
                    FrameKind::Idr
                } else {
                    FrameKind::P
                },
                is_keyframe,
                // 完成时刻按注入时间域估算（契约允许的模型，见 rc-encode 文档）
                encode_done_ts: Timestamp(frame.timestamp.0.saturating_add(elapsed_us)),
            },
            detected,
        ))
    }
}

impl Encoder for MfEncoder {
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
        deadline_ts: Timestamp,
    ) -> Result<EncodedFrame> {
        self.encode_frame(frame, force_idr, deadline_ts)
            .map(|(encoded, _)| encoded)
    }

    fn capabilities(&self) -> EncoderCaps {
        EncoderCaps {
            codec: self.cfg.codec,
            hardware: self.info.hardware,
            max_resolution: self.info.max_resolution(),
            bitstream_format: bitstream_format(self.cfg.codec),
            profiles: match self.cfg.codec {
                Codec::H264 => &[66, 77, 100],
                Codec::Hevc => &[1],
                Codec::Av1 => &[0],
            },
        }
    }

    fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        if bps == 0 {
            return Err(Error::InvalidConfig("bitrate must be > 0".into()));
        }
        if set_u32(&self.codec, &CODECAPI_AVEncCommonMeanBitRate, bps).is_err() {
            tracing::warn!(
                "[rc-encode-mf] 码率调整被驱动拒绝（保持旧值 {}）",
                self.cfg.bitrate_bps
            );
            return Ok(());
        }
        self.cfg.bitrate_bps = bps;
        Ok(())
    }

    fn request_idr(&mut self) {
        self.idr_pending = true;
    }

    fn flush(&mut self) -> Result<Vec<EncodedFrame>> {
        // 零输出延迟（E3）；复位编码器输出状态由 STREAMING 消息承担
        unsafe {
            let _ = self
                .mft
                .transform()
                .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .mft
                .transform()
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .mft
                .transform()
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        self.queued_events.clear();
        self.late_output_pending = false;
        self.idr_pending = true;
        Ok(Vec::new())
    }
}

/// NV12 纹理读回：经一块暂存纹理拷回 CPU，按行拷成紧密排布（Y 平面 + UV 交错平面）。
#[derive(Default)]
struct Nv12Readback {
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    pixels: Vec<u8>,
}

impl Nv12Readback {
    /// 读回 `texture` 的 NV12 像素，返回紧密排布的字节（宽度 × 高度 × 3 / 2）。
    ///
    /// 安全性：`Map` 期间指针有效，拷完立刻 `Unmap`；只读，不改 GPU 资源。
    unsafe fn copy_out(
        &mut self,
        shared: &SharedDevice,
        texture: &ID3D11Texture2D,
        width: u32,
        height: u32,
    ) -> Result<&[u8]> {
        let context = shared.context();
        let staging = match &self.staging {
            Some((staging, w, h)) if (*w, *h) == (width, height) => staging.clone(),
            _ => {
                let mut staging = None;
                shared
                    .device()
                    .CreateTexture2D(
                        &D3D11_TEXTURE2D_DESC {
                            Width: width,
                            Height: height,
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: DXGI_FORMAT_NV12,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            Usage: D3D11_USAGE_STAGING,
                            BindFlags: 0,
                            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                            MiscFlags: 0,
                        },
                        None,
                        Some(&mut staging),
                    )
                    .map_err(|err| Error::InvalidConfig(format!("创建读回暂存纹理失败：{err}")))?;
                let staging =
                    staging.ok_or_else(|| Error::InvalidConfig("读回暂存纹理未返回".into()))?;
                self.staging = Some((staging.clone(), width, height));
                staging
            }
        };
        let source: ID3D11Resource = texture
            .cast()
            .map_err(|err| Error::InvalidConfig(format!("源纹理转资源失败：{err}")))?;
        let target: ID3D11Resource = staging
            .cast()
            .map_err(|err| Error::InvalidConfig(format!("暂存纹理转资源失败：{err}")))?;
        context.CopyResource(&target, &source);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&target, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|err| Error::InvalidConfig(format!("读回映射失败：{err}")))?;
        let pitch = mapped.RowPitch as usize;
        if mapped.pData.is_null() || pitch < width as usize {
            context.Unmap(&target, 0);
            return Err(Error::InvalidConfig(format!(
                "读回映射无效：行距 {pitch}（宽 {width}）"
            )));
        }
        // NV12 两个平面行距相同：Y 平面 height 行，UV 交错平面 height / 2 行
        let rows = height as usize + height as usize / 2;
        self.pixels.resize(width as usize * rows, 0);
        let base = mapped.pData as *const u8;
        for row in 0..rows {
            let from = std::slice::from_raw_parts(base.add(row * pitch), width as usize);
            self.pixels[row * width as usize..(row + 1) * width as usize].copy_from_slice(from);
        }
        context.Unmap(&target, 0);
        Ok(&self.pixels)
    }
}

/// 类型化错误辅助。
fn mf_err(context: &'static str) -> impl Fn(windows::core::Error) -> Error {
    move |e| {
        tracing::warn!("[encoder] {context}：{e}");
        Error::InvalidConfig(format!("{context}：{e}"))
    }
}

/// `ICodecAPI` 设 U32 值；编码器不支持这个键时静默跳过。
fn set_u32(codec: &ICodecAPI, key: &GUID, value: u32) -> Result<()> {
    let variant = windows::core::VARIANT::from(value);
    unsafe { codec.SetValue(key, &variant) }
        .map_err(|e| Error::InvalidConfig(format!("设置编码参数失败：{e}")))
}

/// `ICodecAPI` 设 BOOL 值；编码器不支持这个键时静默跳过。
fn set_bool(codec: &ICodecAPI, key: &GUID) -> Result<()> {
    let variant = windows::core::VARIANT::from(true);
    unsafe { codec.SetValue(key, &variant) }
        .map_err(|e| Error::InvalidConfig(format!("设置编码参数失败：{e}")))
}

/// 驱动自报的吞吐上限（px/s）：输出类型上的 `MF_VIDEO_MAX_MB_PER_SEC` × 256；没报为 `None`。
fn reported_pixel_rate(transform: &IMFTransform) -> Option<u64> {
    unsafe {
        let handler = transform.cast::<IMFMediaTypeHandler>().ok()?;
        let read = |media_type: &IMFMediaType| {
            media_type
                .GetUINT32(&MF_VIDEO_MAX_MB_PER_SEC)
                .ok()
                .filter(|rate| *rate > 0)
        };
        let rate = handler
            .GetCurrentMediaType()
            .ok()
            .and_then(|media_type| read(&media_type))
            .or_else(|| {
                transform
                    .GetOutputAvailableType(0, 0)
                    .ok()
                    .and_then(|media_type| read(&media_type))
            })?;
        Some(u64::from(rate) * PIXELS_PER_MACROBLOCK)
    }
}

/// 锁住 MFT 缓冲并拷出有效字节（`pcbCurrentLength` 才是已填充长度）。
unsafe fn locked_bytes(buffer: &IMFMediaBuffer) -> Result<Vec<u8>> {
    let mut data_ptr = std::ptr::null_mut::<u8>();
    let mut data_len = 0u32;
    buffer
        .Lock(&mut data_ptr, None, Some(&mut data_len))
        .map_err(mf_err("样本锁定失败"))?;
    let data = if data_ptr.is_null() || data_len == 0 {
        Vec::new()
    } else {
        std::slice::from_raw_parts(data_ptr, data_len as usize).to_vec()
    };
    buffer.Unlock().map_err(mf_err("样本解锁失败"))?;
    Ok(data)
}

/// 按码流（解码端看的就是它）和样本上的图片类型判定这一帧是不是关键帧。
///
/// 返回 `None` 表示两样都判不了，由调用方决定兜底（会话里按「请求过 IDR」算——驱动不支持
/// 强制关键帧时，请求过不等于真是，所以只当最后手段）。
fn detect_keyframe(codec: Codec, data: &[u8], picture_type: Option<u32>) -> Option<bool> {
    let from_bitstream = match codec {
        Codec::H264 => h264_first_slice_is_idr(data),
        Codec::Hevc => hevc_first_slice_is_idr(data),
        Codec::Av1 => av1_first_frame_is_key(data),
    };
    from_bitstream.or(picture_type
        // 样本上的图片类型用的是 eAVEncH264PictureType：IDR = 0、P = 1、B = 2，别的值不认
        .filter(|kind| *kind <= 2)
        .map(|kind| kind == eAVEncH264PictureType_IDR.0 as u32))
}

/// 按 NAL 单元类型判断 Annex-B 码流的首个片是不是 IDR（类型 5）。
///
/// 返回 `None` 表示没找到片（只有 SPS/PPS/SEI 等），由调用方回退到「是否请求过 IDR」。
fn h264_first_slice_is_idr(data: &[u8]) -> Option<bool> {
    let mut index = 0;
    while index + 3 < data.len() {
        if data[index] == 0 && data[index + 1] == 0 && data[index + 2] == 1 {
            match data[index + 3] & 0x1F {
                5 => return Some(true),
                1 => return Some(false),
                _ => index += 3,
            }
        } else {
            index += 1;
        }
    }
    None
}

/// H.265 的 NAL 单元类型在第一个字节的第 1–6 位：IDR（19 / 20）、CRA（21）与 BLA（16–18）
/// 都是随机接入点。
/// 参数集（VPS 32 / SPS 33 / PPS 34）、AUD（35）、SEI（39 / 40）不是片，跳过。
fn hevc_first_slice_is_idr(data: &[u8]) -> Option<bool> {
    let mut index = 0;
    while index + 3 < data.len() {
        if data[index] == 0 && data[index + 1] == 0 && data[index + 2] == 1 {
            match (data[index + 3] >> 1) & 0x3F {
                16..=21 => return Some(true),
                32 | 33 | 34 | 35 | 39 | 40 => index += 3,
                _ => return Some(false),
            }
        } else {
            index += 1;
        }
    }
    None
}

/// AV1 的 OBU 类型（AV1 Spec §6.2.2）。
const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_FRAME_HEADER: u8 = 3;
const OBU_FRAME: u8 = 6;

/// 按 OBU 判断 AV1 码流的第一帧是不是 KEY_FRAME。
///
/// 只认「带长度字段」的 OBU（编码器输出都是这种）。帧 OBU 的头两个位域是 `show_existing_frame`
/// （1 位）和 `frame_type`（2 位，0 = KEY）；例外是序列头声明了 `reduced_still_picture_header`
/// 的静帧流——那种流的帧头里没有 `frame_type`，每一帧都是关键帧，所以先读同一访问单元里的
/// 序列头。判不了返回 `None`。
fn av1_first_frame_is_key(data: &[u8]) -> Option<bool> {
    let mut at = 0;
    let mut still_picture_stream = false;
    while at < data.len() {
        let header = *data.get(at)?;
        if header & 0x80 != 0 {
            return None;
        }
        let obu_type = (header >> 3) & 0x0F;
        let has_extension = header & 0x04 != 0;
        let has_size = header & 0x02 != 0;
        at += 1;
        if has_extension {
            at += 1;
        }
        if !has_size {
            return None;
        }
        let (size, used) = read_leb128(data.get(at..)?)?;
        at += used;
        let payload = data.get(at..at.checked_add(size as usize)?)?;
        match obu_type {
            // 序列头开头：seq_profile(3) still_picture(1) reduced_still_picture_header(1)
            OBU_SEQUENCE_HEADER => {
                still_picture_stream = payload.first()? & 0x08 != 0;
            }
            OBU_FRAME_HEADER | OBU_FRAME => {
                let first = *payload.first()?;
                let shown_new_frame = first >> 7 == 0;
                return Some(shown_new_frame && (still_picture_stream || (first >> 5) & 0x03 == 0));
            }
            _ => {}
        }
        at += size as usize;
    }
    None
}

/// AV1 的 `leb128()`：低 7 位是数值，最高位表示后面还有字节。返回 `(值, 用了几字节)`。
fn read_leb128(data: &[u8]) -> Option<(u32, usize)> {
    let mut value: u64 = 0;
    for (used, byte) in data.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7F) << (7 * used);
        if byte & 0x80 == 0 {
            return u32::try_from(value).ok().map(|value| (value, used + 1));
        }
    }
    None
}

/// 编码档自测的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderProbe {
    /// 实际选中的编码 MFT。
    pub info: EncoderInfo,
    /// 推荐吞吐上限（px/s）：硬件档取驱动自报与保守值的较小者；软件档按实测中位耗时折算，
    /// 再压到保守上限以内。
    pub pixel_rate: u64,
}

/// 软件档量吞吐时编的帧数（首帧之后）。
const MEASURE_FRAMES: u8 = 12;
/// 探测时一帧的编码预算（微秒）：比会话宽得多，探测问的是「行不行」不是「快不快」。
const PROBE_BUDGET_US: u32 = 2_000_000;

/// 真建一个编码器、真编几帧，确认这一档在本机真能用。
///
/// 三件事都成立才算过：建得起来、吐得出码流、吐出来的关键帧认得出来（认不出关键帧的
/// 编码器不能用——解码端会一直等关键帧）。软件档再编十几帧量一下中位耗时，用来定它的
/// 吞吐上限。探测用合成纹理，不经过采集，锁屏 / 熄屏时也能跑。
pub fn probe_encoder(cfg: EncoderConfig, tier: EncoderTier) -> Result<EncoderProbe> {
    let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
        .map_err(Error::InvalidConfig)?;
    // 整个探测期间持有 MFT 建立锁（建 → 自测 → 量 → 销毁）：探测在建 / 在销毁的编码器
    // 和会话自己的编码器撞上会坏。守卫声明在最前面，最后才释放。
    let _setup = rc_win32core::mf::lock_transform_setup();
    let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
    let (width, height) = (cfg.resolution.width, cfg.resolution.height);
    let source = shared
        .create_nv12_texture(width, height)
        .map_err(Error::InvalidConfig)?;
    let resource: ID3D11Resource = source
        .clone()
        .cast()
        .map_err(|err| Error::InvalidConfig(format!("探测纹理转资源失败：{err}")))?;
    upload_nv12(
        &shared,
        &resource,
        width,
        height,
        &synthetic_nv12(width, height, 0),
    );

    let mut encoder = MfEncoder::with_tier_locked(cfg, tier)?;
    let frame = CapturedFrame {
        texture: rc_capture::FrameTexture::D3D11(Interface::as_raw(&source)),
        timestamp: Timestamp(1),
        dirty: None,
        seq: rc_types::CaptureSeq(1),
        is_repeat: false,
        resource_guard: None,
    };
    let deadline = Timestamp(1 + PROBE_BUDGET_US);
    let (first, detected) = encoder.encode_frame(&frame, true, deadline)?;
    if first.data.is_empty() {
        return Err(Error::InvalidConfig(format!(
            "{} 建起来了但没吐出码流",
            encoder.info().mft
        )));
    }
    if detected != Some(true) {
        return Err(Error::InvalidConfig(format!(
            "{} 吐出的首帧认不出关键帧（解码端会一直等）",
            encoder.info().mft
        )));
    }
    let info = encoder.info().clone();
    if info.hardware {
        return Ok(EncoderProbe {
            pixel_rate: info.pixel_rate(),
            info,
        });
    }

    // 软件档：换着画面再编若干帧（画面不变的话 P 帧全是跳过，量不出真实开销），
    // 取中位耗时。读回 + 编码都算在里面。
    let mut micros = Vec::with_capacity(usize::from(MEASURE_FRAMES));
    for index in 1..=MEASURE_FRAMES {
        upload_nv12(
            &shared,
            &resource,
            width,
            height,
            &synthetic_nv12(width, height, index),
        );
        let started = Instant::now();
        let (encoded, _) = encoder.encode_frame(&frame, false, deadline)?;
        micros.push(started.elapsed().as_micros());
        if encoded.data.is_empty() {
            return Err(Error::InvalidConfig(format!(
                "{} 第 {index} 帧没吐出码流",
                info.mft
            )));
        }
    }
    micros.sort_unstable();
    let median = micros[micros.len() / 2];
    Ok(EncoderProbe {
        pixel_rate: software_pixel_rate(width, height, u64::try_from(median).unwrap_or(u64::MAX)),
        info,
    })
}

/// 给解码能力探测用的测试码流：用本机任一档编码器，把 `frames` 帧有分量的合成画面编出来。
///
/// 画面逐帧都变（合成噪声），解码端没法靠「跳过」糊弄，量出来的是真开销。返回每个访问单元
/// 和它是不是关键帧。本机编不了这种码流就报错——那种情况的解码能力验证不了，调用方决定怎么报。
pub fn encode_test_stream(
    codec: Codec,
    resolution: Resolution,
    frames: u8,
) -> Result<Vec<(Vec<u8>, bool)>> {
    let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
        .map_err(Error::InvalidConfig)?;
    // 整段编码期间持有 MFT 建立锁（和探测一样）；守卫声明在最前面，最后才释放
    let _setup = rc_win32core::mf::lock_transform_setup();
    let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
    let (width, height) = (resolution.width, resolution.height);
    let source = shared
        .create_nv12_texture(width, height)
        .map_err(Error::InvalidConfig)?;
    let resource: ID3D11Resource = source
        .clone()
        .cast()
        .map_err(|err| Error::InvalidConfig(format!("测试纹理转资源失败：{err}")))?;
    upload_nv12(
        &shared,
        &resource,
        width,
        height,
        &synthetic_nv12(width, height, 0),
    );
    let mut encoder = MfEncoder::with_tier_locked(
        EncoderConfig {
            codec,
            resolution,
            fps: 30,
            bitrate_bps: 16_000_000,
            ..EncoderConfig::default()
        },
        EncoderTier::Auto,
    )?;
    let frame = CapturedFrame {
        texture: rc_capture::FrameTexture::D3D11(Interface::as_raw(&source)),
        timestamp: Timestamp(1),
        dirty: None,
        seq: rc_types::CaptureSeq(1),
        is_repeat: false,
        resource_guard: None,
    };
    let deadline = Timestamp(1 + PROBE_BUDGET_US);
    let mut stream = Vec::with_capacity(usize::from(frames));
    for index in 0..frames {
        if index > 0 {
            upload_nv12(
                &shared,
                &resource,
                width,
                height,
                &synthetic_nv12(width, height, index),
            );
        }
        let (encoded, _) = encoder.encode_frame(&frame, index == 0, deadline)?;
        if encoded.data.is_empty() {
            return Err(Error::InvalidConfig(format!(
                "{} 第 {} 帧没吐出码流",
                encoder.info().mft,
                index + 1
            )));
        }
        stream.push((encoded.data, encoded.is_keyframe));
    }
    if stream.first().map_or(true, |(_, keyframe)| !keyframe) {
        return Err(Error::InvalidConfig(format!(
            "{} 吐出的首帧不是关键帧",
            encoder.info().mft
        )));
    }
    Ok(stream)
}

/// 软件编码档的吞吐上限（px/s）：按实测中位耗时折算，留两成余量，再压到保守上限以内。
fn software_pixel_rate(width: u32, height: u32, median_encode_us: u64) -> u64 {
    if median_encode_us == 0 {
        return SW_PIXEL_RATE;
    }
    let measured = u64::from(width) * u64::from(height) * 1_000_000 * 4 / (median_encode_us * 5);
    measured.min(SW_PIXEL_RATE)
}

/// 把紧密排布的 NV12 上传到纹理（探测用）。
fn upload_nv12(
    shared: &SharedDevice,
    resource: &ID3D11Resource,
    width: u32,
    _height: u32,
    pixels: &[u8],
) {
    unsafe {
        shared.context().UpdateSubresource(
            resource,
            0,
            None,
            pixels.as_ptr() as *const core::ffi::c_void,
            width,
            0,
        );
    }
}

/// 合成测试画面（NV12，紧密排布）：亮度按 8×8 小块取随机底色、块内再叠小幅噪声，
/// 色度取中性——像满屏文字的桌面，比纯色难编得多，又不像白噪声那样极端。
fn synthetic_nv12(width: u32, height: u32, frame: u8) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let mut pixels = vec![0u8; w * h * 3 / 2];
    for y in 0..h {
        for x in 0..w {
            let block = mix32((y as u32 / 8) << 16 | (x as u32 / 8) | (u32::from(frame) << 24));
            let noise = mix32(x as u32 | (y as u32) << 16 | (u32::from(frame) << 24));
            pixels[y * w + x] = (block & 0xC0 | (noise & 0x1F)) as u8;
        }
    }
    pixels[w * h..].fill(0x80);
    pixels
}

/// 低偏差的 32 位散列（「lowbias32」，掺入固定种子，输入 0 也不会散成 0），给合成画面取伪随机数。
fn mix32(mut z: u32) -> u32 {
    z = (z ^ 0x9e37_79b9).wrapping_mul(0x21f0_aaad);
    z = (z ^ (z >> 15)).wrapping_mul(0x735a_2d97);
    z ^ (z >> 15)
}

#[cfg(test)]
mod tests {
    use super::{
        av1_first_frame_is_key, detect_keyframe, h264_first_slice_is_idr, hevc_first_slice_is_idr,
        read_leb128, software_pixel_rate, synthetic_nv12, EncoderInfo, EncoderTier, SW_PIXEL_RATE,
    };
    use rc_encode::{Codec, EncoderConfig};
    use rc_types::Resolution;

    #[test]
    fn h264_idr_is_detected_from_the_first_slice_nal_type() {
        // SPS(7) + PPS(8) + IDR 片(5)
        let idr = [
            0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65, 0x88,
        ];
        // SPS + PPS + 非 IDR 片(1)
        let p = [
            0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x41, 0x9a,
        ];
        assert_eq!(h264_first_slice_is_idr(&idr), Some(true));
        assert_eq!(h264_first_slice_is_idr(&p), Some(false));
        assert_eq!(h264_first_slice_is_idr(&[0, 0, 0, 1, 0x67, 0x42]), None);
    }

    /// 拼一个带长度字段的 OBU：`obu_type` + `leb128(payload.len())` + 载荷。
    fn obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![(obu_type << 3) | 0x02];
        let mut size = payload.len() as u32;
        loop {
            let byte = (size & 0x7F) as u8;
            size >>= 7;
            out.push(if size == 0 { byte } else { byte | 0x80 });
            if size == 0 {
                break;
            }
        }
        out.extend_from_slice(payload);
        out
    }

    const OBU_SEQUENCE_HEADER: u8 = 1;
    const OBU_FRAME_HEADER: u8 = 3;
    const OBU_FRAME: u8 = 6;

    #[test]
    fn hevc_idr_and_cra_are_keyframes_after_parameter_sets() {
        // VPS(32) SPS(33) PPS(34) + IDR_W_RADL(19)
        let idr = [
            0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x42, 1, 0, 0, 0, 1, 0x44, 1, 0, 0, 0, 1, 0x26, 1,
        ];
        // 前缀 SEI(39) + TRAIL_R(1)
        let p = [0, 0, 0, 1, 0x4E, 1, 4, 0, 0, 0, 1, 0x02, 1];
        assert_eq!(hevc_first_slice_is_idr(&idr), Some(true));
        assert_eq!(hevc_first_slice_is_idr(&p), Some(false));
        // CRA(21)、BLA_W_LP(16)
        assert_eq!(hevc_first_slice_is_idr(&[0, 0, 0, 1, 0x2A, 1]), Some(true));
        assert_eq!(hevc_first_slice_is_idr(&[0, 0, 0, 1, 0x20, 1]), Some(true));
        assert_eq!(hevc_first_slice_is_idr(&[0, 0, 0, 1, 0x40, 1]), None);
    }

    #[test]
    fn av1_key_frame_is_read_from_the_first_frame_obu() {
        // 序列头（reduced_still_picture_header = 0）+ 帧头：show_existing_frame=0，frame_type=0（KEY）
        let key = [
            obu(OBU_SEQUENCE_HEADER, &[0x00, 0x00]),
            obu(OBU_FRAME_HEADER, &[0x00, 0x20]),
        ]
        .concat();
        // frame_type=1（INTER）
        let inter = [
            obu(OBU_SEQUENCE_HEADER, &[0x00, 0x00]),
            obu(OBU_FRAME, &[0x20, 0x00]),
        ]
        .concat();
        // show_existing_frame=1
        let existing = [
            obu(OBU_SEQUENCE_HEADER, &[0x00, 0x00]),
            obu(OBU_FRAME, &[0x80, 0x00]),
        ]
        .concat();
        assert_eq!(av1_first_frame_is_key(&key), Some(true));
        assert_eq!(av1_first_frame_is_key(&inter), Some(false));
        assert_eq!(av1_first_frame_is_key(&existing), Some(false));
        // 序列头说这是静帧流（reduced_still_picture_header = 1）：帧头里没有 frame_type，每一帧都是关键帧
        let still = [
            obu(OBU_SEQUENCE_HEADER, &[0x08, 0x00]),
            obu(OBU_FRAME, &[0x20, 0x00]),
        ]
        .concat();
        assert_eq!(av1_first_frame_is_key(&still), Some(true));
        // 没有长度字段的 OBU（最后一帧才允许）：判不了
        assert_eq!(av1_first_frame_is_key(&[0x10, 0x00]), None);
        // 截断的载荷：判不了，不 panic
        assert_eq!(av1_first_frame_is_key(&obu(OBU_FRAME, &[0x00])[..2]), None);
    }

    #[test]
    fn leb128_decodes_short_and_long_forms() {
        assert_eq!(read_leb128(&[0x05]), Some((5, 1)));
        assert_eq!(read_leb128(&[0xE5, 0x8E, 0x26]), Some((624_485, 3)));
        // 8 个字节都带续位：溢出，判不了
        assert_eq!(read_leb128(&[0xFF; 8]), None);
        assert_eq!(read_leb128(&[]), None);
    }

    #[test]
    fn bitstream_wins_then_the_sample_picture_type_then_nothing() {
        // 码流说是 P 帧：样本和请求都说是关键帧也不算（解码端看的就是码流）
        let h264_p = [0, 0, 0, 1, 0x41, 0x9a];
        assert_eq!(detect_keyframe(Codec::H264, &h264_p, Some(0)), Some(false));
        // 码流判不了：看样本上的图片类型（IDR = 0 / P = 1）
        assert_eq!(detect_keyframe(Codec::H264, &[], Some(0)), Some(true));
        assert_eq!(detect_keyframe(Codec::H264, &[], Some(1)), Some(false));
        // 图片类型不是认识的三个值之一：等于没有
        assert_eq!(detect_keyframe(Codec::H264, &[], Some(7)), None);
        assert_eq!(detect_keyframe(Codec::H264, &[], None), None);
        assert_eq!(detect_keyframe(Codec::Av1, &[], None), None);
    }

    #[test]
    fn pixel_rate_takes_the_smaller_of_the_driver_report_and_the_tier_ceiling() {
        let nvidia = EncoderInfo {
            codec: Codec::Hevc,
            mft: "NVIDIA HEVC Encoder MFT".into(),
            hardware: true,
            reported_pixel_rate: Some(400_000_000),
            force_keyframe: true,
        };
        // 驱动报得比保守值低：信驱动的（弱显卡扛不动就是扛不动）
        assert_eq!(nvidia.pixel_rate(), 400_000_000);
        // 驱动报得再高，也不超过档位的保守值
        let boastful = EncoderInfo {
            reported_pixel_rate: Some(1_000_000_000),
            ..nvidia.clone()
        };
        assert_eq!(boastful.pixel_rate(), 600_000_000, "HEVC 硬件档的保守值");
        let quiet = EncoderInfo {
            reported_pixel_rate: Some(0),
            ..nvidia.clone()
        };
        assert_eq!(quiet.pixel_rate(), 600_000_000, "驱动没报按保守值");
        let software = EncoderInfo {
            hardware: false,
            reported_pixel_rate: Some(9_000_000_000),
            ..nvidia.clone()
        };
        assert_eq!(
            software.pixel_rate(),
            SW_PIXEL_RATE,
            "软件档不采信自报的吞吐：CPU 编码慢是事实"
        );
        assert_eq!(software.max_resolution().height, 1080);
        assert_eq!(quiet.max_resolution(), super::hw_max_resolution());
    }

    #[test]
    fn software_pixel_rate_follows_the_measured_median_with_margin_and_a_ceiling() {
        // 1080p 每帧 60 ms：约 27.6M px/s（留两成余量后）
        assert_eq!(
            software_pixel_rate(1920, 1080, 60_000),
            2_073_600 * 1_000_000 * 4 / (60_000 * 5)
        );
        // 每帧 20 ms：折算 83M，压到保守上限
        assert_eq!(software_pixel_rate(1920, 1080, 20_000), SW_PIXEL_RATE);
        assert_eq!(
            software_pixel_rate(640, 360, 0),
            SW_PIXEL_RATE,
            "没量到按上限"
        );
    }

    #[test]
    fn synthetic_frame_has_both_planes_and_changes_between_frames() {
        let first = synthetic_nv12(64, 32, 0);
        assert_eq!(first.len(), 64 * 32 * 3 / 2);
        assert!(
            first[64 * 32..].iter().all(|&c| c == 0x80),
            "色度平面取中性"
        );
        assert!(first[..64 * 32].iter().any(|&y| y != 0), "亮度不是一片黑");
        // 第一行里有亮有暗（不是一块纯色），隔一帧画面也变
        let row = &first[..64];
        assert_ne!(row.iter().min(), row.iter().max());
        assert_ne!(first, synthetic_nv12(64, 32, 1));
    }

    #[test]
    fn software_tier_accepts_no_more_than_1080p() {
        assert!(super::software_tier_accepts(Resolution::new(1920, 1080)));
        assert!(super::software_tier_accepts(Resolution::new(1280, 720)));
        assert!(!super::software_tier_accepts(Resolution::new(2560, 1440)));
        assert!(!super::software_tier_accepts(Resolution::new(1920, 1200)));
        assert!(!super::software_tier_accepts(Resolution::new(3840, 2160)));
    }

    #[test]
    fn tier_filtering_keeps_only_the_requested_kind() {
        assert!(!EncoderTier::Auto.skips(true));
        assert!(!EncoderTier::Auto.skips(false));
        assert!(!EncoderTier::Hardware.skips(true));
        assert!(EncoderTier::Hardware.skips(false));
        assert!(EncoderTier::Software.skips(true));
        assert!(!EncoderTier::Software.skips(false));
    }

    /// 实机：各 codec 的硬件档 / 软件档各自过不过自测（没有的那档允许失败，但不许 panic）。
    /// `cargo test -p rc-encode-mf probe_all_tiers -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn probe_all_tiers() {
        let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
            .expect("COM");
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            for (tier, size) in [
                (EncoderTier::Hardware, (1920, 1080)),
                (EncoderTier::Software, (1280, 720)),
            ] {
                let result = super::probe_encoder(
                    EncoderConfig {
                        codec,
                        resolution: Resolution::new(size.0, size.1),
                        fps: 30,
                        bitrate_bps: 4_000_000,
                        ..EncoderConfig::default()
                    },
                    tier,
                );
                match result {
                    Ok(probe) => eprintln!(
                        "{codec:?} {tier:?}: {} 吞吐 {} px/s（驱动自报 {:?}，{}强制关键帧）",
                        probe.info.mft,
                        probe.pixel_rate,
                        probe.info.reported_pixel_rate,
                        if probe.info.force_keyframe {
                            "支持按需"
                        } else {
                            "不支持按需"
                        }
                    ),
                    Err(err) => eprintln!("{codec:?} {tier:?}: 不可用（{err}）"),
                }
            }
        }
    }

    /// 实机：硬件档的分辨率阶梯——每种 codec 从 4K 往下逐级试，看哪一级过得了自测。
    ///
    /// 顺序敏感的问题靠环境变量区分：`RC_LADDER`（`H264:3840x2160,Hevc:1920x1080`，只跑这几项）、
    /// `RC_LADDER_REPEAT`（每项重复几次）、`RC_LADDER_DELAY_MS`（两次之间等多久）。
    /// `cargo test -p rc-encode-mf hardware_resolution_ladder -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn hardware_resolution_ladder() {
        let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
            .expect("COM");
        let ladder: Vec<(Codec, u32, u32)> = match std::env::var("RC_LADDER") {
            Ok(spec) => spec
                .split(',')
                .map(|item| {
                    let (codec, size) =
                        item.split_once(':').expect("RC_LADDER 形如 H264:1920x1080");
                    let (width, height) = size.split_once('x').expect("尺寸形如 1920x1080");
                    (
                        match codec {
                            "H264" => Codec::H264,
                            "Hevc" => Codec::Hevc,
                            "Av1" => Codec::Av1,
                            other => panic!("不认识的 codec：{other}"),
                        },
                        width.parse().expect("宽"),
                        height.parse().expect("高"),
                    )
                })
                .collect(),
            Err(_) => [
                (4096, 2304),
                (3840, 2160),
                (2560, 1440),
                (1920, 1080),
                (1280, 720),
                (640, 360),
            ]
            .into_iter()
            .flat_map(|size| [(Codec::H264, size.0, size.1), (Codec::Hevc, size.0, size.1)])
            .collect(),
        };
        let repeat: usize = std::env::var("RC_LADDER_REPEAT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1);
        let delay = std::time::Duration::from_millis(
            std::env::var("RC_LADDER_DELAY_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
        );
        for _ in 0..repeat {
            for (codec, width, height) in &ladder {
                let result = super::probe_encoder(
                    EncoderConfig {
                        codec: *codec,
                        resolution: Resolution::new(*width, *height),
                        fps: 30,
                        bitrate_bps: 8_000_000,
                        ..EncoderConfig::default()
                    },
                    EncoderTier::Hardware,
                );
                match result {
                    Ok(probe) => eprintln!(
                        "{codec:?} {width}x{height}: 过（{}，吞吐 {} px/s）",
                        probe.info.mft, probe.pixel_rate
                    ),
                    Err(err) => eprintln!("{codec:?} {width}x{height}: 不过（{err}）"),
                }
                std::thread::sleep(delay);
            }
        }
    }

    /// 实机：硬件编码器在「不是创建 D3D11 设备的那条线程」上建，会不会坏。
    /// `RC_CONCURRENT_MODE`：`main`（全在主线程）/ `one-worker`（一条工作线程）/
    /// `device-main`（设备主线程建、工作线程用）/ `device-worker`（设备工作线程建、主线程用）/
    /// `three-workers`（三条工作线程各建 8 次，后台探测和会话编码器撞车的样子）。
    /// `cargo test -p rc-encode-mf concurrent_creation -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn concurrent_creation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        fn burst(failures: &AtomicUsize, name: &str, count: usize) {
            let _com =
                rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
                    .expect("COM");
            for index in 0..count {
                let codec = if index % 2 == 0 {
                    Codec::H264
                } else {
                    Codec::Hevc
                };
                let result = super::probe_encoder(
                    EncoderConfig {
                        codec,
                        resolution: Resolution::new(1920, 1080),
                        fps: 30,
                        bitrate_bps: 8_000_000,
                        ..EncoderConfig::default()
                    },
                    EncoderTier::Hardware,
                );
                if let Err(err) = result {
                    failures.fetch_add(1, Ordering::Relaxed);
                    eprintln!("{name} 建编码器失败：{codec:?} {err}");
                }
            }
        }
        let failures = AtomicUsize::new(0);
        let failures = &failures;
        let mode = std::env::var("RC_CONCURRENT_MODE").unwrap_or_default();
        match mode.as_str() {
            "main" => burst(failures, "主线程", 12),
            "one-worker" => std::thread::scope(|s| {
                s.spawn(|| burst(failures, "工作线程", 12));
            }),
            "device-main" => {
                rc_d3d11::SharedDevice::get().expect("D3D11");
                std::thread::scope(|s| {
                    s.spawn(|| burst(failures, "工作线程（设备是主线程建的）", 12));
                });
            }
            "device-worker" => {
                std::thread::scope(|s| {
                    s.spawn(|| burst(failures, "工作线程（只建设备 + 1 次）", 1));
                });
                burst(failures, "主线程（设备是工作线程建的）", 12);
            }
            _ => std::thread::scope(|s| {
                for worker in 0..3 {
                    let name = format!("三条工作线程 #{worker}（各 8 次）");
                    s.spawn(move || burst(failures, &name, 8));
                }
            }),
        }
        let failures = failures.load(Ordering::Relaxed);
        eprintln!("模式 {mode:?}：失败 {failures} 次");
        assert_eq!(failures, 0, "建硬件编码器一次都不许失败");
    }

    /// 实机：各档「按需强制关键帧」哪套机制真的生效——第 5 帧要一个 IDR，看码流里是不是。
    /// `cargo test -p rc-encode-mf forced_idr_lands -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn forced_idr_lands() {
        use super::*;
        let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
            .expect("COM");
        let shared = SharedDevice::get().expect("D3D11");
        let (width, height) = (1920u32, 1080u32);
        for codec in [Codec::H264, Codec::Hevc] {
            for tier in [EncoderTier::Hardware, EncoderTier::Software] {
                {
                    let cfg = EncoderConfig {
                        codec,
                        resolution: Resolution::new(width, height),
                        fps: 30,
                        bitrate_bps: 4_000_000,
                        ..EncoderConfig::default()
                    };
                    let Ok(mut encoder) = MfEncoder::with_tier(cfg, tier) else {
                        eprintln!("{codec:?} {tier:?}: 这一档没有");
                        break;
                    };
                    let source = shared.create_nv12_texture(width, height).unwrap();
                    let resource: ID3D11Resource = source.clone().cast().unwrap();
                    let frame = CapturedFrame {
                        texture: rc_capture::FrameTexture::D3D11(Interface::as_raw(&source)),
                        timestamp: Timestamp(1),
                        dirty: None,
                        seq: rc_types::CaptureSeq(1),
                        is_repeat: false,
                        resource_guard: None,
                    };
                    let mut keyframes = Vec::new();
                    for index in 0..8u8 {
                        upload_nv12(
                            &shared,
                            &resource,
                            width,
                            height,
                            &synthetic_nv12(width, height, index),
                        );
                        let result = encoder.encode_frame(
                            &frame,
                            index == 4 || index == 6,
                            Timestamp(1 + PROBE_BUDGET_US),
                        );
                        match result {
                            Ok((_, detected)) => keyframes.push(detected),
                            Err(err) => {
                                keyframes.push(None);
                                eprintln!("  第 {} 帧编码失败：{err}", index + 1);
                            }
                        }
                    }
                    eprintln!(
                        "{codec:?} {tier:?} {}: 逐帧关键帧判定 {keyframes:?}；{}",
                        encoder.info().mft,
                        if encoder.info().force_keyframe {
                            "强制关键帧有效"
                        } else {
                            "已改走固定 GOP"
                        }
                    );
                }
            }
        }
    }
}
