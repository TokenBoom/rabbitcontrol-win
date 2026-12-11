//! RabbitControl Windows 原生 AMD AMF（Advanced Media Framework）硬件编码器（2-deep 异步零拷贝）。
//!
//! - 动态加载系统目录 `amfrt64.dll`（`LOAD_LIBRARY_SEARCH_SYSTEM32`，零第三方 DLL 分发）；
//! - 精确对齐 AMD AMF 1.4.35 Windows x64 纯 C Vtable ABI（[`abi`] 含全量尺寸与偏移断言）；
//! - 2-deep 异步流水线（[`engine`]）：内核阻塞 `QueryTimeout` 等待（零 1ms 轮询）、
//!   D3D11 `CreateSurfaceFromDX11Native` 零拷贝、分编解码器精确 ULL/CBR/Preset 枚举、
//!   运行期 `SetProperty` 零重建热改码率/VBV、VBAQ/CAQ、显式 BT.709 有限范围颜色属性与每 IDR 头部重插；
//! - 平台无关核心状态机可在 macOS/Linux 上运行全量 Mock 并发与生命周期单测。

#![deny(missing_docs)]

pub mod abi;
pub mod engine;
#[cfg(target_os = "windows")]
pub mod win_backend;

pub use engine::{AmfErr, AmfProbeInfo};
#[cfg(target_os = "windows")]
pub use win_backend::{probe_amf, AmfEncoder};
