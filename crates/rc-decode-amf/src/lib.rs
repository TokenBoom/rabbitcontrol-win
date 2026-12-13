//! RabbitControl Windows 原生 AMD AMF 硬件解码后端（D4a：ABI、动态加载与能力探测）。
//!
//! - [`abi_dec`]：解码侧纯 C Vtable ABI 补充定义（复用 `rc_encode_amf::abi` 公共类型，新增解码组件 ID、
//!   属性宽串、枚举值、结果码、IID 及 `AMFSurface` / `AMFPlane` / `AMFCaps` / `AMFIOCaps` / `AMFComponent`
//!   完整槽位与编译期布局断言）；
//! - `loader`（仅 Windows）：`LoadLibraryExW(LOAD_LIBRARY_SEARCH_SYSTEM32)` 加载 `amfrt64.dll`、
//!   版本校验、`OnceLock` 无锁只读共享与 RAII 守卫；
//! - [`probe_amf_decode`] / [`eval_amf_caps`]：校验 AMD 适配器并通过 `AMFContext::InitDX11` 绑定共享设备，
//!   经 `AMFCaps` / `AMFIOCaps` 探测 H.264 / HEVC / AV1 的 NV12 + D3D11 硬件解码能力；
//! - [`is_available`]：非 Windows / 无运行时恒 `false`，不 panic。
//!
//! unsafe 仅局部出现在 `abi_dec` / `loader` / `probe` 中，并附带 `SAFETY` 说明。

#![deny(unsafe_code)]
#![deny(missing_docs)]

pub mod abi_dec;
mod error;
#[cfg(target_os = "windows")]
pub mod loader;
mod probe;

pub use error::{
    check, classify_decode_result, is_device_fatal_code, status_name, AmfDecError,
    DecodeResultClass,
};
pub use probe::{
    eval_amf_caps, is_amd_vendor, is_hw_accel, probe_amf_decode, AmfDecodeCaps, RawAmfOutputCaps,
    VENDOR_AMD_ID,
};

/// 本机是否存在可加载且版本满足要求（≥ 1.4.20）的 AMD AMF 运行时（System32 `amfrt64.dll`）。
///
/// 非 Windows 恒为 `false`；任何加载/版本失败均返回 `false`（原因写入 `tracing::debug`），不 panic。
/// 仅表示运行时可加载；具体适配器与编码器支持请使用 [`probe_amf_decode`]。
pub fn is_available() -> bool {
    #[cfg(target_os = "windows")]
    {
        match loader::runtime_loaded() {
            Ok(()) => true,
            Err(e) => {
                tracing::debug!("AMD AMF 解码不可用：{e}");
                false
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

#[cfg(test)]
#[path = "abi_dec_tests.rs"]
mod abi_dec_tests;
#[cfg(test)]
#[path = "error_tests.rs"]
mod error_tests;
#[cfg(test)]
#[path = "lib_tests.rs"]
mod lib_tests;
#[cfg(test)]
#[path = "probe_tests.rs"]
mod probe_tests;
