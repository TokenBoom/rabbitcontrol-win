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
//! H.264 / HEVC 是 Annex-B（自带 `00 00 00 01` 起始码），AV1 是 OBU。H.264 / HEVC 一律以
//! 码流中的图像切片判关键帧：若驱动把参数集等非图像数据和切片拆成多包输出，会自动合并到
//! 图像切片再判定，绝不把纯参数集样本伪标为 IDR；AV1 判不出时回退样本图片类型。
//! 首个输出之后编码器可能要求更换输出类型（`MF_E_TRANSFORM_STREAM_CHANGE`），按它给的第一种设上再取。
//!
//! # 闭合 GOP 与吞吐上限都按实测（core v0.2.15）
//!
//! core 的管线按「一帧进一帧出、先编的先到」运转（E3 / E4），并拿能力表里的
//! `max_pixel_rate` 判定「120 fps 时这个 codec 顶不顶得住」。这两件事都不能靠「参数写了」
//! 「常量写了多大」来保证：
//!
//! - **闭合 GOP**：建编码器时写「无 B 帧」（`CODECAPI_AVEncMPVDefaultBPictureCount = 0`）和
//!   「不开开放 GOP」（`CODECAPI_AVEncMPVGOPOpen = 0`），听没听要看码流——微软的两个软件
//!   编码器 `IsSupported` 都说认，读回来却是空的。所以能力探测把编出来的帧交给
//!   [`GopInspector`] 读片类型和随机接入点：出现 B 片、前导图像（HEVC RASL）或隐藏关键帧
//!   （AV1），这一档就不用（[`probe_encoder`]）。开发机四个编码器实测都是闭合的 IDR
//!   （NVIDIA 的两个不认这两个键，出来的本来就是闭合的）。顺带一个发现：两个 HEVC 编码器
//!   都把 IDR 的片类型标成 P，核对器把随机接入点一律按帧内计。
//! - **吞吐**：硬件档不照封顶报。量突发上限的那 16 帧噪声帧顺手计时，中位耗时折成 px/s
//!   （留两成余量），再和驱动自报、按 codec 的封顶取小（[`hardware_pixel_rate`]）。开发机
//!   的 GTX 970 驱动不上报吞吐：HEVC 按封顶能报 750M px/s，实测只有 213M；H.264 实测
//!   365M，封顶 280M 仍然更小。
//!
//! # 码率、突发上限与时间戳（core v0.2.12 的编码端契约）
//!
//! core 的 Pacer 以目标码率的 `2.0×` 排空，队列里积压超过 100 ms 的字节上限就整帧淘汰。
//! 编码器一口气吐出一个大帧，排空跟不上，后面排队的 P 帧就被挤掉。所以每台硬件编码器
//! 在能力探测时**实测**一遍突发上限守不守：守得住的会话里设 VBV 缓冲（见 [`BurstPlan`]），
//! 守不住、或者设了反而坏事（微软的软件编码器就是）的照旧用默认码控。
//!
//! 送进编码器的样本时间戳是**单调的 VFR PTS**（[`MonotonicPts`]）：帧间隔取自采集
//! 时间戳的差值，上限钳在一个帧周期——桌面静止再久，下一帧也只按一个帧周期的预算给。
//!
//! # 轻载码率：macOS 的两个做法在 MF 上都不采纳（core v0.2.14）
//!
//! macOS 端 VideoToolbox 编码器在 v0.2.12 做了两件事：按脏区把轻载时的目标码率降到
//! `0.55× / 0.25× / 0.20×`（`ContentAdaptiveRateController`），峰值上限收到 `1.35×`。
//! 用像真实桌面的画面（系统字体的文档和代码）在这台开发机上量过，MF 上都不能照搬：
//!
//! - **轻载衰减会伤文字**。现状下轻载本来就不高（光标闪 2–4 Mbps、打字 0.2–3.4 Mbps，
//!   上限 14 Mbps）；开了衰减只省零点几到 1.6 Mbps，而 MF 的硬件编码器是 CBR——调低目标
//!   码率就是直接调低每帧的比特预算，慢速打字时敲出来的字从 49 dB 掉到 33–36 dB，
//!   HEVC 连静止的文字都被带糊 6 dB。VideoToolbox 是质量驱动的 VBR，降码率不伤文字，
//!   所以它能这么做。实网 UDP 直连轻载飙到 35 Mbps 的根因在 core 的探测码率不认手动
//!   上限，core v0.2.14 已经修了。
//! - **峰值 `1.35×` 不比 CBR 紧**：峰值受限 VBR 在轻载下和 CBR 几乎一样，满屏噪声时
//!   反而更松（H.264 在 14 Mbps 目标下 14.61 → 17.57 Mbps）。兜住突发和码率的是 VBV。
//!
//! 所以 Windows 被控端保持 CBR + 探测出来的 VBV。那套衰减逻辑留在测试里当对照工具
//! （`hardware_light_load`，三个变体一张表），换别的显卡可以重跑。
//!
//! 这一套的数值都是在这台开发机（GTX 970 的 NVIDIA H.264 / HEVC 硬编、微软 H.264 / HEVC
//! 软编）上实测出来的，结论和量法见各类型的文档；别的显卡由探测当场量。
//!
//! COM：Media Foundation 要求调用线程初始化过 COM 套间。编码器可能被移交给别的线程
//! 使用，所以按线程各做一次配对的套间初始化（线程退出时释放）。

#![allow(unsafe_code)] // MF / D3D11 FFI 边界

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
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
    eAVScenarioInfo_DisplayRemoting, CODECAPI_AVEncCommonBufferSize,
    CODECAPI_AVEncCommonLowLatency, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPOpen, CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame,
    CODECAPI_AVEncVideoMaxNumRefFrame, CODECAPI_AVLowLatencyMode, CODECAPI_AVScenarioInfo,
    ICodecAPI, IMFActivate, IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType,
    IMFMediaTypeHandler, IMFSample, IMFTransform, METransformHaveOutput, METransformNeedInput,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFSampleExtension_VideoEncodePictureType, MFVideoFormat_AV1,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MF_EVENT_FLAG_NO_WAIT, MF_EVENT_TYPE,
    MF_E_BUFFERTOOSMALL, MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_E_UNSUPPORTED_D3D_TYPE, MF_LOW_LATENCY, MF_MT_AVG_BITRATE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VIDEO_MAX_MB_PER_SEC,
};

use rc_win32core::mf::{MfGuard, MftInfo};

use crate::bitstream::{GopInspector, GopSummary};

/// 事件轮询间隔。
const EVENT_POLL: Duration = Duration::from_millis(1);
/// 取走迟到输出的等待上限（它本来就已经产生了）。
const LATE_OUTPUT_WAIT: Duration = Duration::from_millis(200);
/// 普通帧输出等待下限（微秒）：低吞吐核显单帧耗时可能高于调度预算。
const MIN_FRAME_OUTPUT_BUDGET_US: u32 = 60_000;
/// 关键帧输出等待下限（微秒）：首帧或恢复帧耗时更长，避免超时丢弃触发连续重编。
const MIN_IDR_OUTPUT_BUDGET_US: u32 = 200_000;
/// 调用方提供的输出缓冲起步大小（4 MiB，再加半秒码率）：一帧码流再大也到不了这个数，
/// 真不够（`MF_E_BUFFERTOOSMALL`）就翻倍。
const OUTPUT_BUFFER_MIN: u32 = 4 * 1024 * 1024;
/// 输出缓冲的上限：再大的码流单帧也用不着。
const OUTPUT_BUFFER_MAX: u32 = 64 * 1024 * 1024;
/// 一个宏块的像素数（16×16）：驱动的吞吐上限按宏块报。
const PIXELS_PER_MACROBLOCK: u64 = 16 * 16;
/// 硬件编码档的保守吞吐封顶（px/s，依次是 H.264 / HEVC / AV1）：驱动没报时直接用它当上限，
/// 报了取两者较小。H.264 280M、HEVC 750M 和 core 的默认能力表、macOS 上报的一致（HEVC 是
/// core v0.2.15 的高刷预算，之前这里是 600M）；AV1 沿用原值。**它只是封顶**：能力探测还会
/// 实测这台编码器的吞吐（[`measured_throughput`]），实测更低就按实测报。
const DEFAULT_HW_PIXEL_RATE: [u64; 3] = [280_000_000, 750_000_000, 400_000_000];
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
    /// 给这台编码器设的 VBV 缓冲（字节），也就是它的突发上限；`None` = 默认码控、没设
    /// （为什么没设见 [`BurstPlan`]）。
    pub vbv_bytes: Option<u32>,
    /// 设了 VBV 的话编码器接不接受（`CODECAPI_AVEncCommonBufferSize`）。设了也白设的
    /// 编码器照旧按自己的默认缓冲吐码流。
    pub vbv_accepted: bool,
}

impl EncoderInfo {
    /// 这台编码器按型号说的吞吐上限（px/s），还没算实测。硬件档：驱动报了取「驱动的数值」
    /// 与档位保守值里较小的那个，没报用保守值；软件档一律按保守值——CPU 编码慢是事实，
    /// 不采信自报。实际上报的还要再和实测取小（[`hardware_pixel_rate`]）。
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

/// 按目标编码卡 `LUID` 枚举「NV12 进、该 codec 出」的编码 MFT（硬件在前、软件在后）。
///
/// - 当 `adapter_luid` 为有效硬件 LUID 时，硬件档通过 `MFTEnum2(MFT_ENUM_ADAPTER_LUID)` 精准绑定到目标显卡，
///   彻底杜绝双卡环境下枚举并激活另一张卡的硬件编码 MFT；
/// - 软件兜底档不绑定硬件 LUID，单独追加在硬件候选之后；
/// - 若 `MFTEnum2` 失败或无有效 LUID，平滑回退全量 `enumerate_transforms`。
fn encoder_candidates_for_luid(
    codec: Codec,
    adapter_luid: Option<u64>,
) -> std::result::Result<Vec<(MftInfo, IMFActivate)>, String> {
    use windows::Win32::Media::MediaFoundation::{
        MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_ENUM_FLAG_SYNCMFT,
    };
    if let Some(luid) = adapter_luid.filter(|&v| v != 0) {
        let hw_flags = MFT_ENUM_FLAG_HARDWARE
            | MFT_ENUM_FLAG_ASYNCMFT
            | MFT_ENUM_FLAG_SYNCMFT
            | MFT_ENUM_FLAG_SORTANDFILTER;
        if let Ok(mut hw) = rc_win32core::mf::enumerate_hardware_transforms_for_luid(
            MFT_CATEGORY_VIDEO_ENCODER,
            Some(MFVideoFormat_NV12),
            Some(output_subtype(codec)),
            hw_flags,
            luid,
        ) {
            hw.retain(|(info, _)| info.hardware);
            let sw_flags =
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
            if let Ok(sw) = rc_win32core::mf::enumerate_transforms(
                MFT_CATEGORY_VIDEO_ENCODER,
                Some(MFVideoFormat_NV12),
                Some(output_subtype(codec)),
                sw_flags,
            ) {
                hw.extend(sw.into_iter().filter(|(info, _)| !info.hardware));
            }
            return Ok(hw);
        }
    }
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
    /// 驱动单独先吐出的非图像前导数据（如参数集），等待拼接到下一个图像切片前。
    pending_non_vcl_prefix: Vec<u8>,
    /// 过载或非图像丢帧的累计次数，用于告警限频。
    overload_warn_count: u32,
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
    /// 输入样本的时间戳（单调的 VFR PTS）。
    pts: MonotonicPts,
    /// 这台编码器的突发上限方案；改码率时 VBV 跟着换算。
    burst_plan: BurstPlan,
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

/// 送进编码器的样本时间戳：单调的 VFR PTS（单位微秒）。
///
/// 帧间隔取采集时间戳（`CapturedFrame::timestamp`，微秒）的差值，不再每帧加一个固定的
/// 帧间隔。采集时间戳是 `u32` 微秒，约 71.6 分钟回绕一次，差值按回绕算。
///
/// 间隔钳在 **1 ms 到一个帧周期**之间：
/// - **上限一个帧周期**：码控按「这一帧隔了多久」给它攒预算，静止多久之后来的那一帧
///   最多只按一个帧周期算。实测里唯一看时间戳的编码器（微软的 HEVC 扩展）正是这样：
///   稀疏帧（每 200 ms 一帧）带真实间隔，每帧从 20 KiB 涨到 90 KiB 上下，单帧最大 1.5 MB；
///   NVIDIA 的硬编和微软的 H.264 软编根本不看时间戳，钳不钳都一样。macOS 端的
///   VideoToolbox 编码器在低延迟码控关着时也是钳到一个帧周期（`MonotonicVfrPts`）。
/// - **下限 1 ms**：时间戳相同、甚至倒退（合成测试帧、采集重建）时也严格单调，
///   不给编码器零长度或倒退的帧。
#[derive(Debug)]
struct MonotonicPts {
    /// 单步间隔的上限（微秒）：一个帧周期。
    max_step_us: u32,
    /// 上一帧的采集时间戳。
    last_frame_ts_us: Option<u32>,
    /// 当前 PTS。
    pts_us: i64,
}

/// 单步间隔的下限（微秒）。
const MIN_PTS_STEP_US: u32 = 1_000;

impl MonotonicPts {
    /// 按帧率定上限：一个帧周期。
    fn new(fps: u32) -> Self {
        Self {
            max_step_us: (1_000_000 / fps.max(1)).max(MIN_PTS_STEP_US),
            last_frame_ts_us: None,
            pts_us: 0,
        }
    }

    /// 记下这一帧的采集时间戳，返回它的 PTS 与距上一帧的间隔（微秒）。首帧按一个帧周期算。
    fn advance(&mut self, frame_ts_us: u32) -> (i64, u32) {
        let step_us = match self.last_frame_ts_us {
            None => self.max_step_us,
            Some(prev) => {
                // 回绕（prev 接近 u32::MAX、这一帧从 0 附近重新开始）相减仍是小正数；
                // 真倒退会得到接近 u32::MAX 的数，按「不知道隔了多久」处理，取下限
                let raw = frame_ts_us.wrapping_sub(prev);
                if raw > u32::MAX / 2 {
                    MIN_PTS_STEP_US
                } else {
                    raw.clamp(MIN_PTS_STEP_US, self.max_step_us)
                }
            }
        };
        self.last_frame_ts_us = Some(frame_ts_us);
        self.pts_us = self.pts_us.saturating_add(i64::from(step_us));
        (self.pts_us, step_us)
    }
}

/// 突发上限：这台编码器的码控怎么设。能力探测时**实测**出来，会话照着用。
///
/// core 的 Pacer 以目标码率的 `2.0×` 排空，队列积压超过 100 ms 的字节上限就整帧淘汰
/// （上限见 [`pacer_byte_cap`]）。编码器按自己的默认缓冲吐码流时动不动就是几百 KiB 的
/// 大帧：开发机的 NVIDIA H.264 在 1080p / 14 Mbps 下满屏运动出过 408 KiB 的帧，HEVC
/// 在光标闪烁这种几乎不动的画面上也出过 420 KiB 的，都在那条上限之上。设了 VBV 缓冲，
/// 一口气的上限就是缓冲本身。
///
/// # 实测出来的三条规矩
///
/// 1. **码控要在设输入 / 输出类型之前写**。NVIDIA 的编码器在类型设好之后再写
///    `BufferSize` / 码控模式，一概「收下不办」——返回成功，输出逐字节不变；写到前面
///    才生效。运行中改平均码率倒是随时认。
/// 2. **VBV 取多大没有通吃的数**。开发机的 NVIDIA H.264 取 500 ms 首帧不缩，最大帧从
///    408 KiB 降到 85 KiB；同一个 500 ms 给 NVIDIA HEVC，首帧从 40.4 dB 掉到 27.4 dB
///    （静止画面没有后续帧，就一直停在这糊掉的首帧上），它要 2 s 才保得住。所以不写死，
///    探测时从 500 ms 试起，首帧被压扁就放宽到 2 s（[`probe_burst`]）。
/// 3. **有的编码器设了反而坏事**。微软的 H.264 软编设了小缓冲，满屏运动从目标 14 Mbps
///    飙到 49 Mbps；HEVC 扩展根本不认（单帧还是 1.5 MB）。测不过就退回默认码控。
///
/// 软件档不测，一律默认码控（它只在没有硬编的机器上兜底 1080p）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BurstPlan {
    /// 没测过（还没探测、或探测没走到这一步）：按默认码控。
    Unchecked,
    /// 测过：设 VBV 没好处或有害，按默认码控。
    Default,
    /// 测过：设类型之前写码控，VBV 取这么多个毫秒的目标码率。
    Vbv(u64),
}

impl BurstPlan {
    /// 按目标码率算出 VBV 缓冲（字节）；默认码控是 `None`。
    fn vbv_bytes(self, bitrate_bps: u32) -> Option<u32> {
        match self {
            Self::Vbv(window_ms) => Some(vbv_buffer_bytes(bitrate_bps, window_ms)),
            Self::Unchecked | Self::Default => None,
        }
    }
}

/// 探测时依次试的 VBV 时长（毫秒）：从紧到松，第一个过的留下。
const BURST_WINDOWS_MS: [u64; 2] = [500, 2_000];

/// VBV 缓冲大小（字节）：目标码率 `window_ms` 毫秒的字节数。
pub fn vbv_buffer_bytes(bitrate_bps: u32, window_ms: u64) -> u32 {
    u32::try_from((u64::from(bitrate_bps) * window_ms) / 8_000).unwrap_or(u32::MAX)
}

/// core Pacer 的队列字节上限：目标码率 100 ms 的字节数，钳在 384 KiB 到 2 MiB 之间
/// （`rc-net` 的 `Pacer::max_queued_bytes`）。core 改了这里要跟着改。
pub fn pacer_byte_cap(bitrate_bps: u32) -> usize {
    let bytes = u64::from(bitrate_bps) / 8 * 100 / 1_000;
    bytes.clamp(384 * 1024, 2 * 1024 * 1024) as usize
}

/// 字节数换成 u64 相乘（溢出按最大值算，只会让判断更严）。
fn wide(bytes: usize) -> u64 {
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

/// 一台硬件编码器实测出来的结论，按 codec + MFT 名称记。探测线程写，会话读。
#[derive(Debug, Clone, Copy)]
struct Measured {
    /// 突发上限方案。
    burst: BurstPlan,
    /// 按码流核对的 GOP 构成（量突发上限的那十几帧顺带核的）；没量到是 `None`。
    gop: Option<GopSummary>,
    /// 实测吞吐上限（px/s，留过余量）；没量到是 `None`。
    throughput: Option<u64>,
}

fn measured() -> &'static Mutex<HashMap<(Codec, String), Measured>> {
    static TABLE: OnceLock<Mutex<HashMap<(Codec, String), Measured>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn measured_key(
    adapter: Option<&rc_d3d11::AdapterInfo>,
    codec: Codec,
    mft: &str,
) -> (Codec, String) {
    (
        codec,
        crate::reject_policy::mft_policy_key_for_adapter(adapter, mft),
    )
}

/// 这台编码器的突发上限方案；没测过是 [`BurstPlan::Unchecked`]（按默认码控走）。
pub fn burst_plan(codec: Codec, mft: &str) -> BurstPlan {
    burst_plan_for_adapter(None, codec, mft)
}

fn burst_plan_for_adapter(
    adapter: Option<&rc_d3d11::AdapterInfo>,
    codec: Codec,
    mft: &str,
) -> BurstPlan {
    measured()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&measured_key(adapter, codec, mft))
        .map(|measured| measured.burst)
        .unwrap_or(BurstPlan::Unchecked)
}

/// 这台硬件编码器按码流核出来的 GOP 构成（能力探测时量的）；没量过是 `None`。
pub fn gop_summary(codec: Codec, mft: &str) -> Option<GopSummary> {
    gop_summary_for_adapter(None, codec, mft)
}

fn gop_summary_for_adapter(
    adapter: Option<&rc_d3d11::AdapterInfo>,
    codec: Codec,
    mft: &str,
) -> Option<GopSummary> {
    measured()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&measured_key(adapter, codec, mft))
        .and_then(|measured| measured.gop)
}

