//! RabbitControl Windows 原生 Intel oneVPL / QuickSync 解码后端（D3a + D3b）。
//!
//! - [`abi_dec`]：解码侧 C ABI。公共类型复用 `rc_encode_vpl::abi`，新增解码分支
//!   （`mfxInfoMFX` 解码联合体、`mfxFrameSurfaceInterface`、实现描述前缀等）并带编译期尺寸/偏移断言；
//! - `loader`（仅 Windows）：System32 动态加载、函数表 `OnceLock` 只读共享、
//!   [`open_d3d11_session`] / [`open_d3d11_session_for_codec`]（按 LUID 选卡并按目标编码择优，**不回落软件**）；
//! - [`probe_vpl`]：用 `mfxDecoderDescription` + `MFXVideoDECODE_Query` 探测 H.264/HEVC/AV1 能力；
//! - [`diag`] / [`state_machine`]：平台无关纯逻辑（诊断计数、调参环境变量、解码循环有界状态机、可见尺寸计算）；
//! - `decoder` / `surface`（仅 Windows）：[`VplDecoder`] 实现同步 `rc_decode::Decoder`（默认原厂优先接入工厂，MF 兜底）；
//! - [`is_available`]：非 Windows / 无运行时恒 `false`，不 panic。
//!
//! unsafe 仅出现在 `abi_dec` / `probe` / `loader` / `surface` / `decoder` 内（局部 `allow`）。

#![deny(unsafe_code)]

pub mod abi_dec;
pub mod diag;
mod error;
#[cfg(target_os = "windows")]
pub mod loader;
mod probe;
pub mod state_machine;

#[cfg(target_os = "windows")]
mod decoder;
#[cfg(target_os = "windows")]
mod surface;

use rc_encode::Codec;
use rc_types::Resolution;

#[cfg(target_os = "windows")]
pub use decoder::VplDecoder;
pub use error::{
    check, classify_decode_status, is_device_fatal_status, status_name, DecodeStatusClass,
    VplDecError,
};
#[cfg(target_os = "windows")]
pub use loader::{
    open_d3d11_session, open_d3d11_session_for_adapter, open_d3d11_session_for_codec, VplSession,
};
pub use probe::{
    caps_from_impl_desc, classify_adapter_match, codec_to_mfx, device_matches_luid,
    impl_is_hw_d3d11, luid_from_bytes, parse_device_id_hex, probe_vpl, probe_vpl_on_adapter,
    select_impl_index, AdapterMatch, VplCaps, VENDOR_INTEL,
};

/// [`VplDecoder::new`] 的配置（跨平台可见，字段与 `NvdecConfig` 对齐）。
#[derive(Debug, Clone, Copy)]
pub struct VplDecoderConfig {
    /// 码流编解码器（H.264 / HEVC / AV1）。
    pub codec: Codec,
    /// 协商出的画面尺寸：仅用于对照 oneVPL 能力上限做早期拒绝；真实尺寸以码流序列头为准。
    pub frame_size: Resolution,
    /// 支持的最大分辨率（与 `rc-decode-mf` / `rc-decode-nvdec` 一致：保留字段，能力上限取自 `probe_vpl`）。
    pub max_resolution: Resolution,
}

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
