//! oneVPL 解码后端错误类型与 `mfxStatus` 分类。

use std::fmt;

use crate::abi_dec::*;

/// oneVPL 解码 ABI / 加载 / 探测错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VplDecError {
    /// 本机/该适配器/该编码不支持 oneVPL 硬解（含非 Windows、无 Intel 运行时、LUID 不一致、
    /// 过滤器设置失败）。工厂应降级，**不得**回落到软件实现。
    Unsupported(String),
    /// 动态库加载或符号解析失败（运行时缺失或过旧）。
    Load(String),
    /// oneVPL 调用返回非成功状态。
    Vpl {
        /// 调用名。
        call: &'static str,
        /// 原始 `mfxStatus`。
        status: i32,
    },
}

impl fmt::Display for VplDecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(m) => write!(f, "oneVPL 解码不支持：{m}"),
            Self::Load(m) => write!(f, "oneVPL 加载失败：{m}"),
            Self::Vpl { call, status } => {
                write!(f, "{call} 失败：{} ({status})", status_name(*status))
            }
        }
    }
}

impl std::error::Error for VplDecError {}

impl From<VplDecError> for rc_types::Error {
    fn from(e: VplDecError) -> Self {
        rc_types::Error::Decoder(e.to_string())
    }
}

impl VplDecError {
    /// 设备级致命错误（设备丢失/失败/GPU hang）：调用方必须丢弃会话并重建，而非重试。
    pub fn is_device_fatal(&self) -> bool {
        matches!(self, Self::Vpl { status, .. } if is_device_fatal_status(*status))
    }
}

/// `mfxStatus` 是否为设备级致命错误。
pub const fn is_device_fatal_status(status: mfxStatus) -> bool {
    matches!(
        status,
        MFX_ERR_DEVICE_LOST | MFX_ERR_DEVICE_FAILED | MFX_ERR_GPU_HANG
    )
}

/// `DecodeFrameAsync` 返回码的语义分类（供 D3b 的解码循环直接 `match`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeStatusClass {
    /// 成功（`MFX_ERR_NONE`，含已产出输出帧）。
    Ok,
    /// 需要更多码流（`MFX_ERR_MORE_DATA`）。
    NeedMoreData,
    /// 需要新的工作表面（`MFX_ERR_MORE_SURFACE`）。
    NeedMoreSurface,
    /// 序列参数变化，需要重新 `DecodeHeader`/`Reset`（`MFX_WRN_VIDEO_PARAM_CHANGED`）。
    ParamChanged,
    /// 需要重新分配表面（`MFX_ERR_REALLOC_SURFACE`）。
    ReallocSurface,
    /// 设备忙，稍后重试（`MFX_WRN_DEVICE_BUSY`；调用方用内核阻塞等待，不得空转）。
    DeviceBusy,
    /// 参数与当前解码器不兼容，需要重建（`MFX_ERR_INCOMPATIBLE_VIDEO_PARAM`）。
    Incompatible,
    /// 设备级致命错误。
    DeviceFatal,
    /// 其它警告（`> 0`，如 `MFX_WRN_IN_EXECUTION`）。
    OtherWarning,
    /// 其它错误（`< 0`）。
    OtherError,
}

/// 把 `mfxStatus` 归入 [`DecodeStatusClass`]。
pub const fn classify_decode_status(status: mfxStatus) -> DecodeStatusClass {
    match status {
        MFX_ERR_NONE => DecodeStatusClass::Ok,
        MFX_ERR_MORE_DATA => DecodeStatusClass::NeedMoreData,
        MFX_ERR_MORE_SURFACE => DecodeStatusClass::NeedMoreSurface,
        MFX_WRN_VIDEO_PARAM_CHANGED => DecodeStatusClass::ParamChanged,
        MFX_ERR_REALLOC_SURFACE => DecodeStatusClass::ReallocSurface,
        MFX_WRN_DEVICE_BUSY => DecodeStatusClass::DeviceBusy,
        MFX_ERR_INCOMPATIBLE_VIDEO_PARAM => DecodeStatusClass::Incompatible,
        MFX_ERR_DEVICE_LOST | MFX_ERR_DEVICE_FAILED | MFX_ERR_GPU_HANG => {
            DecodeStatusClass::DeviceFatal
        }
        s if s > 0 => DecodeStatusClass::OtherWarning,
        _ => DecodeStatusClass::OtherError,
    }
}