/// 这台硬件编码器实测出来的吞吐上限（px/s，留过余量；能力探测时量的）；没量过是 `None`。
pub fn measured_throughput(codec: Codec, mft: &str) -> Option<u64> {
    measured_throughput_for_adapter(None, codec, mft)
}

fn measured_throughput_for_adapter(
    adapter: Option<&rc_d3d11::AdapterInfo>,
    codec: Codec,
    mft: &str,
) -> Option<u64> {
    measured()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&measured_key(adapter, codec, mft))
        .and_then(|measured| measured.throughput)
}

#[cfg(test)]
use crate::reject_policy::resolution_pixels;

/// 基准分辨率像素数（1080p）：若硬件编码器在此分辨率及以下自测失败，则全分辨率跳过。
#[cfg(test)]
const BASELINE_HW_PIXELS: u64 = 1920 * 1080;

/// 硬件编码 MFT 按分辨率记录的自测健康状态。
#[cfg(test)]
#[derive(Debug, Default, Clone, Copy)]
struct MftHealth {
    /// 自测通过的最大像素数。
    max_passed_pixels: u64,
    /// 自测失败的最小像素数；`Some(0)` 表示全分辨率均不可用。
    min_failed_pixels: Option<u64>,
}

#[cfg(test)]
impl MftHealth {
    fn record_pass(&mut self, pixels: u64) {
        self.max_passed_pixels = self.max_passed_pixels.max(pixels);
    }

    fn record_fail(&mut self, pixels: u64) {
        let limit = if pixels <= BASELINE_HW_PIXELS && self.max_passed_pixels == 0 {
            0
        } else {
            pixels
        };
        self.min_failed_pixels = Some(self.min_failed_pixels.map_or(limit, |prev| prev.min(limit)));
    }

    fn is_rejected(&self, pixels: u64) -> bool {
        self.min_failed_pixels
            .is_some_and(|limit| pixels >= limit && pixels > self.max_passed_pixels)
    }
}

/// 记录硬件编码 MFT 在指定适配器与分辨率下自测通过。
fn record_hw_mft_pass(
    adapter: Option<&rc_d3d11::AdapterInfo>,
    codec: Codec,
    mft: &str,
    resolution: Resolution,
) {
    crate::reject_policy::record_pass_for_adapter(adapter, codec, mft, resolution);
}

/// 记录硬件编码 MFT 在指定适配器与分辨率下按分类自测失败（区分正确性缺陷与瞬时/性能失败）。
fn record_hw_mft_fail_kind(
    adapter: Option<&rc_d3d11::AdapterInfo>,
    codec: Codec,
    mft: &str,
    resolution: Resolution,
    kind: crate::reject_policy::MftRejectKind,
) {
    crate::reject_policy::record_fail_for_adapter(adapter, codec, mft, resolution, kind);
}

/// 判断硬件编码 MFT 在指定适配器与目标分辨率是否应被跳过：`Correctness` 缺陷对 `Auto` 与 `Hardware` 均生效，
/// `TransientOrPerf` 仅在 `Auto` 下规避，避免手动尝试被单次性能/忙碌锁死（仅单次查询适配器键与表锁）。
fn is_hw_mft_rejected(
    adapter: Option<&rc_d3d11::AdapterInfo>,
    selection: Selection<'_>,
    codec: Codec,
    mft: &str,
    resolution: Resolution,
) -> bool {
    let check_correctness = matches!(
        selection,
        Selection::Tier(EncoderTier::Auto | EncoderTier::Hardware)
    );
    let check_transient = matches!(selection, Selection::Tier(EncoderTier::Auto));
    crate::reject_policy::is_rejected_for_selection_on_adapter(
        adapter,
        codec,
        mft,
        resolution,
        check_correctness,
        check_transient,
    )
}

/// 一次码控实测量到的数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BurstSample {
    /// 首帧（关键帧）的字节数。
    idr_bytes: usize,
    /// 所有帧里最大的一帧（字节，含首帧）。
    max_frame_bytes: usize,
    /// 最费码率的画面下，后续各帧的码率（bps）。
    bps: u64,
}

/// 某个 VBV 时长算不算过——三样都得成立。`default` 是同一台编码器按默认码控、同样的
/// 画面量出来的数，作对照：
///
/// - **首帧不缩**：首帧不小于默认码控下的七成。缓冲太小，编码器会把关键帧压扁
///   （NVIDIA H.264 在 200 ms 下首帧从 51.1 dB 掉到 42.7 dB）；静止画面没有后续帧，
///   这一糊就一直在；
/// - **单帧不超 Pacer**：最大一帧不超过 core Pacer 的字节上限（[`pacer_byte_cap`]）；
/// - **码率不变差**：最费码率的画面下不比默认码控高（留 5% 加 0.5 Mbps 的量测余量），
///   并且低于目标的 `2.0×`（Pacer 的排空倍率）。
///
/// 不直接卡 core 建议的 `1.5×`：缓冲大的方案开头可以把缓冲一次用掉，短窗口里量到的码率
/// 天然偏高（NVIDIA HEVC 在 2 s 下开头 16 帧是 21.1 Mbps，默认码控同样这 16 帧是
/// 24.1 Mbps）；画面压不动时编码器有下限（4K 噪声在 8 Mbps 的目标下实测最低也要
/// 53 Mbps）。拿目标码率去卡没有意义，只能和默认码控比。
fn burst_window_passes(sample: &BurstSample, default: &BurstSample, bitrate_bps: u32) -> bool {
    let idr_kept = wide(sample.idr_bytes) * 10 >= wide(default.idr_bytes) * 7;
    let frame_ok = sample.max_frame_bytes <= pacer_byte_cap(bitrate_bps);
    let rate_ok = sample.bps <= default.bps.saturating_mul(105) / 100 + 500_000
        && sample.bps < u64::from(bitrate_bps) * 2;
    idr_kept && frame_ok && rate_ok
}

/// 给一台硬件编码器做实测（能力探测时调，结果按目标适配器隔离记进 [`burst_plan`] /
/// [`gop_summary`] / [`measured_throughput`] 的表）。
///
/// 调用方必须已经持有 MFT 建立锁。返回这一次（或之前）量出来的突发上限方案。
pub(crate) fn probe_burst(shared: &Arc<SharedDevice>, codec: Codec, mft: &str) -> BurstPlan {
    let key = measured_key(Some(shared.adapter_info()), codec, mft);
    {
        let mut table = measured().lock().unwrap_or_else(|e| e.into_inner());
        // 测过就不重测；没测过先占个位（中途出错也留下「默认」，不让每次探测都重跑）
        if let Some(measured) = table.get(&key) {
            return measured.burst;
        }
        table.insert(
            key.clone(),
            Measured {
                burst: BurstPlan::Default,
                gop: None,
                throughput: None,
            },
        );
    }
    let Some(result) = measure_burst(shared, codec, mft) else {
        return BurstPlan::Default;
    };
    let throughput = result
        .throughput
        .map_or_else(|| "没量到".to_string(), |rate| format!("{rate} px/s"));
    let gop = result
        .gop
        .as_ref()
        .map_or_else(|| "没量到".to_string(), ToString::to_string);
    tracing::info!("[encoder] {mft}（{codec:?}）GOP 核对：{gop}；实测吞吐 {throughput}");
    let burst = result.burst;
    measured()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, result);
    burst
}

/// 一遍实测量到的数。
struct BurstRun {
    sample: BurstSample,
    /// VBV 缓冲编码器接不接受。
    vbv_accepted: bool,
    /// 这一遍码流的 GOP 构成。
    gop: GopSummary,
    /// 各帧的编码耗时（微秒，不含上传画面），量吞吐用。
    micros: Vec<u64>,
}

/// 突发上限、吞吐和 GOP 在哪个档上量：1080p / 14 Mbps / 60 fps（和定数值时做的实验同一个档）。
const BURST_PROBE_WIDTH: u32 = 1920;
const BURST_PROBE_HEIGHT: u32 = 1080;
const BURST_PROBE_BITRATE: u32 = 14_000_000;
const BURST_PROBE_FPS: u32 = 60;

impl BurstRun {
    /// 实测吞吐上限（px/s）：一帧的像素数除以中位耗时，留两成余量（[`measured_pixel_rate`]）。
    fn throughput(&self) -> Option<u64> {
        let mut sorted = self.micros.clone();
        sorted.sort_unstable();
        let median = *sorted.get(sorted.len() / 2)?;
        measured_pixel_rate(BURST_PROBE_WIDTH, BURST_PROBE_HEIGHT, median)
    }
}

/// [`probe_burst`] 的本体：真建编码器、真编几帧。建不起来或编不出码流返回 `None`。
///
/// 先按默认码控编一个桌面样画面的关键帧，它的大小是基准；再依次试 [`BURST_WINDOWS_MS`]
/// 里的时长：设类型之前写码控，编一个关键帧和一串最费码率的画面（整屏噪声），拿量到的数过
/// [`burst_window_passes`]。第一个过的留下，都不过记 [`BurstPlan::Default`]。
///
/// 默认码控那一遍顺带量出另外两样（码控不影响它们，一遍够了）：
///
/// - **GOP**：编出来的码流按码流核一遍（[`GopInspector`]）；
/// - **吞吐**：噪声帧是编码最慢的画面，拿中位耗时折算 px/s。一次只有一帧在编，和会话里
///   一样（这个编码器不支持流水线编码）。开发机实测这个数比按封顶能报的小得多：GTX 970
///   的 HEVC 封顶 750M px/s，量出来只有 272M——不量就会虚报近两倍。
fn measure_burst(shared: &Arc<SharedDevice>, codec: Codec, mft: &str) -> Option<Measured> {
    const WIDTH: u32 = BURST_PROBE_WIDTH;
    const HEIGHT: u32 = BURST_PROBE_HEIGHT;
    const BITRATE: u32 = BURST_PROBE_BITRATE;
    const FPS: u32 = BURST_PROBE_FPS;
    /// 每个方案编多少帧最费码率的画面。
    const HARD_FRAMES: usize = 16;
    /// 噪声画面备几张轮着用：生成一张 1080p 噪声在调试构建下要几百毫秒。
    const NOISE_FRAMES: u8 = 4;

    let source = shared.create_nv12_texture(WIDTH, HEIGHT).ok()?;
    let resource: ID3D11Resource = source.clone().cast().ok()?;
    let noise: Vec<Vec<u8>> = (0..NOISE_FRAMES)
        .map(|index| synthetic_nv12(WIDTH, HEIGHT, 200 + index))
        .collect();
    let cfg = EncoderConfig {
        codec,
        resolution: Resolution::new(WIDTH, HEIGHT),
        fps: FPS,
        bitrate_bps: BITRATE,
        ..EncoderConfig::default()
    };

    // 按方案建编码器，编一个关键帧加一串噪声帧
    let run = |plan: BurstPlan| -> Option<BurstRun> {
        upload_nv12(
            shared,
            &resource,
            WIDTH,
            HEIGHT,
            &desktop_nv12(WIDTH, HEIGHT),
        );
        let mut encoder = MfEncoder::with_selection_locked(
            cfg,
            Selection::Named(mft),
            Some(plan),
            Some(Arc::clone(shared)),
        )
        .ok()?;
        let mut frame = CapturedFrame {
            texture: rc_capture::FrameTexture::D3D11(Interface::as_raw(&source)),
            timestamp: Timestamp(1),
            dirty: None,
            seq: rc_types::CaptureSeq(1),
            is_repeat: false,
            resource_guard: None,
        };
        let deadline =
            |frame: &CapturedFrame| Timestamp(frame.timestamp.0.saturating_add(PROBE_BUDGET_US));
        let (first, detected) = encoder.encode_frame(&frame, true, deadline(&frame)).ok()?;
        if detected != Some(true) {
            return None;
        }
        let mut gop = GopInspector::new(codec);
        gop.feed(&first.data);
        let mut sample = BurstSample {
            idr_bytes: first.data.len(),
            max_frame_bytes: first.data.len(),
            bps: 0,
        };
        let vbv_accepted = encoder.info().vbv_accepted;
        let mut ts = SteppingTimestamp::new(FPS);
        let mut total = 0usize;
        let mut micros = Vec::with_capacity(HARD_FRAMES);
        for index in 0..HARD_FRAMES {
            frame.timestamp = Timestamp(ts.next());
            upload_nv12(
                shared,
                &resource,
                WIDTH,
                HEIGHT,
                &noise[index % noise.len()],
            );
            let started = Instant::now();
            let (encoded, _) = encoder.encode_frame(&frame, false, deadline(&frame)).ok()?;
            micros.push(u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX));
            gop.feed(&encoded.data);
            total += encoded.data.len();
            sample.max_frame_bytes = sample.max_frame_bytes.max(encoded.data.len());
        }
        sample.bps = total as u64 * 8 * u64::from(FPS) / HARD_FRAMES as u64;
        Some(BurstRun {
            sample,
            vbv_accepted,
            gop: gop.summary(),
            micros,
        })
    };

    let default = run(BurstPlan::Default)?;
    let gop = default.gop;
    let throughput = default.throughput();
    for window_ms in BURST_WINDOWS_MS {
        if let Some(run) = run(BurstPlan::Vbv(window_ms)).filter(|run| run.vbv_accepted) {
            let sample = &run.sample;
            if burst_window_passes(sample, &default.sample, BITRATE) {
                tracing::info!(
                    "[encoder] {mft}（{codec:?}）突发上限实测：VBV {window_ms} ms 可用（首帧 {} / 默认码控 {} 字节，最大帧 {} / {} 字节，噪声画面 {} / {} bps）",
                    sample.idr_bytes,
                    default.sample.idr_bytes,
                    sample.max_frame_bytes,
                    default.sample.max_frame_bytes,
                    sample.bps,
                    default.sample.bps
                );
                return Some(Measured {
                    burst: BurstPlan::Vbv(window_ms),
                    gop: Some(gop),
                    throughput,
                });
            }
            tracing::info!(
                "[encoder] {mft}（{codec:?}）突发上限实测：VBV {window_ms} ms 不行（首帧 {} / 默认码控 {} 字节，最大帧 {} / {} 字节，噪声画面 {} / {} bps）",
                sample.idr_bytes,
                default.sample.idr_bytes,
                sample.max_frame_bytes,
                default.sample.max_frame_bytes,
                sample.bps,
                default.sample.bps
            );
        }
    }
    tracing::info!("[encoder] {mft}（{codec:?}）突发上限实测：设 VBV 没好处，按默认码控");
    Some(Measured {
        burst: BurstPlan::Default,
        gop: Some(gop),
        throughput,
    })
}

/// 建编码器时在候选里挑哪一个。
#[derive(Debug, Clone, Copy)]
enum Selection<'a> {
    /// 按档位（硬件在前、软件兜底，或只要一档）。
    Tier(EncoderTier),
    /// 只要这个名字的 MFT（码控实测用：结论按 MFT 记，机器上同时有独显和核显时不能串）。
    Named(&'a str),
}

impl Selection<'_> {
    /// 这个候选要不要跳过。
    fn skips(self, info: &MftInfo) -> bool {
        match self {
            Self::Tier(tier) => tier.skips(info.hardware),
            Self::Named(wanted) => info.friendly_name != wanted,
        }
    }
}

/// 码控写进编码器后，哪些键被接受了。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RateControlApplied {
    /// VBV 缓冲（没要求设时恒为 `false`）。
    vbv: bool,
    /// 平均码率。
    mean_bitrate: bool,
}

/// 写码控：恒定码率、可选的 VBV 缓冲、平均码率。缓冲先于平均码率写（微软的软件编码器
/// 按「缓冲 + 平均」一起建码控，写晚了不认）。不认的键跳过，不让建立失败。
fn apply_cbr(codec: &ICodecAPI, vbv_bytes: Option<u32>, bitrate_bps: u32) -> RateControlApplied {
    #[cfg(test)]
    if let Some(permille) = LIGHT_LOAD_PEAK_VBR.with(std::cell::Cell::get) {
        return apply_peak_vbr_for_light_load(codec, vbv_bytes, bitrate_bps, permille);
    }
    let _ = set_u32(
        codec,
        &CODECAPI_AVEncCommonRateControlMode,
        eAVEncCommonRateControlMode_CBR.0 as u32,
    );
    // 写完读回来核对：有的编码器返回成功却没存下（NVIDIA 在类型设好之后就是这样）
    let vbv = vbv_bytes
        .is_some_and(|bytes| set_u32_checked(codec, &CODECAPI_AVEncCommonBufferSize, bytes));
    let mean_bitrate = set_u32(codec, &CODECAPI_AVEncCommonMeanBitRate, bitrate_bps).is_ok();
    RateControlApplied { vbv, mean_bitrate }
}

