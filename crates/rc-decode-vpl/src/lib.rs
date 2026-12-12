//! RabbitControl Windows 原生 Intel oneVPL / QuickSync 解码后端（D3a：ABI、动态加载与能力探测）。
//!
//! - [`abi_dec`]：解码侧 C ABI。公共类型复用 `rc_encode_vpl::abi`，新增解码分支
//!   （`mfxInfoMFX` 解码联合体、`mfxFrameSurfaceInterface`、实现描述前缀等）并带编译期尺寸/偏移断言；
//! - `loader`（仅 Windows）：System32 动态加载、函数表 `OnceLock` 只读共享、
//!   [`open_d3d11_session`]（按 LUID 选卡，校验过滤返回码与所选实现，**不回落软件**）；
//! - [`probe_vpl`]：用 `mfxDecoderDescription` + `MFXVideoDECODE_Query` 探测 H.264/HEVC/AV1 能力；
//! - [`is_available`]：非 Windows / 无运行时恒 `false`，不 panic。
//!
//! 本 crate **不实现 Decoder**（D3b）。unsafe 仅出现在 `abi_dec` / `probe` / `loader` 内（局部 `allow`）。

#![deny(unsafe_code)]

pub mod abi_dec;
mod error;
#[cfg(target_os = "windows")]
pub mod loader;
mod probe;

pub use error::{
    check, classify_decode_status, is_device_fatal_status, status_name, DecodeStatusClass,
    VplDecError,
};
#[cfg(target_os = "windows")]
pub use loader::{open_d3d11_session, VplSession};
pub use probe::{
    caps_from_impl_desc, codec_to_mfx, device_matches_luid, impl_is_hw_d3d11, luid_from_bytes,
    probe_vpl, VplCaps,
};

/// 本机是否存在可加载的 oneVPL 解码运行时（System32、符号齐全）。
/// 非 Windows 恒为 `false`；任何失败只返回 `false`（原因写 `tracing::debug`），不 panic。
/// 仅表示运行时可加载；具体适配器/编码支持请用 [`probe_vpl`]。
pub fn is_available() -> bool {
    #[cfg(target_os = "windows")]
    {
        match loader::runtime_loaded() {
            Ok(()) => true,
            Err(e) => {
                tracing::debug!("oneVPL 解码不可用：{e}");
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
