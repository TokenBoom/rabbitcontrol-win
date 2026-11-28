//! RabbitControl Windows 视频编码器（Media Foundation），H.264 / HEVC / AV1 都编。
//!
//! 按本机实际有的 MFT 分档：硬件异步 MFT 在前（NVENC / Intel QSV / AMD 驱动带的那类），
//! 系统自带的软件同步 MFT 兜底。候选逐个**真正配起来**，第一个成功的留下——配不起来的
//! MFT 等于没有。
//!
//! - 输入 NV12：硬件走 D3D11 零拷贝，软件读回内存；
//! - 低延迟：`MF_LOW_LATENCY`、单参考帧、无 B 帧、按需 IDR；
//! - 显卡上的编码会话跟着 MFT 的激活对象收回（`IMFActivate::ShutdownObject`），不漏；
//! - 能力探测：[`probe_encoder`] 真建编码器、真编几帧，[`EncoderTier`] 指定探哪一档。
//!
//! 实装见 [`encoder::MfEncoder`]。

#![deny(missing_docs)]

pub mod encoder;
pub mod probe;

pub use encoder::{
    encode_test_stream, probe_encoder, EncoderInfo, EncoderProbe, EncoderTier, MfEncoder,
};
