//! NVDEC 后端错误类型与 CUDA 返回码映射。

use std::fmt;

use crate::abi::*;

/// NVDEC ABI / 加载 / 探测错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NvdecError {
    /// 本机/该适配器/该编码不支持 NVDEC（含非 Windows、无 NVIDIA 驱动、LUID 不一致）。工厂应降级。
    Unsupported(String),
    /// 动态库加载或符号解析失败（驱动缺失或过旧）。
    Load(String),
    /// CUDA / cuvid 调用返回非 `CUDA_SUCCESS`。
    Cuda {
        /// 调用名。
        call: &'static str,
        /// 原始 `CUresult`。
        code: i32,
    },
    /// 其它（DXGI 枚举失败等）。
    Other(String),
}

impl fmt::Display for NvdecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(m) => write!(f, "NVDEC 不支持：{m}"),
            Self::Load(m) => write!(f, "NVDEC 加载失败：{m}"),
            Self::Cuda { call, code } => {
                write!(f, "{call} 失败：{} ({code})", cuda_result_name(*code))
            }
            Self::Other(m) => write!(f, "NVDEC 错误：{m}"),
        }
    }
}

impl std::error::Error for NvdecError {}

impl From<NvdecError> for rc_types::Error {
    fn from(e: NvdecError) -> Self {
        rc_types::Error::Decoder(e.to_string())
    }
}

/// 常见 `CUresult` 名称（诊断日志用，未知返回 `"CUDA_ERROR_?"`）。
pub const fn cuda_result_name(code: i32) -> &'static str {
    match code {
        CUDA_SUCCESS => "CUDA_SUCCESS",
        CUDA_ERROR_INVALID_VALUE => "CUDA_ERROR_INVALID_VALUE",
        CUDA_ERROR_OUT_OF_MEMORY => "CUDA_ERROR_OUT_OF_MEMORY",
        CUDA_ERROR_NOT_INITIALIZED => "CUDA_ERROR_NOT_INITIALIZED",
        CUDA_ERROR_NO_DEVICE => "CUDA_ERROR_NO_DEVICE",
        CUDA_ERROR_INVALID_DEVICE => "CUDA_ERROR_INVALID_DEVICE",
        CUDA_ERROR_INVALID_CONTEXT => "CUDA_ERROR_INVALID_CONTEXT",
        CUDA_ERROR_NOT_SUPPORTED => "CUDA_ERROR_NOT_SUPPORTED",
        CUDA_ERROR_UNKNOWN => "CUDA_ERROR_UNKNOWN",
        _ => "CUDA_ERROR_?",
    }
}

/// 把 `CUresult` 转成 `Result`：`CUDA_SUCCESS` → `Ok`，其余 → [`NvdecError::Cuda`]。
pub fn check(call: &'static str, code: CUresult) -> Result<(), NvdecError> {
    if code == CUDA_SUCCESS {
        Ok(())
    } else {
        Err(NvdecError::Cuda { call, code })
    }
}

/// “此适配器没有可用 CUDA 设备”类返回码 → [`NvdecError::Unsupported`]（工厂降级），其余保持 [`NvdecError::Cuda`]。
pub fn classify_device_error(call: &'static str, code: CUresult) -> NvdecError {
    match code {
        CUDA_ERROR_NO_DEVICE | CUDA_ERROR_INVALID_DEVICE | CUDA_ERROR_NOT_SUPPORTED => {
            NvdecError::Unsupported(format!(
                "{call} 返回 {}：该适配器无可用 CUDA 设备",
                cuda_result_name(code)
            ))
        }
        _ => NvdecError::Cuda { call, code },
    }
}

/// 该 `CUresult` 是否属于“设备/上下文/内存级”致命错误（上报 `Err` 由工厂重建），
/// 而非“这一包码流有问题”（回 `NeedKeyframe` 等下一个 IDR 即可）。
///
/// 致命：OOM(2)、未初始化(3)、无设备(100)、非法设备(101)、非法上下文(201)、
/// 700–720 段的设备侧异常（非法地址/启动失败/硬件栈错误等）、未知(999)。
pub const fn is_device_fatal(code: CUresult) -> bool {
    matches!(code, 2 | 3 | 100 | 101 | 201 | 700..=720 | 999)
}
