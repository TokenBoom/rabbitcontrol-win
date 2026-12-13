//! AMD AMF 解码后端错误类型与 `AMF_RESULT` 状态分类。

use std::fmt;

use crate::abi_dec::*;

/// AMD AMF 解码 ABI / 加载 / 探测错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmfDecError {
    /// 动态库加载、符号解析或运行时版本校验失败（`amfrt64.dll` 缺失/过旧等）。
    Load(String),
    /// 本机/该适配器/该编码不支持 AMD AMF 硬解（含非 Windows、非 AMD 适配器等）。
    Unsupported(String),
    /// AMF API 调用返回非 `AMF_OK` 结果码。
    Amf {
        /// 调用名。
        call: &'static str,
        /// 原始 `AMF_RESULT`。
        code: AMF_RESULT,
    },
}

impl fmt::Display for AmfDecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Load(m) => write!(f, "AMD AMF 加载失败：{m}"),
            Self::Unsupported(m) => write!(f, "AMD AMF 解码不支持：{m}"),
            Self::Amf { call, code } => {
                write!(f, "{call} 失败：{} ({code})", status_name(*code))
            }
        }
    }
}

impl std::error::Error for AmfDecError {}

impl From<AmfDecError> for rc_types::Error {
    fn from(e: AmfDecError) -> Self {
        rc_types::Error::Decoder(e.to_string())
    }
}

impl AmfDecError {
    /// 是否为设备级/资源级致命错误（设备丢失、DirectX 失败、显存耗尽、会话上限/拒绝访问）：
    /// 调用方必须上报由工厂重建或降级，不得在当前会话内无限重试。
    pub fn is_device_fatal(&self) -> bool {
        matches!(self, Self::Amf { code, .. } if is_device_fatal_code(*code))
    }
}

/// `AMF_RESULT` 是否属于设备/上下文级致命错误。
pub const fn is_device_fatal_code(code: AMF_RESULT) -> bool {
    matches!(
        code,
        AMF_NO_DEVICE | AMF_DIRECTX_FAILED | AMF_OUT_OF_MEMORY | AMF_ACCESS_DENIED
    )
}

/// `SubmitInput` / `QueryOutput` 常见返回码的语义分类（供 D4b 解码循环直接 `match`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeResultClass {
    /// 成功（`AMF_OK`）。
    Ok,
    /// `QueryOutput` 暂无输出或 `SubmitInput` 缓冲含多帧需继续提交（`AMF_REPEAT`）。
    Repeat,
    /// 输入队列已满（`AMF_INPUT_FULL`）。
    InputFull,
    /// 解码池无空闲表面（`AMF_DECODER_NO_FREE_SURFACES`）。
    NoFreeSurfaces,
    /// 需要更多输入数据（`AMF_NEED_MORE_INPUT`）。
    NeedMoreInput,
    /// 分辨率变化，须 Drain / Terminate / Init（`AMF_RESOLUTION_CHANGED`）。
    ResolutionChanged,
    /// 自适应分辨率变化，新 ROI 已更新（`AMF_RESOLUTION_UPDATED`）。
    ResolutionUpdated,
    /// 流结束（`AMF_EOF`）。
    Eof,
    /// 设备/显存/权限级致命错误。
    DeviceFatal,
    /// 其它错误码。
    OtherError,
}

/// 将 `AMF_RESULT` 归入 [`DecodeResultClass`]。
pub const fn classify_decode_result(code: AMF_RESULT) -> DecodeResultClass {
    match code {
        AMF_OK => DecodeResultClass::Ok,
        AMF_REPEAT => DecodeResultClass::Repeat,
        AMF_INPUT_FULL => DecodeResultClass::InputFull,
        AMF_DECODER_NO_FREE_SURFACES => DecodeResultClass::NoFreeSurfaces,
        AMF_NEED_MORE_INPUT => DecodeResultClass::NeedMoreInput,
        AMF_RESOLUTION_CHANGED => DecodeResultClass::ResolutionChanged,
        AMF_RESOLUTION_UPDATED => DecodeResultClass::ResolutionUpdated,
        AMF_EOF => DecodeResultClass::Eof,
        c if is_device_fatal_code(c) => DecodeResultClass::DeviceFatal,
        _ => DecodeResultClass::OtherError,
    }
}

