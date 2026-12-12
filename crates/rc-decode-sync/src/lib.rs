//! 同步解码后端“一进一出”契约的共享纯逻辑（NVDEC / oneVPL / AMF 等复用）。
//!
//! 不依赖任何 GPU / 平台 API，可在任意平台单测：
//! - [`output_queue`]：`SyncGate` 关键帧等待 / 丢弃计数、有界 `OutputQueue`、`Admit` / `Verdict`；
//! - [`diag`]：诊断日志限频判定（`log_due`）。

#![forbid(unsafe_code)]

pub mod diag;
pub mod output_queue;
