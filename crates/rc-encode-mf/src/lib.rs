//! RabbitControl Windows 视频编码器（Media Foundation），H.264 / HEVC / AV1 都编。
//!
//! 按本机实际有的 MFT 分档：硬件异步 MFT 在前（NVENC / Intel QSV / AMD 驱动带的那类），
//! 系统自带的软件同步 MFT 兜底。候选逐个**真正配起来**，第一个成功的留下——配不起来的
//! MFT 等于没有。
//!
//! - 输入 NV12：硬件走 D3D11 零拷贝，软件读回内存；
//! - 低延迟：`MF_LOW_LATENCY`、单参考帧、无 B 帧、按需 IDR；
//! - 突发上限：每台硬件编码器在能力探测时实测一遍 VBV 缓冲守不守（[`BurstPlan`]），
//!   守得住的会话里设上，core 的 Pacer 就不会被大帧挤爆；数值、量法、实测出来的规矩
//!   都在 [`encoder`] 模块的文档里；
//! - 样本时间戳是单调的 VFR PTS，帧间隔取自采集时间戳、钳在一个帧周期内；
//! - 闭合 GOP：建编码器时关掉 B 帧和开放 GOP，能力探测时再按码流核一遍（[`GopInspector`]），
//!   吐 B 片或前导图像的编码器不算可用；
//! - 吞吐上限按实测报：拿噪声帧的中位耗时折算 px/s，硬件档再和驱动自报、按 codec 的封顶
//!   取小——驱动不上报的显卡（开发机就是）照封顶报会虚报好几倍；
//! - 显卡上的编码会话跟着 MFT 的激活对象收回（`IMFActivate::ShutdownObject`），不漏；
//! - 能力探测：[`probe_encoder`] 真建编码器、真编几帧，[`EncoderTier`] 指定探哪一档。
//!
//! 实装见 [`encoder::MfEncoder`]。

#![deny(missing_docs)]

pub mod bitstream;
pub mod encoder;
pub mod probe;
pub mod reject_policy;

pub use bitstream::{GopInspector, GopSummary, Picture, RandomAccess, SliceCounts};
pub use encoder::{
    burst_plan, encode_test_stream, gop_summary, measured_throughput, pacer_byte_cap,
    probe_encoder, probe_encoder_on_device, probe_hardware_encoder_lightweight,
    probe_hardware_encoder_lightweight_on_device, vbv_buffer_bytes, BurstPlan, EncoderInfo,
    EncoderProbe, EncoderTier, MfEncoder,
};
pub use reject_policy::{
    clear_transient_mft_rejections, export_correctness_rejections, import_correctness_rejections,
    MftRejectKind, PersistedCorrectnessRejection,
};
