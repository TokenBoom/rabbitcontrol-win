//! RabbitControl Windows 原生 NVIDIA NVDEC 解码后端（D2a：ABI、动态加载与能力探测）。
//!
//! D2a 部分：
//! - [`abi`]：CUDA driver API 与 nvcuvid 的手写 `#[repr(C)]` 绑定（带编译期尺寸/偏移断言）；
//! - `loader`（仅 Windows）：`LoadLibraryExW`（System32）+ `GetProcAddress`，一次加载、`OnceLock` 只读共享；
//! - [`probe_nvdec`]：校验适配器 LUID 并用 `cuvidGetDecoderCaps` 探测 H.264/HEVC/AV1 能力；
//! - [`is_available`]：本机能否使用 NVDEC（非 Windows / 无 NVIDIA 驱动恒为 `false`，不 panic）。
//!
//! D2b 增加 `decoder`（仅 Windows）：[`NvdecDecoder`] 实现 `rc_decode::Decoder`（同步后端，默认原厂优先接入工厂，MF 兜底），
//! 以及与平台无关的纯逻辑 `rc_decode_sync::output_queue`（一进一出状态机）与 [`interop`]（CUDA→D3D11 拷贝规划）。
//!
//! unsafe 仅出现在 `abi` / `loader` / `probe` / `decoder` / `callbacks` / `cuda_util` / `frame_copy` 模块内（局部 `allow`），其余为安全 Rust。

#![deny(unsafe_code)]

pub mod abi;
mod codec;
pub mod diag;
mod error;
pub mod interop;
pub mod keyed_handles;
#[cfg(target_os = "windows")]
pub mod loader;
mod probe;

#[cfg(target_os = "windows")]
mod callbacks;
#[cfg(target_os = "windows")]
mod cuda_util;
#[cfg(target_os = "windows")]
mod decoder;
#[cfg(target_os = "windows")]
mod frame_copy;

pub use codec::{caps_from_raw, caps_query, codec_to_cuvid, luid_from_bytes, NvdecCaps};
#[cfg(target_os = "windows")]
pub use decoder::NvdecDecoder;
pub use error::{check, classify_device_error, cuda_result_name, is_device_fatal, NvdecError};
pub use probe::probe_nvdec;

use rc_encode::Codec;
use rc_types::Resolution;

/// [`NvdecDecoder::new`] 的配置。
#[derive(Debug, Clone, Copy)]
pub struct NvdecConfig {
    /// 码流编解码器（H.264 / HEVC / AV1）。
    pub codec: Codec,
    /// 协商出的画面尺寸：仅用于对照 NVDEC 能力上限做早期拒绝；真实尺寸以码流序列头为准。
    pub frame_size: Resolution,
    /// 支持的最大分辨率（与 `rc-decode-mf` 一致：保留字段，当前不据此限制，能力上限取自 `cuvidGetDecoderCaps`）。
    pub max_resolution: Resolution,
}

/// 本机 NVDEC 是否可用：`nvcuda.dll` / `nvcuvid.dll` 可加载、符号齐全且 `cuInit(0)` 成功。
/// 非 Windows 恒为 `false`；任何失败都只返回 `false`（原因写 `tracing::debug`），不 panic。
pub fn is_available() -> bool {
    #[cfg(target_os = "windows")]
    {
        match loader::ready() {
            Ok(_) => true,
            Err(e) => {
                tracing::debug!("NVDEC 不可用：{e}");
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
#[path = "abi_tests.rs"]
mod abi_tests;
#[cfg(test)]
#[path = "lib_tests.rs"]
mod lib_tests;