// 实机轻载实验（`hardware_light_load`）用：设了就把编码器按「峰值受限 VBR、峰值 = 目标 × 千分比」建。
#[cfg(test)]
thread_local! {
    static LIGHT_LOAD_PEAK_VBR: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn apply_peak_vbr_for_light_load(
    codec: &ICodecAPI,
    vbv_bytes: Option<u32>,
    bitrate_bps: u32,
    permille: u64,
) -> RateControlApplied {
    use windows::Win32::Media::MediaFoundation::{
        eAVEncCommonRateControlMode_PeakConstrainedVBR, CODECAPI_AVEncCommonMaxBitRate,
    };
    let _ = set_u32(
        codec,
        &CODECAPI_AVEncCommonRateControlMode,
        eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32,
    );
    let vbv = vbv_bytes
        .is_some_and(|bytes| set_u32_checked(codec, &CODECAPI_AVEncCommonBufferSize, bytes));
    let peak = u32::try_from((u64::from(bitrate_bps) * permille + 500) / 1_000).unwrap_or(u32::MAX);
    let _ = try_set_u32(codec, &CODECAPI_AVEncCommonMaxBitRate, peak);
    let mean_bitrate = set_u32(codec, &CODECAPI_AVEncCommonMeanBitRate, bitrate_bps).is_ok();
    RateControlApplied { vbv, mean_bitrate }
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
        Self::with_tier_on_device(cfg, tier, SharedDevice::for_encode().ok())
    }

    /// 在指定 `SharedDevice` 上构造指定档位的编码器（按目标 GPU LUID 过滤硬件 MFT，防双卡串台）。
    pub fn with_tier_on_device(
        cfg: EncoderConfig,
        tier: EncoderTier,
        shared: Option<Arc<SharedDevice>>,
    ) -> Result<Self> {
        let _setup = rc_win32core::mf::lock_transform_setup();
        Self::with_tier_locked(cfg, tier, shared)
    }

    /// [`MfEncoder::with_tier`] 的本体，调用方必须已经持有 MFT 建立锁（探测全程持锁时用）。
    pub(crate) fn with_tier_locked(
        cfg: EncoderConfig,
        tier: EncoderTier,
        shared: Option<Arc<SharedDevice>>,
    ) -> Result<Self> {
        Self::with_selection_locked(cfg, Selection::Tier(tier), None, shared)
    }

    /// 本体：候选里挑哪一个由 `selection` 定，码控方案由 `plan` 定。
    ///
    /// `plan` 为 `None` 时按探测的结论走（[`burst_plan`]）：软件档、还没测过的 MFT 按默认
    /// 码控。码控实测自己调它时把方案明说出来。
    fn with_selection_locked(
        cfg: EncoderConfig,
        selection: Selection<'_>,
        plan: Option<BurstPlan>,
        shared: Option<Arc<SharedDevice>>,
    ) -> Result<Self> {
        cfg.validate()?;
        ensure_com();
        let hw_shared = shared
            .as_ref()
            .filter(|d| d.kind() == rc_d3d11::DeviceKind::Hardware);
        let adapter_info = hw_shared.map(|d| d.adapter_info());
        let adapter_luid = adapter_info.map(|i| i.luid);

        let candidates = encoder_candidates_for_luid(cfg.codec, adapter_luid).map_err(|err| {
            Error::InvalidConfig(format!("{:?} 编码 MFT 枚举失败：{err}", cfg.codec))
        })?;
        tracing::debug!(
            "[encoder] {:?} 候选编码 MFT（LUID {:?}）：{}",
            cfg.codec,
            adapter_luid,
            candidates
                .iter()
                .map(|(info, _)| info.friendly_name.as_str())
                .collect::<Vec<_>>()
                .join(" / ")
        );
        let mut last_error = Error::InvalidConfig(format!("未找到 {:?} 编码 MFT", cfg.codec));
        for (info, activate) in candidates {
            if selection.skips(&info) {
                continue;
            }
            if info.hardware
                && is_hw_mft_rejected(
                    adapter_info,
                    selection,
                    cfg.codec,
                    &info.friendly_name,
                    cfg.resolution,
                )
            {
                tracing::info!(
                    "[encoder] 跳过自测未通过的硬件编码 MFT：{}（{:?} {}×{}）",
                    info.friendly_name,
                    cfg.codec,
                    cfg.resolution.width,
                    cfg.resolution.height
                );
                continue;
            }
            // 软件编码器只在 1080p 以内兜底：再大 CPU 扛不动，宁可在这里报错让上层降分辨率 /
            // 换 codec，也别硬撑着出幻灯片。明确只要软件档（探测、诊断）时不受这条限制。
            if matches!(selection, Selection::Tier(EncoderTier::Auto))
                && !info.hardware
                && !software_tier_accepts(cfg.resolution)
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
            let plan = plan.unwrap_or_else(|| {
                if info.hardware {
                    burst_plan_for_adapter(adapter_info, cfg.codec, &info.friendly_name)
                } else {
                    BurstPlan::Default
                }
            });
            match Self::build(mft, &cfg, shared.clone(), plan) {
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
        plan: BurstPlan,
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

            // 设类型之前就拿到 ICodecAPI：突发上限方案要求把码控写在设类型之前（见
            // [`BurstPlan`] 的规矩一）。默认码控的不在这里写，照旧写到类型之后。
            let codec: ICodecAPI = transform.cast().map_err(mf_err("获取 ICodecAPI 失败"))?;
            let vbv_bytes = plan.vbv_bytes(cfg.bitrate_bps);
            let early_rate_control = vbv_bytes.map(|bytes| {
                let applied = apply_cbr(&codec, Some(bytes), cfg.bitrate_bps);
                tracing::info!(
                    "[encoder] 码控（设类型之前）：CBR，平均 {} bps，VBV {bytes} 字节；写入结果 {:?}",
                    cfg.bitrate_bps,
                    applied
                );
                applied
            });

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

            // 编码参数：码控 + 低延迟 + 单参考帧 + 闭合 GOP（无 B 帧、不开开放 GOP）——不支持
            // 的键跳过（部分驱动 / 软件编码器只实现 ICodecAPI 的子集，拒绝属常态）。默认码控
            // 在这里写（类型之后）；设了 VBV 的已经在类型之前写完。
            // core 的管线按「一帧进一帧出、先编的先到」运转：B 帧要等后面的帧才能出，前导
            // 图像参照的是关键帧之前的画面，都是开放 GOP 的重排。参数听没听由能力探测按
            // 码流核对（`GopInspector`），不听的编码器不用。
            let applied = early_rate_control.unwrap_or_else(|| {
                let applied = apply_cbr(&codec, None, cfg.bitrate_bps);
                tracing::info!(
                    "[encoder] 码控：默认（CBR，编码器自己的缓冲），平均 {} bps；写入结果 {:?}",
                    cfg.bitrate_bps,
                    applied
                );
                applied
            });
            let _ = set_bool(&codec, &CODECAPI_AVEncCommonLowLatency);
            let _ = set_bool(&codec, &CODECAPI_AVLowLatencyMode);
            let _ = set_u32(&codec, &CODECAPI_AVEncVideoMaxNumRefFrame, 1);
            let _ = set_u32(&codec, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            // H.264 / HEVC 的开放 GOP 开关（MPEG-2 时代传下来的键，0 = 闭合）。开发机上四个
            // 编码器不设也只出闭合的 IDR，别的显卡不保证，认这个键的都关上
            let _ = set_u32(&codec, &CODECAPI_AVEncMPVGOPOpen, 0);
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
                    vbv_bytes,
                    vbv_accepted: applied.vbv,
                },
                event_gen,
                codec,
                queued_events: VecDeque::new(),
                late_output_pending: false,
                pending_non_vcl_prefix: Vec::new(),
                overload_warn_count: 0,
                output_sample_mode: OutputSample::MftAllocates,
                output_sample: None,
                mft,
                gpu_input,
                shared,
                readback: Nv12Readback::default(),
                _mf_guard: mf_guard,
                pts: MonotonicPts::new(cfg.fps),
                burst_plan: plan,
            })
        }
    }

    /// 实际选中的编码 MFT 与档位。
    pub fn info(&self) -> &EncoderInfo {
        &self.info
    }

    /// 提交一帧输入，对 `MF_E_UNSUPPORTED_D3D_TYPE`（0xC00D6D76）做一次有界重试。
    ///
    /// NVIDIA HEVC Encoder MFT 2（偶发 H.264 也有）会在内部 NVENC 会话尚未完全绑定
    /// D3D 设备时**提前**投递 `METransformNeedInput`，此时首个 `ProcessInput` 会被该
    /// 错误拒绝（实测约 1/4 概率，2026-12-08 开发机）。按微软异步 MFT 契约，客户端
    /// 应等下一次 `NeedInput` 再重投同一份样本：这里清掉陈旧事件、等一个新鲜的
    /// `NeedInput` 后重试一次；仍失败按原错误上抛（真不支持 D3D 纹理的机器不该被
    /// 无限重试掩盖）。
    fn process_input_retrying_transient(
        &mut self,
        sample: &IMFSample,
        deadline: Instant,
    ) -> Result<()> {
        let result = unsafe { self.mft.transform().ProcessInput(0, sample, 0) };
        let Err(err) = result else {
            return Ok(());
        };
        if err.code() != MF_E_UNSUPPORTED_D3D_TYPE {
            return Err(mf_err("ProcessInput 失败")(err));
        }
        tracing::warn!(
            "[encoder] {} ProcessInput 被暂时拒绝（{}），等待新的 NeedInput 后重试一次",
            self.info.mft,
            err
        );
        self.queued_events.clear();
        self.wait_event(METransformNeedInput, deadline)
            .map_err(|_| mf_err("ProcessInput 失败")(err))?;
        unsafe {
            self.mft
                .transform()
                .ProcessInput(0, sample, 0)
                .map_err(mf_err("ProcessInput 重试失败"))?;
        }
        Ok(())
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
                    tracing::warn!("[encoder] {} ProcessOutput 失败：{err}", self.info.mft);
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
            // MF 的时间单位是 100 ns
            let (pts_us, step_us) = self.pts.advance(frame.timestamp.0);
            sample
                .SetSampleTime(pts_us.saturating_mul(10))
                .map_err(mf_err("设置样本时间失败"))?;
            sample
                .SetSampleDuration(i64::from(step_us) * 10)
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

/// 连续合并非图像样本的上限，防止异常驱动只吐参数集造成死循环。
const MAX_CONSECUTIVE_NON_VCL: usize = 8;

/// 非图像前缀的缓存上限（字节），超出时清空以免内存持续增长。
const MAX_NON_VCL_PREFIX_BYTES: usize = 256 * 1024;

/// 若先前的输出仅包含非图像前导数据，则将其拼接到新样本之前。
fn merge_non_vcl_prefix(prefix: &mut Vec<u8>, data: Vec<u8>) -> Vec<u8> {
    if prefix.is_empty() {
        return data;
    }
    let mut merged = std::mem::take(prefix);
    merged.extend_from_slice(&data);
    merged
}

impl MfEncoder {
    /// 限频记录编码过载或丢帧告警，防止逐帧刷屏的同时保留定位线索。
    fn warn_overload(&mut self, detail: &str) {
        let count = self.overload_warn_count;
        self.overload_warn_count = count.saturating_add(1);
        if count < 3 || count.is_multiple_of(60) {
            tracing::warn!(
                "[encoder] {} {detail}（{}x{}，第 {} 次）",
                self.info.mft,
                self.cfg.resolution.width,
                self.cfg.resolution.height,
                count + 1
            );
        }
    }

    /// 获取包含实际编码数据的输出样本；若驱动拆分输出非图像前缀则自动合并到后续切片。
    fn take_output_with_prefix(
        &mut self,
        started: Instant,
        deadline: Instant,
    ) -> Result<TakenOutput> {
        if self.wait_event(METransformHaveOutput, deadline).is_err() {
            self.pending_non_vcl_prefix.clear();
            self.late_output_pending = true;
            self.idr_pending = true;
            return Err(Error::Timeout(started.elapsed()));
        }
        let Some(first) = self.take_output()? else {
            self.pending_non_vcl_prefix.clear();
            self.late_output_pending = true;
            self.idr_pending = true;
            return Err(Error::Timeout(started.elapsed()));
        };

        if !is_annex_b_codec(self.cfg.codec) {
            return Ok(first);
        }

        let is_hevc = self.cfg.codec == Codec::Hevc;
        let mut current = first;
        for _ in 0..MAX_CONSECUTIVE_NON_VCL {
            let merged = merge_non_vcl_prefix(&mut self.pending_non_vcl_prefix, current.data);
            if detect_annex_b_idr(&merged, is_hevc).is_some() {
                current.data = merged;
                return Ok(current);
            }
            // 累计数据仍无任何图像切片：不能丢——里面是参数集，丢了发出去的就是解码端解不开的
            // 码流。超限按「这一帧没取全」处理，下一帧重新要关键帧。
            if merged.len() > MAX_NON_VCL_PREFIX_BYTES {
                self.pending_non_vcl_prefix.clear();
                self.late_output_pending = true;
                self.idr_pending = true;
                self.warn_overload("累计非图像参数集超过上限，丢弃本帧并请求关键帧");
                return Err(encoder_overload_drop(
                    "编码器累计的非图像前缀超过上限，丢弃这一帧并请求关键帧",
                ));
            }
            self.pending_non_vcl_prefix = merged;

            // 多输入槽位的异步 MFT 可能提前投递 NeedInput，此处必须在帧预算内继续等待后续切片。
            match self.wait_event(METransformHaveOutput, deadline) {
                Ok(()) => match self.take_output() {
                    Ok(Some(next)) => current = next,
                    // 输出没取全：输入已进编码器、参考链已断，下一帧重新要关键帧
                    Ok(None) => {
                        self.late_output_pending = true;
                        self.idr_pending = true;
                        self.warn_overload("仅输出非图像参数集，等待图像切片时无输出");
                        return Err(encoder_overload_drop(
                            "编码器仅输出非图像参数集，等待下一帧图像切片",
                        ));
                    }
                    Err(err) => {
                        self.pending_non_vcl_prefix.clear();
                        self.late_output_pending = true;
                        self.idr_pending = true;
                        return Err(err);
                    }
                },
                Err(Error::Timeout(_)) => {
                    self.pending_non_vcl_prefix.clear();
                    self.late_output_pending = true;
                    self.idr_pending = true;
                    return Err(Error::Timeout(started.elapsed()));
                }
                Err(err) => {
                    // 输入已被吃掉、参考链已断：请求关键帧重建
                    self.pending_non_vcl_prefix.clear();
                    self.idr_pending = true;
                    return Err(err);
                }
            }
        }

        // 循环跑满：最后一包已经从编码器取走却用不上，按「输出迟到」处理
        self.pending_non_vcl_prefix.clear();
        self.late_output_pending = true;
        self.idr_pending = true;
        self.warn_overload("连续输出过多非图像样本，丢弃本帧并请求关键帧");
        Err(encoder_overload_drop(
            "编码器连续输出过多非图像样本，等待下一帧图像切片",
        ))
    }

    /// 编一帧。第二个返回值是按码流 / 样本判定出来的「是不是关键帧」：`None` 表示判不了、
    /// 按请求算的（自测据此拒绝认不出关键帧的编码器）。
    fn encode_frame(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
        deadline_ts: Timestamp,
    ) -> Result<(EncodedFrame, Option<bool>)> {
        // E5：预算 = deadline_ts - 帧时间戳（同一注入时间域，按模 2^32 回绕安全计算），从进入本函数起算
        let budget_us = frame.timestamp.wrapping_budget_us(deadline_ts);
        if budget_us == 0 {
            return Err(encoder_overload_drop(
                "MF 编码入口实时预算耗尽，丢弃未提交帧",
            ));
        }
        ensure_com();
        let force_idr = force_idr || std::mem::take(&mut self.idr_pending);
        let effective_budget_us = effective_encode_budget_us(budget_us, force_idr);
        let started = Instant::now();
        let deadline = started + Duration::from_micros(u64::from(effective_budget_us));

        // 上一次迟到的输出先取走丢弃：不取走，MFT 不会再要输入
        if std::mem::take(&mut self.late_output_pending) {
            self.pending_non_vcl_prefix.clear();
            if let Err(err) =
                self.wait_event(METransformHaveOutput, Instant::now() + LATE_OUTPUT_WAIT)
            {
                self.warn_overload(&format!("等待迟到输出失败：{err}"));
                return Err(err);
            }
            if let Err(err) = self.take_output() {
                self.warn_overload(&format!("读取迟到输出失败：{err}"));
                return Err(err);
            }
        }

        // NeedInput → ProcessInput。等不到输入机会说明 MFT 还没消化完：本帧从未进入编码器参考链，
        // 返回非致命过载丢帧以触发上层 Compute-BWE 自适应调整，而不破坏参考链或污染硬错误熔断计数。
        if self.wait_event(METransformNeedInput, deadline).is_err() {
            self.warn_overload("输入队列繁忙，丢弃未提交帧");
            return Err(encoder_overload_drop("MF 编码器输入队列繁忙，丢弃未提交帧"));
        }

        let sample = self.make_input_sample(frame)?;
        if force_idr {
            // 紧贴 ProcessInput 之前设，类型必须是 VT_UI4 的 1（照 Chromium）。实测 VT_BOOL
            // 在 NVIDIA 和微软的 H.264 / HEVC 编码器上全都不生效——表面设成功，出来的还是
            // P 帧。驱动不支持也不要紧：关键帧按码流判定，真的不理的话下面会记下来、改走固定 GOP
            let _ = set_u32(&self.codec, &CODECAPI_AVEncVideoForceKeyFrame, 1);
        }
        self.process_input_retrying_transient(&sample, deadline)?;

        let output = match self.take_output_with_prefix(started, deadline) {
            Ok(output) => output,
            Err(Error::Timeout(elapsed)) => {
                tracing::warn!(
                    "[encoder] {} 编码输出超时（{}x{}，关键帧={}，耗时 {}ms / 预算 {}ms）",
                    self.info.mft,
                    self.cfg.resolution.width,
                    self.cfg.resolution.height,
                    force_idr,
                    elapsed.as_millis(),
                    effective_budget_us / 1000
                );
                return Err(Error::Timeout(elapsed));
            }
            Err(err) => return Err(err),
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
        let is_keyframe = if is_annex_b_codec(self.cfg.codec) {
            detected == Some(true)
        } else {
            detected.unwrap_or(force_idr)
        };
        Ok((
            EncodedFrame {
                data: output.data,
                kind: if is_keyframe {
                    FrameKind::Idr
                } else {
                    FrameKind::P
                },
                is_keyframe,
                // 完成时刻按注入时间域估算（契约允许的模型，见 rc-encode 文档，按模 2^32 回绕）
                encode_done_ts: Timestamp(frame.timestamp.0.wrapping_add(elapsed_us)),
            },
            detected,
        ))
    }
}

/// 计算编码输出等待预算（微秒），对普通帧与关键帧分别兜底最小等待时间。
fn effective_encode_budget_us(budget_us: u32, force_idr: bool) -> u32 {
    let floor = if force_idr {
        MIN_IDR_OUTPUT_BUDGET_US
    } else {
        MIN_FRAME_OUTPUT_BUDGET_US
    };
    budget_us.max(floor)
}

/// 构造非致命的编码入口过载丢帧错误（未进入参考链，供上层 Compute-BWE 识别）。
fn encoder_overload_drop(reason: &str) -> Error {
    Error::EncoderDroppedFrame {
        msg: reason.to_string(),
    }
}

/// 新码率相对建编码器时的码率是不是翻了一倍以上（升或降）。
fn bitrate_outgrown(new_bps: u32, built_bps: u32) -> bool {
    u64::from(new_bps) >= u64::from(built_bps) * 2 || u64::from(built_bps) >= u64::from(new_bps) * 2
}

impl MfEncoder {
    /// 按新码率重建编码器（[`MfEncoder::set_bitrate`] 用）：同一个 MFT、同一个突发上限方案，
    /// 缓冲按新码率重新算。旧编码器随赋值释放，显卡上的编码会话收回；新编码器的第一帧
    /// 是关键帧，解码端据此刻意重新对齐。
    fn rebuild_for_bitrate(&mut self, bps: u32) -> Result<()> {
        let mut cfg = self.cfg;
        cfg.bitrate_bps = bps;
        let mft = self.info.mft.clone();
        let plan = self.burst_plan;
        let _setup = rc_win32core::mf::lock_transform_setup();
        let fresh = MfEncoder::with_selection_locked(
            cfg,
            Selection::Named(&mft),
            Some(plan),
            self.shared.clone(),
        )?;
        let old_bps = self.cfg.bitrate_bps;
        *self = fresh;
        self.idr_pending = true;
        tracing::info!("[encoder] 码率 {old_bps} → {bps} bps 超过两倍，按新码率重建了编码器");
        Ok(())
    }

    /// 实机实验用：直接改写编码器的平均码率（不经过上限、不触发重建），给
    /// `hardware_light_load` 里的内容自适应码率对照用。
    #[cfg(test)]
    fn set_mean_bitrate_for_test(&mut self, bitrate_bps: u32) -> bool {
        set_u32(&self.codec, &CODECAPI_AVEncCommonMeanBitRate, bitrate_bps).is_ok()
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
            // trait 边界统一错误形态：MFT 的失败以 `Error::Encoder` 上抛，core v0.2.71 的
            // `classify_host_pipeline_init_error` 据此精确归因为 `codec.encoder_init_failed`
            //（`InvalidConfig` 只能靠文案含「编码」的启发式识别，MF 的错误文案认不上）。
            // 过载丢帧与超时保持原样：管线对这两者有各自的恢复路径，不能改判。
            .map_err(|err| match err {
                Error::Encoder(_) | Error::EncoderDroppedFrame { .. } | Error::Timeout(_) => err,
                Error::InvalidConfig(msg) => Error::Encoder(msg),
                other => Error::Encoder(other.to_string()),
            })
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

    /// 调码率。自适应码率的微调和画质菜单的手动切档（`set_bitrate_manual`，core v0.2.16）
    /// 都走这里：MF 的硬件编码器实测不认 QP 键（`IsSupported` 说认、写了不变，见
    /// `qp_keys_are_supported_or_not`），macOS 那套「按档位设 QP 下限」在这里没有对应物；
    /// 轻载衰减也没采纳。所以手动切档唯一要保证的是切得干净——翻倍以上按新码率重建编码器，
    /// 重建后的第一帧是关键帧、缓冲按新码率算（`low_bitrate_switch_converges`）。
    fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        if bps == 0 {
            return Err(Error::InvalidConfig("bitrate must be > 0".into()));
        }
        // 设了 VBV 的编码器运行中改不了缓冲（NVIDIA 实测：怎么写都是「收下不办」）。码率翻
        // 了一倍以上，缓冲相对新码率就明显偏紧或偏松：偏紧压关键帧、达不到目标（4K60 从
        // 14 Mbps 升到 80 Mbps 实测只有 58 Mbps），偏松兜不住突发。这时按新码率重建编码器；
        // 重建不了就留着旧编码器，至少把平均码率改过去。
        if self.info.vbv_bytes.is_some()
            && bitrate_outgrown(bps, self.cfg.bitrate_bps)
            && self.rebuild_for_bitrate(bps).is_ok()
        {
            return Ok(());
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
        self.pending_non_vcl_prefix.clear();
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

/// 尽力设一个 U32 键：编码器自己声明不支持就不设、也不告警（`false`）；声明支持才写，
/// 写失败了照 [`set_u32`] 的规矩告警。用来探「这台编码器认不认 VBV 缓冲」。
fn try_set_u32(codec: &ICodecAPI, key: &GUID, value: u32) -> bool {
    if unsafe { codec.IsSupported(key) }.is_err() {
        return false;
    }
    set_u32(codec, key, value).is_ok()
}

/// 设一个 U32 键并读回来核对：编码器「收下不办」（返回成功却没存下）时返回 `false`。
fn set_u32_checked(codec: &ICodecAPI, key: &GUID, value: u32) -> bool {
    if !try_set_u32(codec, key, value) {
        return false;
    }
    let stored = unsafe { codec.GetValue(key) }
        .ok()
        .and_then(|variant| u32::try_from(&variant).ok());
    stored == Some(value)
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
fn is_annex_b_codec(codec: Codec) -> bool {
    matches!(codec, Codec::H264 | Codec::Hevc)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AnnexBNalClass {
    IdrSlice,
    NonIdrSlice,
    NonVcl,
}

fn classify_annex_b_nal(nal: &[u8], is_hevc: bool) -> Option<AnnexBNalClass> {
    if is_hevc {
        if nal.len() < 2 || (nal[0] & 0x80) != 0 {
            return None;
        }
        match (nal[0] >> 1) & 0x3F {
            16..=21 => Some(AnnexBNalClass::IdrSlice),
            0..=15 | 22..=31 => Some(AnnexBNalClass::NonIdrSlice),
            _ => Some(AnnexBNalClass::NonVcl),
        }
    } else {
        if nal.is_empty() || (nal[0] & 0x80) != 0 {
            return None;
        }
        match nal[0] & 0x1F {
            5 => Some(AnnexBNalClass::IdrSlice),
            1..=4 => Some(AnnexBNalClass::NonIdrSlice),
            _ => Some(AnnexBNalClass::NonVcl),
        }
    }
}

/// 扫描 Annex-B 码流中的所有完整 NAL 单元，存在图像切片时返回是否为 IDR。
fn detect_annex_b_idr(data: &[u8], is_hevc: bool) -> Option<bool> {
    let mut saw_vcl = false;
    let mut pos = 0usize;
    while pos + 3 < data.len() {
        if data[pos] != 0 || data[pos + 1] != 0 || data[pos + 2] != 1 {
            pos += 1;
            continue;
        }
        let nal_start = pos + 3;
        let mut nal_end = nal_start;
        while nal_end + 2 < data.len() {
            if data[nal_end] == 0 && data[nal_end + 1] == 0 && data[nal_end + 2] == 1 {
                break;
            }
            nal_end += 1;
        }
        if nal_end + 2 >= data.len() {
            nal_end = data.len();
        }
        if let Some(class) = classify_annex_b_nal(&data[nal_start..nal_end], is_hevc) {
            match class {
                AnnexBNalClass::IdrSlice => return Some(true),
                AnnexBNalClass::NonIdrSlice => saw_vcl = true,
                AnnexBNalClass::NonVcl => {}
            }
        }
        pos = nal_end;
    }
    saw_vcl.then_some(false)
}

/// 从输出码流判定是否关键帧；码流判不了时回退样本上的图片类型。
fn detect_keyframe(codec: Codec, data: &[u8], picture_type: Option<u32>) -> Option<bool> {
    let from_bitstream = match codec {
        Codec::H264 => h264_first_slice_is_idr(data),
        Codec::Hevc => hevc_first_slice_is_idr(data),
        Codec::Av1 => av1_first_frame_is_key(data),
    };
    from_bitstream.or_else(|| {
        // H.264 / HEVC 找到了起始码但只有参数集：那是纯前导数据，判 `None`，不回退。
        // 连起始码都没有（长度前缀 AVCC 之类的封装）才信样本标记。
        let annex_b_without_start_code =
            is_annex_b_codec(codec) && !data.is_empty() && !contains_start_code(data);
        if annex_b_without_start_code || !is_annex_b_codec(codec) {
            return sample_picture_type_is_idr(picture_type);
        }
        None
    })
}

/// 样本上的图片类型（`eAVEncH264PictureType`：IDR = 0、P = 1、B = 2，别的值不认）。
fn sample_picture_type_is_idr(picture_type: Option<u32>) -> Option<bool> {
    picture_type
        .filter(|kind| *kind <= 2)
        .map(|kind| kind == eAVEncH264PictureType_IDR.0 as u32)
}

/// 码流里有没有 Annex-B 起始码。
fn contains_start_code(data: &[u8]) -> bool {
    data.windows(3).any(|window| window == [0, 0, 1])
}

/// 判断 Annex-B H.264 码流是否包含 IDR 图像切片，仅含参数集或非图像单元时返回 `None`。
fn h264_first_slice_is_idr(data: &[u8]) -> Option<bool> {
    detect_annex_b_idr(data, false)
}

/// 判断 Annex-B HEVC 码流是否包含 IRAP/IDR 图像切片，仅含非图像单元时返回 `None`。
fn hevc_first_slice_is_idr(data: &[u8]) -> Option<bool> {
    detect_annex_b_idr(data, true)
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

/// AV1 的 `leb128()` 在 [`crate::bitstream`] 里（码流核对也用它）。
use crate::bitstream::read_leb128;

/// 编码档自测的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderProbe {
    /// 上报的吞吐上限（px/s）。硬件档：codec 保守封顶、驱动自报、实测三者取小；软件档：
    /// 按实测中位耗时折算，再压到保守上限以内。
    pub pixel_rate: u64,
    /// 实测出来的吞吐上限（px/s，留过余量、没压封顶），诊断打印用；没量到是 `None`。
    pub measured_pixel_rate: Option<u64>,
    /// 实际选中的编码 MFT。
    pub info: EncoderInfo,
    /// 这台编码器实测出来的突发上限方案（软件档不测，恒为默认）。
    pub burst: BurstPlan,
    /// 探测时编的那几帧按码流核出来的 GOP 构成（[`GopSummary::is_closed`] 的才放行）；
    /// 硬件档没量成时为 `None`（没有证据，也没拦）。
    pub gop: Option<GopSummary>,
}

/// 软件档量吞吐时编的帧数（首帧之后）。
const MEASURE_FRAMES: u8 = 12;
/// 探测时一帧的编码预算（微秒）：比会话宽得多，探测问的是「行不行」不是「快不快」。
const PROBE_BUDGET_US: u32 = 2_000_000;

/// 这台编码器的码流不是闭合 GOP、或者带重排（B 片 / 前导图像 / 隐藏关键帧）：不能用。
///
/// core 的管线按「一帧进一帧出、先编的先到」运转（E3 / E4），带重排的编码器会等后面的帧，
/// 表现为每帧超时、不停地请求关键帧。参数写在建编码器时（关 B 帧、关开放 GOP），这里按
/// 码流核对它听没听——这台机器上见过「返回成功却没存下」的编码器。
fn require_closed_gop(info: &EncoderInfo, gop: &GopSummary) -> Result<()> {
    if gop.is_closed() {
        return Ok(());
    }
    tracing::warn!(
        "[encoder] {} 吐出的码流不是闭合 GOP 或带重排（{gop}），这一档不用",
        info.mft
    );
    Err(Error::InvalidConfig(format!(
        "{} 吐出的码流不是闭合 GOP 或带重排（{gop}）",
        info.mft
    )))
}

/// 零帧轻量硬件编码能力查询：仅枚举并验证目标硬件 MFT 能按指定分辨率完成配置，
/// 绝不分配测试纹理、不提交编码帧、不运行 16 帧 VBV/吞吐测速。
pub fn probe_hardware_encoder_lightweight(cfg: EncoderConfig) -> Result<EncoderInfo> {
    let shared = SharedDevice::for_encode().map_err(Error::InvalidConfig)?;
    probe_hardware_encoder_lightweight_on_device(cfg, shared)
}

/// 在指定 `SharedDevice` 上执行零帧轻量硬件编码能力查询（毫秒级，供运行时能力探测使用）。
pub fn probe_hardware_encoder_lightweight_on_device(
    cfg: EncoderConfig,
    shared: Arc<SharedDevice>,
) -> Result<EncoderInfo> {
    if shared.kind() != rc_d3d11::DeviceKind::Hardware {
        return Err(Error::InvalidConfig(
            "无硬件 D3D11 设备，无法启用硬件编码 MFT".into(),
        ));
    }
    let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
        .map_err(Error::InvalidConfig)?;
    let _setup = rc_win32core::mf::lock_transform_setup();
    let encoder = MfEncoder::with_tier_locked(cfg, EncoderTier::Hardware, Some(shared))?;
    let info = encoder.info().clone();
    drop(encoder);
    if !info.hardware {
        return Err(Error::InvalidConfig(format!(
            "{} 非硬件编码 MFT，不满足硬件编码探测要求",
            info.mft
        )));
    }
    Ok(info)
}

/// 真建一个编码器、真编几帧，确认这一档在本机真能用。
///
/// 四件事都成立才算过：建得起来、吐得出码流、吐出来的关键帧认得出来（认不出关键帧的
/// 编码器不能用——解码端会一直等关键帧）、码流是闭合 GOP 没有重排（[`require_closed_gop`]）。
/// 软件档再编十几帧量一下中位耗时，用来定它的吞吐上限。硬件档过完自测，顺便把它的突发
/// 上限量出来（[`probe_burst`]，每台只量一次），GOP 也是在那十几帧上核的。
/// 探测用合成纹理，不经过采集，锁屏 / 熄屏时也能跑。
pub fn probe_encoder(cfg: EncoderConfig, tier: EncoderTier) -> Result<EncoderProbe> {
    let shared = SharedDevice::for_encode().map_err(Error::InvalidConfig)?;
    probe_encoder_on_device(cfg, tier, shared)
}

/// 在指定 `SharedDevice` 上真建编码器并真编自测（供分卡能力探测显式绑卡使用）。
pub fn probe_encoder_on_device(
    cfg: EncoderConfig,
    tier: EncoderTier,
    shared: Arc<SharedDevice>,
) -> Result<EncoderProbe> {
    let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
        .map_err(Error::InvalidConfig)?;
    // 整个探测期间持有 MFT 建立锁（建 → 自测 → 量 → 销毁）：探测在建 / 在销毁的编码器
    // 和会话自己的编码器撞上会坏。守卫声明在最前面，最后才释放。
    let _setup = rc_win32core::mf::lock_transform_setup();
    let adapter_info =
        (shared.kind() == rc_d3d11::DeviceKind::Hardware).then(|| shared.adapter_info().clone());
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

    let mut encoder = MfEncoder::with_tier_locked(cfg, tier, Some(Arc::clone(&shared)))?;
    let mut frame = CapturedFrame {
        texture: rc_capture::FrameTexture::D3D11(Interface::as_raw(&source)),
        timestamp: Timestamp(1),
        dirty: None,
        seq: rc_types::CaptureSeq(1),
        is_repeat: false,
        resource_guard: None,
    };
    // 帧时间戳按帧率等间隔推进：码控按帧间隔分预算，每帧都得按正常帧率的预算编
    let mut frame_ts_us = SteppingTimestamp::new(cfg.fps);
    let mft_name = encoder.info().mft.clone();
    let is_hw = encoder.info().hardware;
    let deadline = Timestamp(1 + PROBE_BUDGET_US);
    let (first, detected) = match encoder.encode_frame(&frame, true, deadline) {
        Ok(res) => res,
        Err(err) => {
            if is_hw {
                record_hw_mft_fail_kind(
                    adapter_info.as_ref(),
                    cfg.codec,
                    &mft_name,
                    cfg.resolution,
                    crate::reject_policy::MftRejectKind::TransientOrPerf,
                );
            }
            return Err(err);
        }
    };
    if first.data.is_empty() {
        if is_hw {
            record_hw_mft_fail_kind(
                adapter_info.as_ref(),
                cfg.codec,
                &mft_name,
                cfg.resolution,
                crate::reject_policy::MftRejectKind::Correctness,
            );
        }
        return Err(Error::InvalidConfig(format!(
            "{} 建起来了但没吐出码流",
            mft_name
        )));
    }
    if detected != Some(true) {
        if is_hw {
            record_hw_mft_fail_kind(
                adapter_info.as_ref(),
                cfg.codec,
                &mft_name,
                cfg.resolution,
                crate::reject_policy::MftRejectKind::Correctness,
            );
        }
        return Err(Error::InvalidConfig(format!(
            "{} 吐出的首帧认不出关键帧（解码端会一直等）",
            mft_name
        )));
    }
    let info = encoder.info().clone();
    if info.hardware {
        // 自测过了：把会话让出来，再量这台编码器的突发上限、吞吐和 GOP（要再建几个编码器）
        drop(encoder);
        let burst = probe_burst(&shared, cfg.codec, &info.mft);
        let gop = gop_summary_for_adapter(adapter_info.as_ref(), cfg.codec, &info.mft);
        if let Some(gop) = &gop {
            if let Err(err) = require_closed_gop(&info, gop) {
                record_hw_mft_fail_kind(
                    adapter_info.as_ref(),
                    cfg.codec,
                    &info.mft,
                    cfg.resolution,
                    crate::reject_policy::MftRejectKind::Correctness,
                );
                return Err(err);
            }
        }
        record_hw_mft_pass(adapter_info.as_ref(), cfg.codec, &info.mft, cfg.resolution);
        let measured_pixel_rate =
            measured_throughput_for_adapter(adapter_info.as_ref(), cfg.codec, &info.mft);
        return Ok(EncoderProbe {
            pixel_rate: hardware_pixel_rate(&info, measured_pixel_rate),
            measured_pixel_rate,
            burst,
            info,
            gop,
        });
    }

    // 软件档：换着画面再编若干帧（画面不变的话 P 帧全是跳过，量不出真实开销），
    // 取中位耗时。读回 + 编码都算在里面。GOP 也在这些帧上核。
    let mut micros = Vec::with_capacity(usize::from(MEASURE_FRAMES));
    let mut gop = GopInspector::new(cfg.codec);
    gop.feed(&first.data);
    for index in 1..=MEASURE_FRAMES {
        upload_nv12(
            &shared,
            &resource,
            width,
            height,
            &synthetic_nv12(width, height, index),
        );
        let deadline = Timestamp(frame_ts_us.next().saturating_add(PROBE_BUDGET_US));
        frame.timestamp = Timestamp(frame_ts_us.current());
        let started = Instant::now();
        let (encoded, _) = encoder.encode_frame(&frame, false, deadline)?;
        micros.push(started.elapsed().as_micros());
        if encoded.data.is_empty() {
            return Err(Error::InvalidConfig(format!(
                "{} 第 {index} 帧没吐出码流",
                info.mft
            )));
        }
        gop.feed(&encoded.data);
    }
    micros.sort_unstable();
    let median = micros[micros.len() / 2];
    let gop = gop.summary();
    require_closed_gop(&info, &gop)?;
    let median = u64::try_from(median).unwrap_or(u64::MAX);
    let measured_pixel_rate = measured_pixel_rate(width, height, median);
    Ok(EncoderProbe {
        pixel_rate: software_pixel_rate(width, height, median),
        measured_pixel_rate,
        burst: BurstPlan::Default,
        info,
        gop: Some(gop),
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
    let shared = SharedDevice::for_encode().map_err(Error::InvalidConfig)?;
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
        Some(Arc::clone(&shared)),
    )?;
    let mut frame = CapturedFrame {
        texture: rc_capture::FrameTexture::D3D11(Interface::as_raw(&source)),
        timestamp: Timestamp(1),
        dirty: None,
        seq: rc_types::CaptureSeq(1),
        is_repeat: false,
        resource_guard: None,
    };
    // 帧时间戳按帧率等间隔推进：码控按帧间隔分预算，测试码流得是正常帧率下编出来的
    let mut frame_ts_us = SteppingTimestamp::new(30);
    let mut stream = Vec::with_capacity(usize::from(frames));
    for index in 0..frames {
        if index > 0 {
            frame.timestamp = Timestamp(frame_ts_us.next());
            upload_nv12(
                &shared,
                &resource,
                width,
                height,
                &synthetic_nv12(width, height, index),
            );
        }
        let deadline = Timestamp(frame.timestamp.0.saturating_add(PROBE_BUDGET_US));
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
    if stream.first().is_none_or(|(_, keyframe)| !keyframe) {
        return Err(Error::InvalidConfig(format!(
            "{} 吐出的首帧不是关键帧",
            encoder.info().mft
        )));
    }
    Ok(stream)
}

/// 软件编码档的吞吐上限（px/s）：按实测中位耗时折算，留两成余量，再压到保守上限以内。
/// 按实测的单帧中位耗时折算吞吐（px/s），留两成余量：`像素数 ÷ 耗时 × 0.8`。
/// 没量到（耗时为 0）返回 `None`。
fn measured_pixel_rate(width: u32, height: u32, median_encode_us: u64) -> Option<u64> {
    (median_encode_us > 0)
        .then(|| u64::from(width) * u64::from(height) * 1_000_000 * 4 / (median_encode_us * 5))
}

/// 软件编码档的吞吐上限（px/s）：按实测中位耗时折算（[`measured_pixel_rate`]），再压到
/// 保守上限 [`SW_PIXEL_RATE`] 以内；没量到按上限。
fn software_pixel_rate(width: u32, height: u32, median_encode_us: u64) -> u64 {
    measured_pixel_rate(width, height, median_encode_us)
        .unwrap_or(SW_PIXEL_RATE)
        .min(SW_PIXEL_RATE)
}

/// 硬件编码档上报的吞吐上限（px/s）：codec 的保守封顶、驱动自报（[`EncoderInfo::pixel_rate`]
/// 两者取小）和实测吞吐三者里最小的。没量到（[`None`]）就只剩前两个。
///
/// 实测是必须的：保守封顶只是「这台编码器大概能到哪」的猜测。开发机的 GTX 970 上，HEVC
/// 按封顶是 600M px/s，量出来只有 272M——core 拿这个数判定「120 fps 时这个 codec 顶不顶得住」，
/// 虚报了就会给它选一个编不过来的档。
fn hardware_pixel_rate(info: &EncoderInfo, measured: Option<u64>) -> u64 {
    measured.map_or_else(
        || info.pixel_rate(),
        |measured| info.pixel_rate().min(measured),
    )
}

/// 合成帧的时间戳：从 1 µs 起、按帧率的帧间隔逐帧推进（真采集的帧间隔由采集端给）。
///
/// 编码器的样本时间取自帧时间戳的差值（见 [`MonotonicPts`]），合成帧不能全都给同一个
/// 时间戳——那样码控以为帧与帧只隔 1 ms，每帧只分到正常预算的几十分之一。
struct SteppingTimestamp {
    interval_us: u32,
    current_us: u32,
}

impl SteppingTimestamp {
    fn new(fps: u32) -> Self {
        Self {
            interval_us: (1_000_000 / fps.max(1)).max(1),
            current_us: 1,
        }
    }

    /// 当前帧的时间戳（微秒）。
    fn current(&self) -> u32 {
        self.current_us
    }

    /// 推进到下一帧，返回它的时间戳（微秒）。
    fn next(&mut self) -> u32 {
        self.current_us = self.current_us.saturating_add(self.interval_us);
        self.current_us
    }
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

/// 像桌面的合成画面（NV12，只写亮度平面）：灰底、一个白底文档窗口、一个深色代码窗口、
/// 一条任务栏。大片平色加细小的「文字」，是远程桌面最常见的画面——码控实测拿它编关键帧。
fn desktop_nv12(width: u32, height: u32) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let mut pixels = vec![0xC8u8; w * h * 3 / 2];
    pixels[w * h..].fill(0x80);
    let y_plane = &mut pixels[..w * h];
    let fill = |y_plane: &mut [u8], x0: usize, y0: usize, x1: usize, y1: usize, value: u8| {
        for row in y0..y1.min(h) {
            y_plane[row * w + x0..row * w + x1.min(w)].fill(value);
        }
    };
    // 文档窗口 + 标题栏
    fill(y_plane, 120, 80, 1100, 860, 0xF6);
    fill(y_plane, 120, 80, 1100, 124, 0x2E);
    // 代码窗口（深色）
    fill(y_plane, 1160, 200, 1800, 1000, 0x1E);
    // 任务栏
    fill(y_plane, 0, h - 48, w, h, 0xE6);
    // 「文字」：6×14 的小方块，按散列决定留空与颜色
    let mut glyph = |x0: usize, y0: usize, seed: u32, tones: [u8; 3], blank_rate: u32| {
        let bits = mix32(seed);
        if bits % 100 < blank_rate {
            return;
        }
        let tone = tones[(bits >> 8) as usize % tones.len()];
        fill(y_plane, x0, y0, x0 + 6, y0 + 14, tone);
    };
    for line in 0..30 {
        let columns = 50 + mix32(line) % 40;
        for column in 0..columns {
            glyph(
                160 + column as usize * 10,
                150 + line as usize * 22,
                line << 16 | column,
                [0x22, 0x44, 0x33],
                12,
            );
        }
    }
    for line in 0..35 {
        let columns = 20 + mix32(line * 7 + 3) % 38;
        for column in 0..columns {
            glyph(
                1190 + column as usize * 10,
                240 + line as usize * 22,
                (line + 100) << 16 | column,
                [0xD8, 0x8C, 0x6A],
                14,
            );
        }
    }
    pixels
}

#[cfg(test)]
mod tests {
    use super::{
        av1_first_frame_is_key, detect_keyframe, h264_first_slice_is_idr, hardware_pixel_rate,
        hevc_first_slice_is_idr, measured_pixel_rate, read_leb128, software_pixel_rate,
        synthetic_nv12, EncoderInfo, EncoderTier, SW_PIXEL_RATE,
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
        // 跳过 FD_NUT(38)、UNSPEC48(48)、SUFFIX_SEI(40) 等全部非图像单元后再定位 IRAP
        let with_extra_non_vcl = [
            0, 0, 0, 1, 0x4C, 1, 0, 0, 0, 1, 0x60, 1, 0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x26, 1, 0,
            0, 0, 1, 0x50, 1,
        ];
        assert_eq!(hevc_first_slice_is_idr(&with_extra_non_vcl), Some(true));
        // 纯参数集与非图像样本一律判 None
        let params_only = [
            0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x42, 1, 0, 0, 0, 1, 0x44, 1, 0, 0, 0, 1, 0x4C, 1,
        ];
        assert_eq!(hevc_first_slice_is_idr(&params_only), None);
        // 截断头或 forbidden_zero_bit 异常时忽略
        assert_eq!(hevc_first_slice_is_idr(&[0, 0, 0, 1, 0x26]), None);
        assert_eq!(hevc_first_slice_is_idr(&[0, 0, 0, 1, 0xA6, 1]), None);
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
        // H.264 / HEVC 无图像切片时即使样本标记为 IDR 也不认定为关键帧
        let hevc_vps = [
            0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x42, 1, 0, 0, 0, 1, 0x44, 1,
        ];
        assert_eq!(detect_keyframe(Codec::H264, &[], Some(0)), None);
        assert_eq!(detect_keyframe(Codec::Hevc, &hevc_vps, Some(0)), None);
        assert_eq!(detect_keyframe(Codec::H264, &[], Some(1)), None);
        assert_eq!(detect_keyframe(Codec::H264, &[], None), None);
        // AV1 在 OBU 无法判定时回退样本图片类型（IDR = 0 / P = 1）
        assert_eq!(detect_keyframe(Codec::Av1, &[], Some(0)), Some(true));
        assert_eq!(detect_keyframe(Codec::Av1, &[], Some(1)), Some(false));
        assert_eq!(detect_keyframe(Codec::Av1, &[], Some(7)), None);
        assert_eq!(detect_keyframe(Codec::Av1, &[], None), None);
        // 没有起始码的封装（长度前缀 AVCC）：码流判不了，回退样本标记——
        // 否则真关键帧会被判成 P 帧，能力探测还会把这台编码器整体判为不可用
        let avcc = [0, 0, 0, 4, 0x65, 0x88, 0x84, 0x00];
        assert_eq!(detect_keyframe(Codec::H264, &avcc, Some(0)), Some(true));
        assert_eq!(detect_keyframe(Codec::H264, &avcc, Some(1)), Some(false));
        // 有起始码但只有参数集：仍不回退（那是纯前导数据）
        assert_eq!(detect_keyframe(Codec::Hevc, &hevc_vps, Some(0)), None);
    }

    #[test]
    fn non_vcl_prefix_coalescing_preserves_parameter_sets_and_classifies_slice() {
        let mut prefix = vec![
            0, 0, 0, 1, 0x40, 1, 0, 0, 0, 1, 0x42, 1, 0, 0, 0, 1, 0x44, 1,
        ];
        assert_eq!(detect_keyframe(Codec::Hevc, &prefix, Some(0)), None);
        let merged_idr = super::merge_non_vcl_prefix(&mut prefix, vec![0, 0, 0, 1, 0x26, 1]);
        assert!(prefix.is_empty());
        assert_eq!(
            detect_keyframe(Codec::Hevc, &merged_idr, Some(1)),
            Some(true)
        );

        let mut prefix_p = vec![0, 0, 0, 1, 0x40, 1];
        let merged_p = super::merge_non_vcl_prefix(&mut prefix_p, vec![0, 0, 0, 1, 0x02, 1]);
        assert_eq!(
            detect_keyframe(Codec::Hevc, &merged_p, Some(0)),
            Some(false)
        );
    }

    #[test]
    fn pixel_rate_by_model_takes_the_smaller_of_the_driver_report_and_the_tier_ceiling() {
        let nvidia = EncoderInfo {
            codec: Codec::Hevc,
            mft: "NVIDIA HEVC Encoder MFT".into(),
            hardware: true,
            reported_pixel_rate: Some(400_000_000),
            force_keyframe: true,
            vbv_bytes: None,
            vbv_accepted: false,
        };
        // 驱动报得比保守值低：信驱动的（弱显卡扛不动就是扛不动）
        assert_eq!(nvidia.pixel_rate(), 400_000_000);
        // 驱动报得再高，也不超过档位的保守值（HEVC 750M，和 core 的默认能力表一致）
        let boastful = EncoderInfo {
            reported_pixel_rate: Some(1_000_000_000),
            ..nvidia.clone()
        };
        assert_eq!(boastful.pixel_rate(), 750_000_000, "HEVC 硬件档的封顶");
        let quiet = EncoderInfo {
            reported_pixel_rate: Some(0),
            ..nvidia.clone()
        };
        assert_eq!(quiet.pixel_rate(), 750_000_000, "驱动没报按封顶");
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
        // 没量到按上限
        assert_eq!(
            software_pixel_rate(640, 360, 0),
            SW_PIXEL_RATE,
            "没量到按上限"
        );
    }

    #[test]
    fn hardware_pixel_rate_takes_the_smallest_of_ceiling_driver_and_measurement() {
        let mut info = EncoderInfo {
            codec: Codec::Hevc,
            mft: "测试编码器".into(),
            hardware: true,
            reported_pixel_rate: None,
            force_keyframe: true,
            vbv_bytes: None,
            vbv_accepted: false,
        };
        // 没量到：按封顶（HEVC 750M，和 core 的默认能力表一致）
        assert_eq!(hardware_pixel_rate(&info, None), 750_000_000);
        // 开发机的实测：HEVC 1080p 噪声帧 7.6 ms 一帧
        let measured = measured_pixel_rate(1920, 1080, 7_600).unwrap();
        assert_eq!(hardware_pixel_rate(&info, Some(measured)), measured);
        assert!(measured < 300_000_000, "实测 {measured}");
        // 驱动自报 400M：和实测（约 218M）取小
        info.reported_pixel_rate = Some(400_000_000);
        assert_eq!(hardware_pixel_rate(&info, Some(measured)), measured);
        // 实测比驱动自报还快：按驱动自报
        info.reported_pixel_rate = Some(100_000_000);
        assert_eq!(hardware_pixel_rate(&info, Some(measured)), 100_000_000);
        assert_eq!(hardware_pixel_rate(&info, None), 100_000_000);
    }

    #[test]
    fn measured_pixel_rate_leaves_a_fifth_as_margin() {
        // 1080p 每帧 4.4 ms：468M px/s，留两成余量后 374M
        assert_eq!(
            measured_pixel_rate(1920, 1080, 4_435),
            Some(2_073_600 * 1_000_000 * 4 / (4_435 * 5))
        );
        assert_eq!(measured_pixel_rate(1920, 1080, 0), None);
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
                    let resource: super::ID3D11Resource = source.clone().cast().unwrap();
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
                        if encoder.info.force_keyframe {
                            "强制关键帧有效"
                        } else {
                            "已改走固定 GOP"
                        }
                    );
                }
            }
        }
    }

    /// 实机：本机每一档编码器（硬件、软件 × H.264 / HEVC / AV1）吐出来的码流都是闭合 GOP、
    /// 没有重排——逐帧按码流读片类型和随机接入点种类，中途再要一个关键帧。顺带把编码器里
    /// B 帧 / 开放 GOP / 参考帧几个参数读回来。
    /// `cargo test -p rc-encode-mf gop_is_closed -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn gop_is_closed_on_every_encoder() {
        use super::*;
        use crate::bitstream::GopInspector;
        use windows::Win32::Media::MediaFoundation::CODECAPI_AVEncMPVGOPOpen;

        let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
            .expect("COM");
        let shared = SharedDevice::get().expect("D3D11");
        let (width, height) = (1920u32, 1080u32);
        let mut open = Vec::new();
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            for tier in [EncoderTier::Hardware, EncoderTier::Software] {
                let cfg = EncoderConfig {
                    codec,
                    resolution: Resolution::new(width, height),
                    fps: 60,
                    bitrate_bps: 14_000_000,
                    ..EncoderConfig::default()
                };
                let Ok(mut encoder) = MfEncoder::with_tier(cfg, tier) else {
                    eprintln!("{codec:?} {tier:?}: 这一档没有");
                    continue;
                };
                let source = shared.create_nv12_texture(width, height).unwrap();
                let resource: super::ID3D11Resource = source.clone().cast().unwrap();
                let mut frame = CapturedFrame {
                    texture: rc_capture::FrameTexture::D3D11(Interface::as_raw(&source)),
                    timestamp: Timestamp(1),
                    dirty: None,
                    seq: rc_types::CaptureSeq(1),
                    is_repeat: false,
                    resource_guard: None,
                };
                let mut ts = SteppingTimestamp::new(60);
                let mut gop = GopInspector::new(codec);
                let mut frames = Vec::new();
                let mut first_frame = Vec::new();
                for index in 0..48u8 {
                    if index > 0 {
                        frame.timestamp = Timestamp(ts.next());
                        upload_nv12(
                            &shared,
                            &resource,
                            width,
                            height,
                            &synthetic_nv12(width, height, index),
                        );
                    }
                    let deadline = Timestamp(frame.timestamp.0 + PROBE_BUDGET_US);
                    let (encoded, _) = encoder
                        .encode_frame(&frame, index == 0 || index == 24, deadline)
                        .unwrap_or_else(|err| panic!("{codec:?} {tier:?} 第 {index} 帧：{err}"));
                    if index == 0 {
                        first_frame = encoded.data.clone();
                    }
                    let picture = gop.feed(&encoded.data);
                    frames.push(format!(
                        "{:?}",
                        picture.map(|p| (p.access, p.slices, p.leading_slices, p.hidden_keyframe))
                    ));
                }
                let supported =
                    |key: &super::GUID| unsafe { encoder.codec.IsSupported(key) }.is_ok();
                eprintln!(
                    "{codec:?} {tier:?} {}：认 B 帧开关 {} / 开放 GOP 开关 {}；读回 B 帧 {:?} / 开放 GOP {:?} / 参考帧 {:?}；{}",
                    encoder.info().mft,
                    supported(&CODECAPI_AVEncMPVDefaultBPictureCount),
                    supported(&CODECAPI_AVEncMPVGOPOpen),
                    read_rate_u32(&encoder.codec, &CODECAPI_AVEncMPVDefaultBPictureCount),
                    read_rate_u32(&encoder.codec, &CODECAPI_AVEncMPVGOPOpen),
                    read_rate_u32(&encoder.codec, &CODECAPI_AVEncVideoMaxNumRefFrame),
                    gop.summary()
                );
                eprintln!("  逐帧：{}", frames.join(" "));
                if std::env::var_os("RC_TEST_DUMP_NAL").is_some() {
                    dump_nals(codec, "首帧", &first_frame);
                }
                if !gop.summary().is_closed() {
                    open.push(format!("{codec:?} {tier:?} {}", encoder.info().mft));
                }
            }
        }
        assert!(open.is_empty(), "不是闭合 GOP 或带重排：{open:?}");
    }

    /// 实机：各档硬件编码器的实际吞吐（单帧编码耗时，一次只有一帧在编——和会话里一样）。
    /// 换着画面编噪声帧，量每帧 `encode_frame` 的耗时，折成 px/s，和上报的吞吐上限对照。
    /// `cargo test -p rc-encode-mf hardware_encode_throughput -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn hardware_encode_throughput() {
        use super::*;
        let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
            .expect("COM");
        let shared = SharedDevice::get().expect("D3D11");
        for (width, height) in [(1920u32, 1080u32), (2560u32, 1440u32)] {
            let noise: Vec<Vec<u8>> = (0..4)
                .map(|index| synthetic_nv12(width, height, 200 + index))
                .collect();
            for codec in [Codec::H264, Codec::Hevc] {
                let cfg = EncoderConfig {
                    codec,
                    resolution: Resolution::new(width, height),
                    fps: 120,
                    bitrate_bps: 60_000_000,
                    ..EncoderConfig::default()
                };
                let Ok(mut encoder) = MfEncoder::with_tier(cfg, EncoderTier::Hardware) else {
                    eprintln!("{codec:?}: 没有硬件编码器");
                    continue;
                };
                let source = shared.create_nv12_texture(width, height).unwrap();
                let resource: super::ID3D11Resource = source.clone().cast().unwrap();
                let mut frame = CapturedFrame {
                    texture: rc_capture::FrameTexture::D3D11(Interface::as_raw(&source)),
                    timestamp: Timestamp(1),
                    dirty: None,
                    seq: rc_types::CaptureSeq(1),
                    is_repeat: false,
                    resource_guard: None,
                };
                let mut ts = SteppingTimestamp::new(120);
                let mut micros = Vec::new();
                let mut bytes = 0usize;
                for index in 0..61u8 {
                    frame.timestamp = Timestamp(ts.next());
                    upload_nv12(
                        &shared,
                        &resource,
                        width,
                        height,
                        &noise[usize::from(index) % 4],
                    );
                    let deadline = Timestamp(frame.timestamp.0 + PROBE_BUDGET_US);
                    let started = Instant::now();
                    let (encoded, _) = encoder.encode_frame(&frame, index == 0, deadline).unwrap();
                    let elapsed = started.elapsed().as_micros();
                    if index == 0 {
                        // 首帧是关键帧，另算
                        eprintln!(
                            "  {codec:?} {width}×{height} 首帧（关键帧）：{elapsed} µs，{} 字节",
                            encoded.data.len()
                        );
                        continue;
                    }
                    micros.push(elapsed);
                    bytes += encoded.data.len();
                }
                micros.sort_unstable();
                let at = |q: usize| micros[(micros.len() - 1) * q / 100];
                let median_us = at(50);
                let px = u64::from(width) * u64::from(height);
                eprintln!(
                    "{codec:?} {} {width}×{height}（{} 帧）：单帧耗时 p50 {median_us} µs / p95 {} µs / 最大 {} µs → p50 吞吐 {:.0} M px/s；码流 {:.1} Mbps；上报上限 {} px/s",
                    encoder.info().mft,
                    micros.len(),
                    at(95),
                    micros[micros.len() - 1],
                    px as f64 / median_us as f64,
                    bytes as f64 * 8.0 / 1e6 / micros.len() as f64 * 120.0,
                    encoder.info().pixel_rate()
                );
            }
        }
    }

    /// 实机：画质菜单把码率从 14M 切到「流畅 4M」之后，码率多少帧收敛、有没有过冲。
    /// core v0.2.16 的 `set_bitrate_manual` 走的就是这条路；macOS 是靠按档位设 QP 下限做的，
    /// MF 的硬件编码器不认 QP 键（见 `qp_keys_are_supported_or_not`），这里看码控自己收不收得住。
    /// `cargo test -p rc-encode-mf low_bitrate_switch -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn low_bitrate_switch_converges() {
        use super::*;
        let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
            .expect("COM");
        // 先把能力探测跑一遍：会话里的编码器按探测出来的突发上限方案建
        let _ = probe_encoder(
            EncoderConfig {
                resolution: Resolution::new(1920, 1080),
                fps: 60,
                bitrate_bps: 14_000_000,
                ..EncoderConfig::default()
            },
            EncoderTier::Hardware,
        );
        let shared = SharedDevice::get().expect("D3D11");
        let (width, height) = (1920u32, 1080u32);
        for codec in [Codec::H264, Codec::Hevc] {
            for tier in [EncoderTier::Hardware, EncoderTier::Software] {
                let noise: Vec<Vec<u8>> = (0..4)
                    .map(|index| synthetic_nv12(width, height, 200 + index))
                    .collect();
                let source = shared.create_nv12_texture(width, height).unwrap();
                let resource: super::ID3D11Resource = source.clone().cast().unwrap();
                let cfg = EncoderConfig {
                    codec,
                    resolution: Resolution::new(width, height),
                    fps: 60,
                    bitrate_bps: 14_000_000,
                    ..EncoderConfig::default()
                };
                let Ok(mut encoder) = MfEncoder::with_tier(cfg, tier) else {
                    eprintln!("{codec:?} {tier:?}: 这一档没有");
                    continue;
                };
                let mut frame = CapturedFrame {
                    texture: rc_capture::FrameTexture::D3D11(Interface::as_raw(&source)),
                    timestamp: Timestamp(1),
                    dirty: None,
                    seq: rc_types::CaptureSeq(1),
                    is_repeat: false,
                    resource_guard: None,
                };
                let mut ts = SteppingTimestamp::new(60);
                let mut sizes = Vec::new();
                let mut keyframes = Vec::new();
                const BEFORE: usize = 20;
                const AFTER: usize = 60;
                for index in 0..(BEFORE + AFTER) {
                    if index == BEFORE {
                        encoder
                            .set_bitrate_manual(4_000_000)
                            .expect("set_bitrate_manual");
                    }
                    frame.timestamp = Timestamp(ts.next());
                    upload_nv12(&shared, &resource, width, height, &noise[index % 4]);
                    let deadline = Timestamp(frame.timestamp.0 + PROBE_BUDGET_US);
                    let (encoded, _) = encoder.encode_frame(&frame, index == 0, deadline).unwrap();
                    sizes.push(encoded.data.len());
                    keyframes.push(encoded.is_keyframe);
                }
                let mbps = |slice: &[usize]| {
                    slice.iter().map::<u64, _>(|&n| n as u64).sum::<u64>() as f64 * 8.0 * 60.0
                        / 1e6
                        / slice.len() as f64
                };
                eprintln!(
                    "{codec:?} {tier:?} {}：切换前 {:.1} Mbps → 切换后 1–5 帧 {:.1} / 6–10 帧 {:.1} / 11–20 帧 {:.1} / 21–60 帧 {:.1} Mbps；切换后最大帧 {} 字节；重建后的关键帧在第 {} 帧",
                    encoder.info().mft,
                    mbps(&sizes[..BEFORE]),
                    mbps(&sizes[BEFORE..BEFORE + 5]),
                    mbps(&sizes[BEFORE + 5..BEFORE + 10]),
                    mbps(&sizes[BEFORE + 10..BEFORE + 20]),
                    mbps(&sizes[BEFORE + 20..]),
                    sizes[BEFORE..].iter().max().copied().unwrap(),
                    keyframes[BEFORE..]
                        .iter()
                        .position(|&k| k)
                        .map_or(usize::MAX, |p| p + 1)
                );
            }
        }
    }

    /// 实机：各档编码器认不认 QP 相关的 `ICodecAPI` 键（最小 / 最大 / 当前 QP）。macOS 给
    /// VideoToolbox 按码率档位设 QP 下限（`MinAllowedFrameQP`），MF 上认不认要先量。
    /// `cargo test -p rc-encode-mf qp_keys -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn qp_keys_are_supported_or_not() {
        use super::*;
        use windows::Win32::Media::MediaFoundation::{
            CODECAPI_AVEncVideoEncodeQP, CODECAPI_AVEncVideoMaxQP, CODECAPI_AVEncVideoMinQP,
        };
        let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
            .expect("COM");
        for codec in [Codec::H264, Codec::Hevc] {
            for tier in [EncoderTier::Hardware, EncoderTier::Software] {
                let cfg = EncoderConfig {
                    codec,
                    resolution: Resolution::new(1920, 1080),
                    fps: 60,
                    bitrate_bps: 4_000_000,
                    ..EncoderConfig::default()
                };
                let Ok(encoder) = MfEncoder::with_tier(cfg, tier) else {
                    eprintln!("{codec:?} {tier:?}: 这一档没有");
                    continue;
                };
                let key = |name: &str, key: &super::GUID| {
                    let supported = unsafe { encoder.codec.IsSupported(key) }.is_ok();
                    let current = read_rate_u32(&encoder.codec, key);
                    let written = if set_u32(&encoder.codec, key, 26).is_ok() {
                        "成功"
                    } else {
                        "被拒"
                    };
                    eprintln!(
                        "  {name}: IsSupported {supported} / 设 26 {written} / 读回 {current:?} → {:?}",
                        read_rate_u32(&encoder.codec, key)
                    );
                };
                eprintln!("{codec:?} {tier:?} {}：", encoder.info().mft);
                key("MinQP", &CODECAPI_AVEncVideoMinQP);
                key("MaxQP", &CODECAPI_AVEncVideoMaxQP);
                key("EncodeQP", &CODECAPI_AVEncVideoEncodeQP);
            }
        }
    }

    /// 实机测试排错用（`RC_TEST_DUMP_NAL=1`）：把一个访问单元里的 NAL 单元逐个打出来
    /// （类型、长度、前 24 字节），好对着码流手工核对片头的读法。
    fn dump_nals(codec: Codec, label: &str, data: &[u8]) {
        let mut starts = Vec::new();
        let mut at = 0;
        while at + 3 <= data.len() {
            if data[at..at + 3] == [0, 0, 1] {
                starts.push(at + 3);
                at += 3;
            } else {
                at += 1;
            }
        }
        for (index, &start) in starts.iter().enumerate() {
            let stop = starts.get(index + 1).map_or(data.len(), |next| next - 3);
            let nal = &data[start..stop];
            let kind = match codec {
                Codec::Av1 => (nal[0] >> 3) & 0x0F,
                Codec::Hevc => (nal[0] >> 1) & 0x3F,
                Codec::H264 => nal[0] & 0x1F,
            };
            let head = nal.len().min(24);
            eprintln!(
                "    {label} NAL 类型 {kind}：{} 字节，{:02X?}",
                nal.len(),
                &nal[..head]
            );
        }
    }

    /// 读编码器当前的一个 U32 码控参数（`VT_UI4`）。
    fn read_rate_u32(codec: &super::ICodecAPI, key: &super::GUID) -> Option<u32> {
        let value = unsafe { codec.GetValue(key) }.ok()?;
        u32::try_from(&value).ok()
    }

    /// 给实机测试换画面：光标闪一下（2×16 的小竖条，几乎不动的画面），或整屏换成
    /// 新噪声（最费码率的画面）。
    #[derive(Clone, Copy)]
    enum Edit {
        /// 光标闪一下。
        Cursor(usize),
        /// 整屏换成新噪声。
        Full(usize),
    }

    /// 1080p 的满屏噪声帧，备几张轮着用：生成一张在调试构建下要几百毫秒。
    fn noise_frames() -> &'static [Vec<u8>] {
        static NOISE: super::OnceLock<Vec<Vec<u8>>> = super::OnceLock::new();
        NOISE.get_or_init(|| {
            (0..4)
                .map(|index| synthetic_nv12(1920, 1080, 40 + index))
                .collect()
        })
    }

    fn apply_edit(pixels: &mut [u8], width: u32, height: u32, edit: Edit) {
        let (w, h) = (width as usize, height as usize);
        match edit {
            Edit::Cursor(index) => {
                let value = if index % 2 == 0 { 0xD8 } else { 0x1E };
                for row in 600..616 {
                    pixels[row * w + 1500..row * w + 1502].fill(value);
                }
            }
            Edit::Full(index) => {
                debug_assert_eq!((width, height), (1920, 1080), "噪声帧只备了 1080p");
                let noise = &noise_frames()[index % noise_frames().len()];
                pixels[..w * h].copy_from_slice(&noise[..w * h]);
            }
        }
    }

    /// 读回一张 NV12 纹理左上角 `width`×`height` 的亮度平面。
    unsafe fn luma_of(
        shared: &super::SharedDevice,
        raw: *mut core::ffi::c_void,
        width: u32,
        height: u32,
    ) -> Vec<u8> {
        use windows::core::Interface;
        use windows::Win32::Graphics::Direct3D11::{
            ID3D11Resource, ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE,
            D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
        };
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
        let texture = ID3D11Texture2D::from_raw_borrowed(&raw).expect("解码纹理");
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        let mut staging = None;
        shared
            .device()
            .CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: desc.Width,
                    Height: desc.Height,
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
            .expect("暂存纹理");
        let staging = staging.expect("暂存纹理");
        let source: ID3D11Resource = texture.clone().cast().expect("资源");
        let target: ID3D11Resource = staging.clone().cast().expect("资源");
        shared.context().CopyResource(&target, &source);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        shared
            .context()
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .expect("Map");
        let pitch = mapped.RowPitch as usize;
        let rows =
            std::slice::from_raw_parts(mapped.pData as *const u8, pitch * desc.Height as usize);
        let mut luma = vec![0u8; (width * height) as usize];
        for row in 0..height as usize {
            let at = row * width as usize;
            luma[at..at + width as usize]
                .copy_from_slice(&rows[row * pitch..row * pitch + width as usize]);
        }
        shared.context().Unmap(&staging, 0);
        luma
    }

    /// 亮度平面的峰值信噪比（dB）。
    fn psnr(a: &[u8], b: &[u8]) -> f64 {
        let mse = a
            .iter()
            .zip(b)
            .map(|(x, y)| {
                let d = i32::from(*x) - i32::from(*y);
                (d * d) as f64
            })
            .sum::<f64>()
            / a.len().max(1) as f64;
        if mse == 0.0 {
            f64::INFINITY
        } else {
            10.0 * (255.0 * 255.0 / mse).log10()
        }
    }

    #[test]
    fn pts_steps_follow_capture_timestamps_capped_at_one_frame_period() {
        let period = 1_000_000u32 / 60;
        let mut pts = super::MonotonicPts::new(60);
        // 首帧按一个帧周期算
        assert_eq!(pts.advance(5_000), (i64::from(period), period));
        // 真实间隔：不到一个帧周期的照实（VFR）
        assert_eq!(pts.advance(11_000), (i64::from(period) + 6_000, 6_000));
        // 超过一个帧周期的钳回去：静止 10 秒之后来的那一帧也只算一个帧周期
        assert_eq!(
            pts.advance(10_011_000),
            (i64::from(period) * 2 + 6_000, period)
        );
        // 时间戳相同：下限 1 ms，严格单调
        assert_eq!(pts.advance(10_011_000).1, 1_000);
        // 倒退：同样取下限
        assert_eq!(pts.advance(1_000).1, 1_000);
        // 回绕：上一帧接近 u32::MAX、这一帧从 0 附近重新开始，差值按回绕算（5000 + 1 + 7000）
        let mut pts = super::MonotonicPts::new(60);
        let _ = pts.advance(u32::MAX - 5_000);
        assert_eq!(pts.advance(7_000).1, 12_001);
        // 帧率越高帧周期越短；帧率为 0 不除零，按 1 秒
        assert_eq!(super::MonotonicPts::new(120).advance(0).1, 8_333);
        assert_eq!(super::MonotonicPts::new(0).advance(0).1, 1_000_000);
    }

    #[test]
    fn vbv_size_and_pacer_cap_follow_core() {
        assert_eq!(super::vbv_buffer_bytes(14_000_000, 500), 875_000);
        assert_eq!(super::vbv_buffer_bytes(14_000_000, 2_000), 3_500_000);
        // core 的 Pacer::max_queued_bytes：100 ms 的字节数，钳在 384 KiB 与 2 MiB 之间
        assert_eq!(super::pacer_byte_cap(8_000_000), 384 * 1024);
        assert_eq!(super::pacer_byte_cap(28_000_000), 384 * 1024);
        assert_eq!(super::pacer_byte_cap(40_000_000), 500_000);
        assert_eq!(super::pacer_byte_cap(200_000_000), 2 * 1024 * 1024);
    }

    #[test]
    fn burst_window_needs_an_intact_first_frame_small_frames_and_no_worse_rate() {
        use super::{BurstPlan, BurstSample};
        let sample = |idr_bytes: usize, max_frame_bytes: usize, bps: u64| BurstSample {
            idr_bytes,
            max_frame_bytes,
            bps,
        };
        let passes = |tuned: BurstSample, default: BurstSample| {
            super::burst_window_passes(&tuned, &default, 14_000_000)
        };
        // 开发机 NVIDIA H.264 的探测实测：VBV 500 ms 下首帧没缩、最大帧 88 KiB、
        // 噪声画面 16.6 Mbps；默认码控同样这 16 帧是 32.7 Mbps、最大帧 418 KiB
        assert!(passes(
            sample(45_622, 88_511, 16_626_240),
            sample(45_622, 417_766, 32_729_250)
        ));
        // NVIDIA HEVC 的探测实测：VBV 2 s 下首帧保住 96%、最大帧就是首帧、噪声画面 21.1 Mbps，
        // 默认码控同样这 16 帧是 24.1 Mbps——不到目标的 1.5 倍，也不比默认码控差，算过
        assert!(passes(
            sample(218_213, 218_213, 21_096_090),
            sample(226_369, 226_369, 24_134_760)
        ));
        // 首帧被压扁（HEVC 在 500 ms 下只有默认的四成多）
        assert!(!passes(
            sample(98_376, 98_376, 15_472_890),
            sample(226_369, 226_369, 24_134_760)
        ));
        // 刚好七成算过，差一点不过
        assert!(passes(sample(70, 0, 0), sample(100, 0, u64::MAX)));
        assert!(!passes(sample(69, 0, 0), sample(100, 0, u64::MAX)));
        // 单帧超过 Pacer 的字节上限（微软 HEVC 扩展的 1.5 MB）
        assert!(!passes(
            sample(226_369, 1_524 * 1024, 0),
            sample(226_369, 1_524 * 1024, u64::MAX)
        ));
        // 码率比默认码控还高：微软 H.264 软编设了缓冲后 49.55 Mbps，默认是 33.5 Mbps
        assert!(!passes(
            sample(82 * 1024, 100 * 1024, 49_550_000),
            sample(82 * 1024, 641 * 1024, 33_520_000)
        ));
        // 比默认码控高一点点在余量之内（5% + 0.5 Mbps），过了余量不行（这两个数是编的边界值）
        assert!(passes(sample(1, 1, 21_970_000), sample(1, 1, 20_450_000)));
        assert!(!passes(sample(1, 1, 21_980_000), sample(1, 1, 20_450_000)));
        // 默认码控自己就超了目标的 2 倍（Pacer 的排空倍率）：设了缓冲也没压下来就不过
        assert!(!passes(sample(1, 1, 28_000_000), sample(1, 1, u64::MAX)));
        // 目标码率高时 Pacer 的上限跟着放宽。4K60 / 80 Mbps 的实测：VBV 500 ms（5 MB）下
        // 首帧 55 KiB 没缩、最大帧 477 KiB（上限 1,000,000 字节以内）、80.04 Mbps；默认码控是
        // 3544 KiB 的单帧、114.83 Mbps
        assert!(super::burst_window_passes(
            &sample(55 * 1024, 477 * 1024, 80_040_000),
            &sample(55 * 1024, 3_544 * 1024, 114_830_000),
            80_000_000
        ));
        // 码率翻倍（升或降）才重建编码器；自适应码率的微调不触发
        assert!(!super::bitrate_outgrown(27_999_997, 14_000_000));
        assert!(super::bitrate_outgrown(28_000_000, 14_000_000));
        assert!(super::bitrate_outgrown(80_000_000, 14_000_000));
        assert!(super::bitrate_outgrown(7_000_000, 14_000_000));
        assert!(!super::bitrate_outgrown(7_000_001, 14_000_000));
        assert!(!super::bitrate_outgrown(15_750_000, 14_000_000));

        // 方案决定 VBV 大小；没测过、测不过的都不设
        assert_eq!(BurstPlan::Vbv(500).vbv_bytes(14_000_000), Some(875_000));
        assert_eq!(BurstPlan::Vbv(2_000).vbv_bytes(14_000_000), Some(3_500_000));
        assert_eq!(BurstPlan::Default.vbv_bytes(14_000_000), None);
        assert_eq!(BurstPlan::Unchecked.vbv_bytes(14_000_000), None);
        assert_eq!(
            super::burst_plan(Codec::H264, "没有这台编码器"),
            BurstPlan::Unchecked
        );
    }

    /// 实机：突发上限的探测结论，和按结论建出来的编码器的实际表现。
    ///
    /// 先把 H.264 / HEVC 的硬件档各探测一遍（会顺带量出突发上限），再按量出来的方案建
    /// 编码器，打出来：首帧的大小和解码后的 PSNR（对照默认码控）、光标闪烁与满屏运动下的
    /// 最大帧、运行中改码率之后 VBV 跟没跟。设了 VBV 的，最大帧必须不超过 Pacer 的字节上限。
    /// `cargo test -p rc-encode-mf hardware_rate_control -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn hardware_rate_control() {
        use super::*;
        use super::{pacer_byte_cap, BurstPlan};
        use rc_decode::Decoder as _;
        use windows::Win32::Media::MediaFoundation::CODECAPI_AVEncCommonBufferSize;

        const WIDTH: u32 = 1920;
        const HEIGHT: u32 = 1080;
        const BITRATE: u32 = 14_000_000;
        // 把编码器的日志打出来：探测的结论是怎么量出来的都在里面
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_test_writer()
            .try_init();
        let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
            .expect("COM");
        let shared = SharedDevice::get().expect("D3D11");
        let base = desktop_nv12(WIDTH, HEIGHT);
        let source = shared.create_nv12_texture(WIDTH, HEIGHT).unwrap();
        let resource: super::ID3D11Resource = source.clone().cast().unwrap();

        for codec in [Codec::H264, Codec::Hevc] {
            let config = EncoderConfig {
                codec,
                resolution: Resolution::new(WIDTH, HEIGHT),
                fps: 60,
                bitrate_bps: BITRATE,
                ..EncoderConfig::default()
            };
            // probe_encoder 自己拿 MFT 建立锁（不可重入），外面不能再拿
            let probe = super::probe_encoder(config, EncoderTier::Hardware);
            let Ok(probe) = probe else {
                eprintln!("{codec:?}: 没有硬件编码档");
                continue;
            };
            eprintln!(
                "{codec:?} {}：探测出的突发上限 {:?}",
                probe.info.mft, probe.burst
            );
            for (name, plan) in [
                ("默认码控", BurstPlan::Default),
                ("按探测结论", probe.burst),
            ] {
                let mut decoder = None;
                let mut encoder = {
                    let _setup = rc_win32core::mf::lock_transform_setup();
                    MfEncoder::with_selection_locked(
                        config,
                        Selection::Named(&probe.info.mft),
                        Some(plan),
                        Some(Arc::clone(&shared)),
                    )
                }
                .expect("建编码器");
                let vbv_after_build = encoder.info().vbv_bytes;
                for (scenario, edit, frames) in [
                    ("光标闪烁", Edit::Cursor as fn(usize) -> Edit, 240usize),
                    ("满屏运动", Edit::Full, 120),
                ] {
                    upload_nv12(&shared, &resource, WIDTH, HEIGHT, &base);
                    let mut pixels = base.clone();
                    let (mut idr, mut idr_psnr) = (0usize, 0.0);
                    let (mut count, mut total, mut max) = (0usize, 0usize, 0usize);
                    for index in 0..frames {
                        let ts = index as u32 * 16_667 + 1;
                        if index > 0 {
                            apply_edit(&mut pixels, WIDTH, HEIGHT, edit(index));
                            upload_nv12(&shared, &resource, WIDTH, HEIGHT, &pixels);
                        }
                        let frame = CapturedFrame {
                            texture: rc_capture::FrameTexture::D3D11(Interface::as_raw(&source)),
                            timestamp: Timestamp(ts),
                            dirty: None,
                            seq: rc_types::CaptureSeq(index as u64 + 1),
                            is_repeat: false,
                            resource_guard: None,
                        };
                        let (encoded, _) = encoder
                            .encode_frame(&frame, index == 0, Timestamp(ts + PROBE_BUDGET_US))
                            .expect("编码");
                        if index == 0 {
                            idr = encoded.data.len();
                            let decoder = decoder.get_or_insert_with(|| {
                                rc_decode_mf::new_decoder(rc_decode_mf::MfDecoderConfig {
                                    codec,
                                    frame_size: Resolution::new(WIDTH, HEIGHT),
                                    ..Default::default()
                                })
                                .expect("解码器")
                            });
                            if let Ok(rc_decode::DecodeOutput::Frame(decoded)) =
                                decoder.decode(&encoded.data, FrameKind::Idr, Timestamp(ts))
                            {
                                if let rc_capture::FrameTexture::D3D11(raw) = decoded.texture {
                                    let luma = unsafe { luma_of(&shared, raw, WIDTH, HEIGHT) };
                                    idr_psnr = psnr(&luma, &pixels[..(WIDTH * HEIGHT) as usize]);
                                }
                            }
                        } else {
                            count += 1;
                            total += encoded.data.len();
                            max = max.max(encoded.data.len());
                        }
                    }
                    eprintln!(
                        "  {name:<6} {scenario}：首帧 {:>4} KiB / PSNR {:>5.1} dB | 其余 {:>3} 帧 均值 {:>3} KiB 最大 {:>4} KiB = {:>5.2} Mbps",
                        idr / 1024,
                        idr_psnr,
                        count,
                        total / count / 1024,
                        max / 1024,
                        total as f64 * 8.0 / (count as f64 * 16_667.0 / 1e6) / 1e6,
                    );
                    if vbv_after_build.is_some() {
                        assert!(
                            max <= pacer_byte_cap(BITRATE),
                            "设了 VBV 的最大帧 {} 字节超过了 Pacer 的上限 {} 字节",
                            max,
                            pacer_byte_cap(BITRATE)
                        );
                    }
                }
                // 运行中改码率：小幅调整（自适应码率那种）只改平均码率、缓冲不动；升或降
                // 超过两倍就按新码率重建，缓冲跟着重新算
                let before = read_rate_u32(&encoder.codec, &CODECAPI_AVEncCommonBufferSize);
                let _ = encoder.set_bitrate(12_000_000);
                let small = read_rate_u32(&encoder.codec, &CODECAPI_AVEncCommonBufferSize);
                let _ = encoder.set_bitrate(3_000_000);
                let rebuilt = read_rate_u32(&encoder.codec, &CODECAPI_AVEncCommonBufferSize);
                eprintln!(
                    "  {name:<6} 运行中改成 12 Mbps：缓冲读回 {before:?} → {small:?}；再降到 3 Mbps（超过两倍，重建）→ {rebuilt:?}（方案 {plan:?}）"
                );
                if let Some(bytes) = plan.vbv_bytes(3_000_000) {
                    assert_eq!(rebuilt, Some(bytes), "重建后缓冲要按新码率重新算");
                }
            }
        }
    }

    /// macOS 端 VideoToolbox 编码器的 `ContentAdaptiveRateController`（v0.2.12），原样搬过来
    /// 只给实机对照实验 `hardware_light_load` 用——**Windows 被控端不启用它**，原因和数据
    /// 写在那个测试的文档里。
    ///
    /// 按每一帧的脏区占比，在码率上限以内平滑地下调、或者一帧之内恢复写给编码器的目标码率：
    ///
    /// - 关键帧、或脏区 ≥ 20%：当前目标一帧之内回到上限；
    /// - 脏区 5%–20%：目标 = 上限 × 0.55；< 5%：上限 × 0.25；< 5% 且帧间隔在 80 ms 到 10 s
    ///   之间（阅读、慢速打字这类稀疏更新）：上限 × 0.20。都不低于文字清晰度底线；
    /// - 向下不一步到位：连续 12 帧低变动、持续 ≥ 600 ms、距上次下调 ≥ 500 ms 才降一步
    ///   （每步降「与目标的差」的 25%，至少当前目标的 10%），免得码率来回抽搐；
    /// - 不知道脏区（`None`）时按 100% 上限，不误限流；明确零变化（零面积矩形）按 0 算。
    #[derive(Debug, Clone)]
    struct ContentAdaptiveRate {
        /// 文字清晰度底线（bps），按 codec 和分辨率算出来的值；用的时候再和上限取小。
        text_floor_bps: u32,
        /// 一帧的像素数。
        frame_pixels: u64,
        /// 用户 / 网络设定的码率上限。
        ceiling_bps: u32,
        /// 当前写给编码器的目标码率。
        active_bps: u32,
        /// 上一帧的采集时间戳。
        last_frame_ts_us: Option<u32>,
        /// 连续「目标低于当前目标」的帧数。
        low_demand_streak: u32,
        /// 这一轮低变动从哪一帧开始。
        low_demand_since_ts_us: Option<u32>,
        /// 上一次下调（或抬升）的时间戳，冷却从这里算。
        last_decay_ts_us: Option<u32>,
    }

    /// 连续低变动帧的最少帧数（防抖）。
    const DECAY_STREAK_MIN: u32 = 12;
    /// 低变动至少持续这么久才开始下调（微秒）。
    const DECAY_HOLD_US: u32 = 600_000;
    /// 两次下调的最短间隔（微秒）。
    const DECAY_COOLDOWN_US: u32 = 500_000;
    /// 稀疏更新的帧间隔范围（微秒）：低于 12.5 fps。
    const SPARSE_GAP_US: std::ops::RangeInclusive<u32> = 80_000..=10_000_000;

    /// 文字清晰度底线（bps）：按 codec 每像素每秒多少比特折算，再钳在经验范围内。
    /// H.264 在 1080p 约 2.0 Mbps，HEVC 约 1.35 Mbps，AV1 约 1.14 Mbps。
    fn text_floor_bps(codec: Codec, frame_pixels: u64) -> u32 {
        // （分子，分母，下限，上限）
        let (num, den, min, max): (u64, u64, u64, u64) = match codec {
            Codec::H264 => (100, 100, 1_200_000, 3_800_000),
            Codec::Hevc => (65, 100, 800_000, 2_500_000),
            Codec::Av1 => (55, 100, 650_000, 2_200_000),
        };
        u32::try_from(
            frame_pixels
                .saturating_mul(num)
                .saturating_div(den)
                .clamp(min, max),
        )
        .unwrap_or(u32::MAX)
    }

    impl ContentAdaptiveRate {
        fn new(codec: Codec, resolution: Resolution, ceiling_bps: u32) -> Self {
            let ceiling_bps = ceiling_bps.max(1);
            let frame_pixels =
                u64::from(resolution.width.max(1)) * u64::from(resolution.height.max(1));
            Self {
                text_floor_bps: text_floor_bps(codec, frame_pixels),
                frame_pixels,
                ceiling_bps,
                active_bps: ceiling_bps,
                last_frame_ts_us: None,
                low_demand_streak: 0,
                low_demand_since_ts_us: None,
                last_decay_ts_us: None,
            }
        }

        /// 脏区占比对应的码率倍数（相对上限），写成（分子，分母）。
        fn scale_for(dirty_ratio: f64, gap_us: u32, force_idr: bool) -> (u64, u64) {
            if force_idr || dirty_ratio >= 0.20 {
                (1, 1)
            } else if dirty_ratio >= 0.05 {
                (55, 100)
            } else if SPARSE_GAP_US.contains(&gap_us) {
                (20, 100)
            } else {
                (25, 100)
            }
        }

        /// 这一帧期望的目标码率：上限 × 倍数（四舍五入），钳在清晰度底线和上限之间。
        fn desired_bps(&self, dirty: Option<rc_types::Rect>, gap_us: u32, force_idr: bool) -> u32 {
            let dirty_ratio = match dirty {
                Some(rect) => {
                    let area = u64::from(rect.width).saturating_mul(u64::from(rect.height));
                    (area as f64 / self.frame_pixels.max(1) as f64).clamp(0.0, 1.0)
                }
                None => 1.0,
            };
            let (num, den) = Self::scale_for(dirty_ratio, gap_us, force_idr);
            let scaled = (u64::from(self.ceiling_bps) * num + den / 2) / den;
            u32::try_from(scaled)
                .unwrap_or(u32::MAX)
                .clamp(self.text_floor_bps.min(self.ceiling_bps), self.ceiling_bps)
        }

        fn clear_streak(&mut self) {
            self.low_demand_streak = 0;
            self.low_demand_since_ts_us = None;
        }

        /// 编码前评估这一帧：需要改写编码器的目标码率时返回新值。`dirty` 是采集端报的脏区，
        /// `frame_ts_us` 是采集时间戳（`u32` 微秒，按回绕算差值）。
        fn on_frame(
            &mut self,
            dirty: Option<rc_types::Rect>,
            frame_ts_us: u32,
            force_idr: bool,
        ) -> Option<u32> {
            let gap_us = self
                .last_frame_ts_us
                .map_or(0, |prev| frame_ts_us.wrapping_sub(prev));
            self.last_frame_ts_us = Some(frame_ts_us);
            let desired_bps = self.desired_bps(dirty, gap_us, force_idr);

            // 1）即时抬升：大变动 / 关键帧一帧之内回到目标。差不到 12% 的不做无谓的改写
            if force_idr || desired_bps > self.active_bps {
                self.clear_streak();
                let big_enough = u64::from(desired_bps) * 100 >= u64::from(self.active_bps) * 112;
                let back_to_ceiling =
                    desired_bps == self.ceiling_bps && self.active_bps < self.ceiling_bps;
                if big_enough || back_to_ceiling {
                    self.active_bps = desired_bps;
                    self.last_decay_ts_us = Some(frame_ts_us);
                    return Some(self.active_bps);
                }
                return None;
            }

            // 2）平滑衰减：连续低变动帧够多、持续够久、过了冷却，才降一步
            if desired_bps >= self.active_bps {
                self.clear_streak();
                return None;
            }
            if self.low_demand_streak == 0 {
                self.low_demand_since_ts_us = Some(frame_ts_us);
            }
            self.low_demand_streak = self.low_demand_streak.saturating_add(1);
            if self.low_demand_streak < DECAY_STREAK_MIN {
                return None;
            }
            let since = self.low_demand_since_ts_us?;
            if frame_ts_us.wrapping_sub(since) < DECAY_HOLD_US {
                return None;
            }
            if let Some(last) = self.last_decay_ts_us {
                if frame_ts_us.wrapping_sub(last) < DECAY_COOLDOWN_US {
                    return None;
                }
            }
            // 差得不多就不动：免得为了几个百分点反复改写
            let gap = u64::from(self.active_bps.saturating_sub(desired_bps));
            let min_step = (u64::from(self.active_bps) * 10 / 100).max(1);
            if gap < min_step {
                return None;
            }
            let step = (gap * 25 / 100).max(min_step);
            self.active_bps = self
                .active_bps
                .saturating_sub(u32::try_from(step).unwrap_or(u32::MAX))
                .max(desired_bps);
            self.last_decay_ts_us = Some(frame_ts_us);
            Some(self.active_bps)
        }

        /// 上限要变了：先算出新上限下当前目标该是多少、要不要改写编码器。
        /// 新上限低于当前目标 → 立刻压到新上限；没在衰减中（当前目标就是上限）→ 跟着新上限走；
        /// 正在衰减中、新上限又不低于当前目标 → 当前目标不动，等下次大变动再抬（不向上暴冲）。
        fn plan_ceiling_change(&self, ceiling_bps: u32) -> (u32, bool) {
            let ceiling_bps = ceiling_bps.max(1);
            let next_active =
                if ceiling_bps < self.active_bps || self.active_bps == self.ceiling_bps {
                    ceiling_bps
                } else {
                    self.active_bps
                };
            (next_active, next_active != self.active_bps)
        }

        /// 改写成功（或本来不用改写）之后记下新上限和当前目标。
        fn commit_ceiling_change(&mut self, ceiling_bps: u32, next_active_bps: u32) {
            let ceiling_bps = ceiling_bps.max(1);
            let clamped = next_active_bps.clamp(1, ceiling_bps);
            if clamped != self.active_bps {
                self.clear_streak();
                self.last_decay_ts_us = None;
            }
            self.ceiling_bps = ceiling_bps;
            self.active_bps = clamped;
        }
    }

    #[test]
    fn adaptive_rate_holds_the_ceiling_without_dirty_info() {
        let mut ctrl =
            ContentAdaptiveRate::new(Codec::Hevc, Resolution::new(2464, 1600), 14_000_000);
        assert_eq!(ctrl.active_bps, 14_000_000);
        // 不知道脏区：按满载算，目标就是上限，不用改写编码器
        assert_eq!(ctrl.on_frame(None, 1_000, false), None);
        // 关键帧：回到上限（已经在上限，同样不用改写）
        assert_eq!(ctrl.on_frame(None, 2_000, true), None);
        assert_eq!(ctrl.active_bps, 14_000_000);
    }

    #[test]
    fn adaptive_rate_decays_smoothly_on_small_dirty_and_snaps_back() {
        let mut ctrl =
            ContentAdaptiveRate::new(Codec::Hevc, Resolution::new(2464, 1600), 14_000_000);
        let small = Some(rc_types::Rect::new(0, 0, 360, 240)); // 约 2% 画面
        let mut ts = 500_000u32;
        // 前 600 ms：再小的变动也不降
        for _ in 0..30 {
            ts += 16_667;
            assert_eq!(ctrl.on_frame(small, ts, false), None);
        }
        assert_eq!(ctrl.active_bps, 14_000_000);
        // 之后每过 500 ms 冷却降一步：只向下、不低于目标（上限 × 0.25 = 3.5 Mbps），
        // 最后一步差得不多就停，所以落点略高于目标
        let mut last = ctrl.active_bps;
        let mut steps = 0usize;
        for _ in 0..360 {
            ts += 16_667;
            if let Some(bps) = ctrl.on_frame(small, ts, false) {
                assert!(
                    bps < last && bps >= 3_500_000,
                    "第 {steps} 步：{last} → {bps}"
                );
                last = bps;
                steps += 1;
            }
        }
        assert!((3_500_000..=3_700_000).contains(&last), "降到位：{last}");
        assert!(
            (8..=12).contains(&steps),
            "600 ms 保持 + 500 ms 冷却，6 秒里降了 {steps} 步"
        );
        // 大变动：一帧之内回到上限；已经在上限了再来关键帧，不用再改写
        let big = Some(rc_types::Rect::new(0, 0, 1200, 740)); // 约 22%
        ts += 16_667;
        assert_eq!(ctrl.on_frame(big, ts, false), Some(14_000_000));
        assert_eq!(ctrl.on_frame(big, ts + 16_667, true), None);
        // 衰减中的关键帧：同样一帧之内回到上限
        let mut idr =
            ContentAdaptiveRate::new(Codec::Hevc, Resolution::new(2464, 1600), 14_000_000);
        for _ in 0..60 {
            ts += 200_000;
            let _ = idr.on_frame(small, ts, false);
        }
        assert!(idr.active_bps < 5_000_000, "先衰减下去：{}", idr.active_bps);
        assert_eq!(idr.on_frame(small, ts + 16_667, true), Some(14_000_000));
    }

    #[test]
    fn adaptive_rate_goes_lower_on_sparse_updates_and_respects_the_text_floor() {
        // 1080p H.264 的清晰度底线：每像素 1 比特每秒 ≈ 2.07 Mbps
        let mut ctrl =
            ContentAdaptiveRate::new(Codec::H264, Resolution::new(1920, 1080), 14_000_000);
        assert_eq!(ctrl.text_floor_bps, 2_073_600);
        let cursor = Some(rc_types::Rect::new(1400, 600, 2, 16));
        let mut ts = 1_000u32;
        // 60 fps 的光标闪（帧间隔 16.7 ms，不算稀疏）：目标 = 上限 × 0.25 = 3.5 Mbps
        for _ in 0..420 {
            ts += 16_667;
            let _ = ctrl.on_frame(cursor, ts, false);
        }
        assert!(
            (3_500_000..=3_700_000).contains(&ctrl.active_bps),
            "{}",
            ctrl.active_bps
        );
        // 稀疏（每 200 ms 一帧）：目标 = 上限 × 0.20 = 2.8 Mbps
        let mut sparse =
            ContentAdaptiveRate::new(Codec::H264, Resolution::new(1920, 1080), 14_000_000);
        for _ in 0..60 {
            ts += 200_000;
            let _ = sparse.on_frame(cursor, ts, false);
        }
        assert!(
            (2_800_000..=2_900_000).contains(&sparse.active_bps),
            "{}",
            sparse.active_bps
        );
        // 清晰度底线：4K H.264 钳在经验上限 3.8 Mbps；HEVC 每像素 0.65 比特；小画面不低于下限
        assert_eq!(text_floor_bps(Codec::H264, 3840 * 2160), 3_800_000);
        assert_eq!(text_floor_bps(Codec::Hevc, 1920 * 1080), 1_347_840);
        assert_eq!(text_floor_bps(Codec::H264, 320 * 240), 1_200_000);
    }

    #[test]
    fn adaptive_rate_ceiling_change_never_jumps_up_while_decayed() {
        let cursor = Some(rc_types::Rect::new(0, 0, 2, 16));
        let mut ctrl =
            ContentAdaptiveRate::new(Codec::Hevc, Resolution::new(2464, 1600), 14_000_000);
        let mut ts = 0u32;
        for _ in 0..60 {
            ts += 200_000;
            let _ = ctrl.on_frame(cursor, ts, false);
        }
        let decayed = ctrl.active_bps;
        assert!(decayed < 5_000_000, "先衰减下去：{decayed}");
        // 衰减中上限降到 10.5 Mbps（仍不低于当前目标）：不向上暴冲，也不用改写编码器
        assert_eq!(ctrl.plan_ceiling_change(10_500_000), (decayed, false));
        ctrl.commit_ceiling_change(10_500_000, decayed);
        assert_eq!(ctrl.active_bps, decayed);
        // 大变动：回到新上限
        let big = Some(rc_types::Rect::new(0, 0, 2000, 1400));
        assert_eq!(ctrl.on_frame(big, ts + 16_667, false), Some(10_500_000));
        // 上限降到比当前目标还低：立刻压到新上限
        let mut low =
            ContentAdaptiveRate::new(Codec::Hevc, Resolution::new(2464, 1600), 14_000_000);
        assert_eq!(low.plan_ceiling_change(1_500_000), (1_500_000, true));
        low.commit_ceiling_change(1_500_000, 1_500_000);
        assert_eq!(low.active_bps, 1_500_000);
        // 上限低于清晰度底线时，目标就是上限，不再往下衰减
        for _ in 0..60 {
            ts += 200_000;
            let _ = low.on_frame(cursor, ts, false);
        }
        assert_eq!(low.active_bps, 1_500_000);
        // 时间戳回绕（上一帧接近 u32::MAX、这一帧从 0 附近重新开始）差值仍按回绕算
        let mut wrap =
            ContentAdaptiveRate::new(Codec::H264, Resolution::new(1920, 1080), 14_000_000);
        let _ = wrap.on_frame(cursor, u32::MAX - 100_000, false);
        assert_eq!(wrap.on_frame(cursor, 100_000, false), None);
        assert_eq!(wrap.last_frame_ts_us, Some(100_000));
    }

    /// 读 24 位 BMP（GDI+ 写出来的那种）：返回（宽，高，自上而下的 BGR 像素）。
    fn load_bmp24(path: &std::path::Path) -> Option<(usize, usize, Vec<u8>)> {
        let bytes = std::fs::read(path).ok()?;
        if bytes.len() < 54 || bytes[0] != b'B' || bytes[1] != b'M' {
            return None;
        }
        let offset = u32::from_le_bytes(bytes.get(10..14)?.try_into().ok()?) as usize;
        let width = i32::from_le_bytes(bytes.get(18..22)?.try_into().ok()?);
        let height = i32::from_le_bytes(bytes.get(22..26)?.try_into().ok()?);
        let bpp = u16::from_le_bytes(bytes.get(28..30)?.try_into().ok()?);
        if width <= 0 || bpp != 24 {
            return None;
        }
        let (width, height_abs) = (width as usize, height.unsigned_abs() as usize);
        let stride = (width * 3 + 3) & !3;
        let end = offset.checked_add(stride.checked_mul(height_abs)?)?;
        if bytes.len() < end {
            return None;
        }
        let mut bgr = vec![0u8; width * height_abs * 3];
        for row in 0..height_abs {
            // 高度为正是自下而上存储
            let source_row = if height > 0 {
                height_abs - 1 - row
            } else {
                row
            };
            let at = offset + source_row * stride;
            bgr[row * width * 3..(row + 1) * width * 3].copy_from_slice(&bytes[at..at + width * 3]);
        }
        Some((width, height_abs, bgr))
    }

    /// BT.709 有限范围的亮度：和被控端采集把 BGRA 转 NV12 时同一种折算。
    fn bt709_luma(bgr: &[u8]) -> u8 {
        let (blue, green, red) = (f64::from(bgr[0]), f64::from(bgr[1]), f64::from(bgr[2]));
        let y = 16.0 + (0.2126 * red + 0.7152 * green + 0.0722 * blue) * 219.0 / 255.0;
        y.round().clamp(0.0, 255.0) as u8
    }

    /// 像真实桌面的测试画面（由 `gen.ps1` 用系统字体渲染）：一张 1920×1080 的桌面
    /// （白底文档窗口 + 深色代码编辑器 + 任务栏）和一张「字符表」——编辑器里要「打」出来的
    /// 116 个字符，每个字符在自己的格子里，和编辑器同一套等宽网格、同一种颜色，
    /// 所以把格子贴到编辑器的空行上，和真在那里敲出这个字符是一模一样的像素。
    struct RealContent {
        width: usize,
        height: usize,
        /// 桌面的亮度平面。
        base: Vec<u8>,
        /// 字符表的亮度：第 `i` 个字符占 `[i * cw, (i + 1) * cw) × [0, ch)`。
        atlas: Vec<u8>,
        /// 字符格宽、高，编辑器的行高。
        cw: usize,
        ch: usize,
        lh: usize,
        /// 编辑器文字区左上角。
        x0: usize,
        y0: usize,
        /// 一行多少格、从第几行起空几行（打字的位置）。
        cols: usize,
        blank_from: usize,
        /// 字符表里有几个字符。
        n: usize,
    }

    /// 真实桌面画面放在哪：环境变量 `RC_TEST_CONTENT` 指定的目录，默认是临时目录下的
    /// `rc-encode-mf-content`。里面没有就先生成一次。
    fn real_content_dir() -> std::path::PathBuf {
        let dir = std::env::var_os("RC_TEST_CONTENT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("rc-encode-mf-content"));
        if !dir.join("meta.txt").is_file() {
            generate_real_content(&dir);
        }
        dir
    }

    /// 跑 `tests/content/gen_desktop.ps1` 生成测试画面（PowerShell + 系统字体，不开窗口）。
    fn generate_real_content(dir: &std::path::Path) {
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("content");
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(fixtures.join("gen_desktop.ps1"))
            .arg("-OutDir")
            .arg(dir)
            .arg("-SampleDir")
            .arg(&fixtures)
            .output()
            .expect("起不了 powershell：测试画面靠它用系统字体渲染");
        assert!(
            output.status.success(),
            "gen_desktop.ps1 失败：{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn real_content() -> &'static RealContent {
        static CONTENT: super::OnceLock<RealContent> = super::OnceLock::new();
        CONTENT.get_or_init(|| {
            let dir = real_content_dir();
            let meta: Vec<usize> = std::fs::read_to_string(dir.join("meta.txt"))
                .expect("找不到测试画面：先用 gen.ps1 生成（见 real_content 的文档）")
                .split_whitespace()
                .map(|value| value.parse().expect("meta.txt 里的数"))
                .collect();
            let [cw, ch, lh, x0, y0, cols, blank_from, _blank_lines, n] = meta[..] else {
                panic!("meta.txt 应该是 9 个数：{meta:?}");
            };
            let (width, height, bgr) = load_bmp24(&dir.join("desktop.bmp")).expect("desktop.bmp");
            let base: Vec<u8> = bgr
                .as_chunks::<3>()
                .0
                .iter()
                .map(|px| bt709_luma(px))
                .collect();
            let (atlas_width, atlas_height, atlas_bgr) =
                load_bmp24(&dir.join("atlas.bmp")).expect("atlas.bmp");
            assert_eq!(
                (atlas_width, atlas_height),
                (n * cw, ch),
                "字符表的尺寸和 meta.txt 对不上"
            );
            let mut atlas = vec![0u8; n * cw * ch];
            for index in 0..n {
                for row in 0..ch {
                    for col in 0..cw {
                        let at = (row * atlas_width + index * cw + col) * 3;
                        atlas[index * cw * ch + row * cw + col] =
                            bt709_luma(&atlas_bgr[at..at + 3]);
                    }
                }
            }
            RealContent {
                width,
                height,
                base,
                atlas,
                cw,
                ch,
                lh,
                x0,
                y0,
                cols,
                blank_from,
                n,
            }
        })
    }

    impl RealContent {
        /// 桌面这一帧（NV12，色度取中性）。
        fn frame(&self) -> Vec<u8> {
            let plane = self.width * self.height;
            let mut pixels = vec![0x80u8; plane * 3 / 2];
            pixels[..plane].copy_from_slice(&self.base);
            pixels
        }

        /// 第 `index` 个字符该落在的格子。
        fn cell(&self, index: usize) -> rc_types::Rect {
            let (line, col) = (index / self.cols, index % self.cols);
            rc_types::Rect::new(
                u32::try_from(self.x0 + col * self.cw).unwrap(),
                u32::try_from(self.y0 + (self.blank_from + line) * self.lh).unwrap(),
                u32::try_from(self.cw).unwrap(),
                u32::try_from(self.ch).unwrap(),
            )
        }

        /// 往编辑器的空行上「敲」第 `index` 个字符，返回它的格子。
        fn type_glyph(&self, pixels: &mut [u8], index: usize) -> rc_types::Rect {
            let cell = self.cell(index);
            for row in 0..self.ch {
                let source = index * self.cw + row * self.n * self.cw;
                let at = (cell.y as usize + row) * self.width + cell.x as usize;
                pixels[at..at + self.cw].copy_from_slice(&self.atlas[source..source + self.cw]);
            }
            cell
        }

        /// 前 `count` 个敲出来的字符合起来占的矩形。
        fn typed_rect(&self, from: usize, count: usize) -> rc_types::Rect {
            let first = self.cell(from);
            let last = self.cell(from + count - 1);
            rc_types::Rect::new(
                first.x,
                first.y,
                last.x + last.width - first.x,
                last.y + last.height - first.y,
            )
        }

        /// 编辑器的文字区（滚动时变动的范围）。
        fn code_rect(&self) -> rc_types::Rect {
            let lines = 34;
            rc_types::Rect::new(
                u32::try_from(self.x0).unwrap(),
                u32::try_from(self.y0).unwrap(),
                u32::try_from(self.cols * self.cw).unwrap(),
                u32::try_from(lines * self.lh).unwrap(),
            )
        }

        /// 编辑器往上滚 `lines` 行（滚出去的行补回底色）。
        fn scroll(&self, pixels: &mut [u8], lines: usize) {
            let rect = self.code_rect();
            let (x, width) = (rect.x as usize, rect.width as usize);
            let (top, bottom) = (rect.y as usize, (rect.y + rect.height) as usize);
            let shift = lines * self.lh;
            for row in top..bottom - shift {
                let at = row * self.width + x;
                pixels.copy_within(at + shift * self.width..at + shift * self.width + width, at);
            }
            self.restore_rows(pixels, top, top + shift);
        }

        /// 把编辑器文字区的第 `[from, to)` 行恢复成桌面原来的样子（滚动测试滚到头了重来）。
        fn restore_code(&self, pixels: &mut [u8]) {
            let rect = self.code_rect();
            self.restore_rows(pixels, rect.y as usize, (rect.y + rect.height) as usize);
        }

        fn restore_rows(&self, pixels: &mut [u8], from: usize, to: usize) {
            let rect = self.code_rect();
            let (x, width) = (rect.x as usize, rect.width as usize);
            for row in from..to {
                let at = row * self.width + x;
                pixels[at..at + width].copy_from_slice(&self.base[at..at + width]);
            }
        }

        /// 光标闪的那一小块（敲完字之后光标待的地方）。
        fn cursor_rect(&self) -> rc_types::Rect {
            let line = self.blank_from + self.n.div_ceil(self.cols);
            rc_types::Rect::new(
                u32::try_from(self.x0 + 1).unwrap(),
                u32::try_from(self.y0 + line * self.lh + 2).unwrap(),
                2,
                16,
            )
        }
    }

    /// 一块区域内的峰值信噪比（dB）。
    fn psnr_rect(source: &[u8], decoded: &[u8], width: usize, rect: rc_types::Rect) -> f64 {
        let (x, y, w, h) = (
            rect.x as usize,
            rect.y as usize,
            rect.width as usize,
            rect.height as usize,
        );
        let mut sum = 0u64;
        for row in y..y + h {
            for col in x..x + w {
                let d =
                    i32::from(source[row * width + col]) - i32::from(decoded[row * width + col]);
                sum += u64::try_from(d * d).unwrap_or(u64::MAX);
            }
        }
        let mse = sum as f64 / (w * h) as f64;
        if mse == 0.0 {
            f64::INFINITY
        } else {
            10.0 * (255.0 * 255.0 / mse).log10()
        }
    }

    /// 跑一个轻载场景，返回一行结果：码率、最大帧、按场景量出来的清晰度。
    ///
    /// `variant` 决定编码器怎么建、码率怎么控（见 [`LightLoadVariant`]）。
    #[allow(clippy::too_many_arguments)]
    fn light_load_run(
        codec: Codec,
        mft: &str,
        plan: super::BurstPlan,
        bitrate: u32,
        variant: LightLoadVariant,
        scenario: &'static str,
        frames: usize,
        step_us: u32,
    ) -> String {
        use super::*;
        use rc_decode::Decoder as _;
        let content = real_content();
        let width = u32::try_from(content.width).unwrap();
        let height = u32::try_from(content.height).unwrap();
        let shared = SharedDevice::get().expect("D3D11");
        let source = shared.create_nv12_texture(width, height).unwrap();
        let resource: ID3D11Resource = source.clone().cast().unwrap();
        upload_nv12(&shared, &resource, width, height, &content.frame());
        let mut pixels = content.frame();
        let config = EncoderConfig {
            codec,
            resolution: Resolution::new(width, height),
            fps: 60,
            bitrate_bps: bitrate,
            ..EncoderConfig::default()
        };
        LIGHT_LOAD_PEAK_VBR.with(|cell| {
            cell.set(matches!(variant, LightLoadVariant::PeakVbr135).then_some(1_350))
        });
        let mut encoder = {
            let _setup = rc_win32core::mf::lock_transform_setup();
            MfEncoder::with_selection_locked(
                config,
                Selection::Named(mft),
                Some(plan),
                SharedDevice::get().ok(),
            )
        }
        .expect("建编码器");
        LIGHT_LOAD_PEAK_VBR.with(|cell| cell.set(None));
        let mut adaptive = matches!(variant, LightLoadVariant::Adaptive)
            .then(|| ContentAdaptiveRate::new(codec, config.resolution, bitrate));
        let mut decoder = rc_decode_mf::new_decoder(rc_decode_mf::MfDecoderConfig {
            codec,
            frame_size: Resolution::new(width, height),
            ..Default::default()
        })
        .expect("解码器");
        let mut frame = CapturedFrame {
            texture: rc_capture::FrameTexture::D3D11(Interface::as_raw(&source)),
            timestamp: Timestamp(1),
            dirty: None,
            seq: rc_types::CaptureSeq(1),
            is_repeat: false,
            resource_guard: None,
        };
        let deadline =
            |frame: &CapturedFrame| Timestamp(frame.timestamp.0.saturating_add(PROBE_BUDGET_US));
        let mut decoded_luma = content.base.clone();
        let (first, _) = encoder
            .encode_frame(&frame, true, deadline(&frame))
            .expect("首帧");
        decoder
            .decode(&first.data, FrameKind::Idr, Timestamp(1))
            .expect("解首帧");
        let (mut total, mut max) = (0usize, 0usize);
        let typed = frames.min(content.n);
        for index in 0..frames {
            frame.timestamp = Timestamp(1 + (index as u32 + 1) * step_us);
            frame.dirty = match scenario {
                "光标闪" => {
                    let rect = content.cursor_rect();
                    let value = if index % 2 == 0 { 0xD4 } else { 0x1E };
                    for row in rect.y as usize..(rect.y + rect.height) as usize {
                        pixels[row * content.width + rect.x as usize
                            ..row * content.width + (rect.x + rect.width) as usize]
                            .fill(value);
                    }
                    Some(rect)
                }
                "滚动" => {
                    // 每滚 10 次（30 行）文字就滚到头了，把窗口恢复原样接着滚
                    if index > 0 && index % 10 == 0 {
                        content.restore_code(&mut pixels);
                    } else {
                        content.scroll(&mut pixels, 3);
                    }
                    Some(content.code_rect())
                }
                "满屏噪声" => {
                    let noise = &noise_frames()[index % noise_frames().len()];
                    let plane = content.width * content.height;
                    pixels[..plane].copy_from_slice(&noise[..plane]);
                    None
                }
                _ => (index < typed).then(|| content.type_glyph(&mut pixels, index)),
            };
            // macOS 式的内容自适应码率：编码前按这一帧的脏区决定目标码率要不要动
            if let Some(controller) = adaptive.as_mut() {
                if let Some(target_bps) = controller.on_frame(frame.dirty, frame.timestamp.0, false)
                {
                    encoder.set_mean_bitrate_for_test(target_bps);
                }
            }
            upload_nv12(&shared, &resource, width, height, &pixels);
            let (encoded, _) = encoder
                .encode_frame(&frame, false, deadline(&frame))
                .expect("编码");
            total += encoded.data.len();
            max = max.max(encoded.data.len());
            if let Ok(rc_decode::DecodeOutput::Frame(out)) =
                decoder.decode(&encoded.data, FrameKind::P, Timestamp(0))
            {
                if let rc_capture::FrameTexture::D3D11(raw) = out.texture {
                    decoded_luma = unsafe { luma_of(&shared, raw, width, height) };
                }
            }
        }
        let seconds = frames as f64 * f64::from(step_us) / 1e6;
        let mut detail = format!("最大帧 {:>4} KiB", max / 1024);
        if let Some(controller) = &adaptive {
            detail.push_str(&format!("（目标码率停在 {} bps）", controller.active_bps));
        }
        let w = content.width;
        if scenario.starts_with("打字") {
            let (early, late) = (
                content.typed_rect(0, 40),
                content.typed_rect(typed - 40, 40),
            );
            detail.push_str(&format!(
                " | 敲出来的字的 PSNR：前 40 个 {:>5.1} dB，后 40 个 {:>5.1} dB",
                psnr_rect(&pixels, &decoded_luma, w, early),
                psnr_rect(&pixels, &decoded_luma, w, late)
            ));
        } else if scenario == "滚动" {
            detail.push_str(&format!(
                " | 代码文字区 PSNR {:>5.1} dB",
                psnr_rect(&pixels, &decoded_luma, w, content.code_rect())
            ));
        } else if scenario == "光标闪" {
            detail.push_str(&format!(
                " | 编辑器静止文字 PSNR {:>5.1} dB",
                psnr_rect(&pixels, &decoded_luma, w, content.code_rect())
            ));
        }
        format!(
            "{:>5.2} Mbps | {}",
            total as f64 * 8.0 / seconds / 1e6,
            detail
        )
    }

    /// 轻载实验的三个变体。
    #[derive(Debug, Clone, Copy)]
    enum LightLoadVariant {
        /// 现状：CBR + 探测出来的 VBV。
        Current,
        /// macOS 式的内容自适应码率（脏区小的时候把目标码率降下去）。
        Adaptive,
        /// 峰值受限 VBR，峰值 = 目标 × 1.35（core 在 issue #5 的清单里建议的值）。
        PeakVbr135,
    }

    impl LightLoadVariant {
        fn label(self) -> &'static str {
            match self {
                Self::Current => "现状 CBR",
                Self::Adaptive => "macOS 式衰减",
                Self::PeakVbr135 => "峰值 1.35×",
            }
        }
    }

    /// 轻载场景表：（名字，帧数，帧间隔微秒）。
    const LIGHT_LOAD_SCENARIOS: [(&str, usize, u32); 5] = [
        ("光标闪", 240, 16_667),
        ("打字 60 字/秒", 116, 16_667),
        ("打字 5 字/秒", 116, 200_000),
        ("滚动", 60, 500_000),
        ("满屏噪声", 60, 16_667),
    ];

    /// 给实验找一台硬件编码器和它的突发上限方案（按 1080p / 14 Mbps 探测）。
    fn hardware_encoder(codec: Codec) -> (String, super::BurstPlan) {
        let probe = super::probe_encoder(
            EncoderConfig {
                codec,
                resolution: Resolution::new(1920, 1080),
                fps: 60,
                bitrate_bps: 14_000_000,
                ..EncoderConfig::default()
            },
            EncoderTier::Hardware,
        )
        .expect("硬件编码档");
        (probe.info.mft, probe.burst)
    }

    /// 实机：轻载码率的三种做法，在像真实桌面的画面上比一比（码率 + 解回来清不清楚）。
    ///
    /// **结论（2026-11-29，开发机 GTX 970，1080p）：两种新做法都不采纳，Windows 被控端保持
    /// 现状（CBR + 探测出来的 VBV）。**
    ///
    /// - 现状下轻载本来就不高：光标闪 2–4 Mbps、打字 0.2–3.4 Mbps、滚动 0.3 Mbps
    ///   （码率上限 14 Mbps；10 Mbps 时更低）。实网 UDP 直连轻载飙到 35 Mbps 的根因在 core 的
    ///   探测码率不认手动上限，core v0.2.14 已经修了，不在编码器。
    /// - **macOS 式衰减会伤文字**：只省零点几到 1.6 Mbps，MF 的硬件编码器是 CBR，调低目标
    ///   码率就是直接调低每帧的比特预算——慢速打字（每秒 5 字）时敲出来的字从 49 dB 掉到
    ///   33–36 dB，每秒 60 字也掉 3 dB，HEVC 连静止的文字都被带糊 6 dB。macOS 的 VideoToolbox
    ///   是质量驱动的 VBR，降码率不伤文字，所以它能这么做。
    /// - **峰值 1.35× 不比 CBR 紧**：轻载下和 CBR 几乎一样（省 3–12%，清晰度 ±1 dB），满屏噪声
    ///   时反而更松（H.264 在 14 Mbps 目标下 14.61 → 17.57 Mbps）。兜住突发和码率的是 VBV。
    ///
    /// 换别的显卡（Intel / AMD）可以重跑一遍：如果「现状」那一列轻载码率明显偏高、而
    /// 「macOS 式衰减」那一列清晰度几乎不掉，再考虑给那台编码器打开。
    /// `cargo test -p rc-encode-mf hardware_light_load -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn hardware_light_load() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_test_writer()
            .try_init();
        let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
            .expect("COM");
        real_content();
        for codec in [Codec::H264, Codec::Hevc] {
            let (mft, plan) = hardware_encoder(codec);
            eprintln!("{codec:?} {mft}：突发上限 {plan:?}");
            // 上限 14 Mbps（旧档）和 10 Mbps（core v0.2.14 给 1080p60 的自适应档）
            for bitrate in [14_000_000u32, 10_000_000] {
                for (scenario, frames, step_us) in LIGHT_LOAD_SCENARIOS {
                    let name: &'static str = scenario;
                    for variant in [
                        LightLoadVariant::Current,
                        LightLoadVariant::Adaptive,
                        LightLoadVariant::PeakVbr135,
                    ] {
                        let line = light_load_run(
                            codec, &mft, plan, bitrate, variant, name, frames, step_us,
                        );
                        eprintln!(
                            "  {:?} 上限 {:>2} Mbps {} {:<12} {line}",
                            codec,
                            bitrate / 1_000_000,
                            variant.label(),
                            name
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn overload_drop_error_is_non_fatal_for_compute_bwe() {
        let err = super::encoder_overload_drop("MF 编码入口繁忙");
        assert!(matches!(err, rc_types::Error::EncoderDroppedFrame { .. }));
        assert!(!err.is_fatal());
    }

    #[test]
    fn effective_encode_budget_enforces_floors() {
        assert_eq!(super::effective_encode_budget_us(15_000, false), 60_000);
        assert_eq!(super::effective_encode_budget_us(15_000, true), 200_000);
        assert_eq!(super::effective_encode_budget_us(80_000, false), 80_000);
        assert_eq!(super::effective_encode_budget_us(80_000, true), 200_000);
        assert_eq!(super::effective_encode_budget_us(300_000, true), 300_000);
    }

    #[test]
    fn mft_health_rejects_failed_resolutions_and_all_below_1080p() {
        let r4k = Resolution::new(3840, 2160);
        let r1440 = Resolution::new(2560, 1440);
        let r1080 = Resolution::new(1920, 1080);
        let r864 = Resolution::new(1408, 864);
        let r720 = Resolution::new(1280, 720);
        let px = super::resolution_pixels;

        // 场景一：4K 失败但 1080p 通过，只拒绝 4K，放行 1080p 与 720p
        let mut only_4k_failed = super::MftHealth::default();
        only_4k_failed.record_fail(px(r4k));
        only_4k_failed.record_pass(px(r1080));
        assert!(only_4k_failed.is_rejected(px(r4k)));
        assert!(!only_4k_failed.is_rejected(px(r1080)));
        assert!(!only_4k_failed.is_rejected(px(r720)));

        // 场景二：4K / 1440p / 1080p 全部失败，1080p 及以下全部拒绝
        let mut all_failed = super::MftHealth::default();
        all_failed.record_fail(px(r4k));
        all_failed.record_fail(px(r1440));
        all_failed.record_fail(px(r1080));
        assert!(all_failed.is_rejected(px(r4k)));
        assert!(all_failed.is_rejected(px(r1080)));
        assert!(all_failed.is_rejected(px(r864)));
        assert!(all_failed.is_rejected(px(r720)));

        // 场景三：1080p 先通过再测 4K 失败，1080p / 720p 仍通过，4K 被拒绝
        let mut pass_then_fail_4k = super::MftHealth::default();
        pass_then_fail_4k.record_pass(px(r1080));
        pass_then_fail_4k.record_fail(px(r4k));
        assert!(!pass_then_fail_4k.is_rejected(px(r1080)));
        assert!(!pass_then_fail_4k.is_rejected(px(r720)));
        assert!(pass_then_fail_4k.is_rejected(px(r4k)));
    }
}
