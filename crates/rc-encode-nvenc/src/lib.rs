//! RabbitControl Windows 原生 NVIDIA NVENC 硬件编码器（2-deep 异步事件零拷贝）。
//!
//! - 动态加载系统目录 `nvEncodeAPI64.dll`（`LOAD_LIBRARY_SEARCH_SYSTEM32`，零第三方 DLL 分发）；
//! - 精确对齐 NVIDIA Video Codec SDK 12.1 Windows x64 ABI（[`abi`] 含全量编译期尺寸断言）；
//! - 2-deep 异步流水线（[`engine`]）：内核事件 `WaitForSingleObject` 唤醒、零 1ms 轮询、
//!   固定环纹理防 ABA 注册缓存、`NvEncReconfigureEncoder` 零重建热改码率/VBV、Spatial AQ、
//!   显式 BT.709 有限范围 VUI、每 IDR 重复内联参数集；
//! - 平台无关核心状态机可在 macOS/Linux 上运行全量 Mock 并发与生命周期单测。

#![deny(missing_docs)]

pub mod abi;
mod desktop_brc;
pub mod engine;
#[cfg(target_os = "windows")]
pub mod win_backend;

pub use engine::{NvencErr, NvencProbeInfo};
#[cfg(target_os = "windows")]
pub use win_backend::{probe_nvenc, probe_nvenc_with_device, NvencEncoder};
