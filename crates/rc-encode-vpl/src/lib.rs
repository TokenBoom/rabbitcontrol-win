//! RabbitControl Windows 原生 Intel oneVPL / QuickSync 硬件编码器（2-deep 异步零拷贝）。
//!
//! - 动态加载系统目录 `libvpl.dll`（oneVPL 2.x dispatcher）或 Intel 驱动运行时
//!   `libmfx-gen.dll` / `libmfx64-gen.dll` / `libmfxhw64.dll`（`LOAD_LIBRARY_SEARCH_SYSTEM32`，零第三方 DLL 分发）；
//! - 精确对齐 Intel oneVPL 2.13 Windows x64 C ABI（[`abi`] 含全量尺寸与偏移断言）；
//! - 2-deep 异步流水线（[`engine`]）：`MFXVideoCORE_SyncOperation` 内核阻塞等待、零 1ms 轮询、
//!   D3D11 零拷贝外部 `mfxFrameAllocator`（热路径 `GetHDL` 无锁）、`LowPower=ON`（VDENC 固定功能硬件优先）、
//!   `MFXVideoENCODE_Reset` 零重建热改码率、`RepeatPPS=ON`、显式 BT.709 有限范围 `mfxExtVideoSignalInfo`、
//!   精确 `CropW/CropH`（规避 1088 绿边）；
//! - 平台无关核心状态机可在 macOS/Linux 上运行全量 Mock 并发与生命周期单测。

#![deny(missing_docs)]

pub mod abi;
pub mod adapter_match;
#[cfg(any(windows, test))]
mod desktop_brc;
pub mod engine;
#[cfg(target_os = "windows")]
pub mod win_backend;

pub use engine::{VplErr, VplProbeInfo};
#[cfg(target_os = "windows")]
pub use win_backend::{probe_vpl, VplEncoder};