/// 常见 `AMF_RESULT` 名称（诊断日志用，未知返回 `"AMF_?"`）。
pub const fn status_name(code: AMF_RESULT) -> &'static str {
    match code {
        AMF_OK => "AMF_OK",
        AMF_FAIL => "AMF_FAIL",
        AMF_UNEXPECTED => "AMF_UNEXPECTED",
        AMF_ACCESS_DENIED => "AMF_ACCESS_DENIED",
        AMF_INVALID_ARG => "AMF_INVALID_ARG",
        AMF_OUT_OF_RANGE => "AMF_OUT_OF_RANGE",
        AMF_OUT_OF_MEMORY => "AMF_OUT_OF_MEMORY",
        AMF_INVALID_POINTER => "AMF_INVALID_POINTER",
        AMF_NO_INTERFACE => "AMF_NO_INTERFACE",
        AMF_NOT_IMPLEMENTED => "AMF_NOT_IMPLEMENTED",
        AMF_NOT_SUPPORTED => "AMF_NOT_SUPPORTED",
        AMF_NOT_FOUND => "AMF_NOT_FOUND",
        AMF_ALREADY_INITIALIZED => "AMF_ALREADY_INITIALIZED",
        AMF_NOT_INITIALIZED => "AMF_NOT_INITIALIZED",
        AMF_INVALID_FORMAT => "AMF_INVALID_FORMAT",
        AMF_WRONG_STATE => "AMF_WRONG_STATE",
        AMF_FILE_NOT_OPEN => "AMF_FILE_NOT_OPEN",
        AMF_NO_DEVICE => "AMF_NO_DEVICE",
        AMF_DIRECTX_FAILED => "AMF_DIRECTX_FAILED",
        AMF_OPENCL_FAILED => "AMF_OPENCL_FAILED",
        AMF_EOF => "AMF_EOF",
        AMF_REPEAT => "AMF_REPEAT",
        AMF_INPUT_FULL => "AMF_INPUT_FULL",
        AMF_RESOLUTION_CHANGED => "AMF_RESOLUTION_CHANGED",
        AMF_RESOLUTION_UPDATED => "AMF_RESOLUTION_UPDATED",
        AMF_INVALID_DATA_TYPE => "AMF_INVALID_DATA_TYPE",
        AMF_INVALID_RESOLUTION => "AMF_INVALID_RESOLUTION",
        AMF_CODEC_NOT_SUPPORTED => "AMF_CODEC_NOT_SUPPORTED",
        AMF_SURFACE_FORMAT_NOT_SUPPORTED => "AMF_SURFACE_FORMAT_NOT_SUPPORTED",
        AMF_SURFACE_MUST_BE_SHARED => "AMF_SURFACE_MUST_BE_SHARED",
        AMF_DECODER_NOT_PRESENT => "AMF_DECODER_NOT_PRESENT",
        AMF_DECODER_SURFACE_ALLOCATION_FAILED => "AMF_DECODER_SURFACE_ALLOCATION_FAILED",
        AMF_DECODER_NO_FREE_SURFACES => "AMF_DECODER_NO_FREE_SURFACES",
        AMF_ENCODER_NOT_PRESENT => "AMF_ENCODER_NOT_PRESENT",
        AMF_NEED_MORE_INPUT => "AMF_NEED_MORE_INPUT",
        AMF_VULKAN_FAILED => "AMF_VULKAN_FAILED",
        _ => "AMF_?",
    }
}

/// 将 `AMF_RESULT` 转为 `Result`：`AMF_OK` → `Ok(())`，其余 → [`AmfDecError::Amf`]。
pub fn check(call: &'static str, code: AMF_RESULT) -> Result<(), AmfDecError> {
    if code == AMF_OK {
        Ok(())
    } else {
        Err(AmfDecError::Amf { call, code })
    }
}