/// 常见 `mfxStatus` 名称（诊断日志用，未知返回 `"MFX_?"`）。
pub const fn status_name(status: mfxStatus) -> &'static str {
    match status {
        MFX_ERR_NONE => "MFX_ERR_NONE",
        MFX_ERR_UNKNOWN => "MFX_ERR_UNKNOWN",
        MFX_ERR_NULL_PTR => "MFX_ERR_NULL_PTR",
        MFX_ERR_UNSUPPORTED => "MFX_ERR_UNSUPPORTED",
        MFX_ERR_MEMORY_ALLOC => "MFX_ERR_MEMORY_ALLOC",
        MFX_ERR_NOT_ENOUGH_BUFFER => "MFX_ERR_NOT_ENOUGH_BUFFER",
        MFX_ERR_INVALID_HANDLE => "MFX_ERR_INVALID_HANDLE",
        MFX_ERR_LOCK_MEMORY => "MFX_ERR_LOCK_MEMORY",
        MFX_ERR_NOT_INITIALIZED => "MFX_ERR_NOT_INITIALIZED",
        MFX_ERR_NOT_FOUND => "MFX_ERR_NOT_FOUND",
        MFX_ERR_MORE_DATA => "MFX_ERR_MORE_DATA",
        MFX_ERR_MORE_SURFACE => "MFX_ERR_MORE_SURFACE",
        MFX_ERR_ABORTED => "MFX_ERR_ABORTED",
        MFX_ERR_DEVICE_LOST => "MFX_ERR_DEVICE_LOST",
        MFX_ERR_INCOMPATIBLE_VIDEO_PARAM => "MFX_ERR_INCOMPATIBLE_VIDEO_PARAM",
        MFX_ERR_INVALID_VIDEO_PARAM => "MFX_ERR_INVALID_VIDEO_PARAM",
        MFX_ERR_UNDEFINED_BEHAVIOR => "MFX_ERR_UNDEFINED_BEHAVIOR",
        MFX_ERR_DEVICE_FAILED => "MFX_ERR_DEVICE_FAILED",
        MFX_ERR_MORE_BITSTREAM => "MFX_ERR_MORE_BITSTREAM",
        MFX_ERR_GPU_HANG => "MFX_ERR_GPU_HANG",
        MFX_ERR_REALLOC_SURFACE => "MFX_ERR_REALLOC_SURFACE",
        MFX_ERR_RESOURCE_MAPPED => "MFX_ERR_RESOURCE_MAPPED",
        MFX_ERR_NOT_IMPLEMENTED => "MFX_ERR_NOT_IMPLEMENTED",
        MFX_ERR_MORE_EXTBUFFER => "MFX_ERR_MORE_EXTBUFFER",
        MFX_WRN_IN_EXECUTION => "MFX_WRN_IN_EXECUTION",
        MFX_WRN_DEVICE_BUSY => "MFX_WRN_DEVICE_BUSY",
        MFX_WRN_VIDEO_PARAM_CHANGED => "MFX_WRN_VIDEO_PARAM_CHANGED",
        MFX_WRN_PARTIAL_ACCELERATION => "MFX_WRN_PARTIAL_ACCELERATION",
        MFX_WRN_INCOMPATIBLE_VIDEO_PARAM => "MFX_WRN_INCOMPATIBLE_VIDEO_PARAM",
        MFX_WRN_VALUE_NOT_CHANGED => "MFX_WRN_VALUE_NOT_CHANGED",
        MFX_WRN_OUT_OF_RANGE => "MFX_WRN_OUT_OF_RANGE",
        MFX_WRN_FILTER_SKIPPED => "MFX_WRN_FILTER_SKIPPED",
        MFX_ERR_NONE_PARTIAL_OUTPUT => "MFX_ERR_NONE_PARTIAL_OUTPUT",
        MFX_WRN_ALLOC_TIMEOUT_EXPIRED => "MFX_WRN_ALLOC_TIMEOUT_EXPIRED",
        _ => "MFX_?",
    }
}

/// 把 `mfxStatus` 转成 `Result`：`>= 0`（成功或警告）→ `Ok(status)`，`< 0` → [`VplDecError::Vpl`]。
pub fn check(call: &'static str, status: mfxStatus) -> Result<mfxStatus, VplDecError> {
    if status >= MFX_ERR_NONE {
        Ok(status)
    } else {
        Err(VplDecError::Vpl { call, status })
    }
}
