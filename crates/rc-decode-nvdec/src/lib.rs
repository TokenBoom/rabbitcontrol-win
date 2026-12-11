//! RabbitControl Windows 原生 NVIDIA NVDEC 解码后端（D2a：ABI、动态加载与能力探测）。
//!
//! 本阶段**不含 `Decoder` 实现**：
//! - [`abi`]：CUDA driver API 与 nvcuvid 的手写 `#[repr(C)]` 绑定（带编译期尺寸/偏移断言）；
//! - `loader`（仅 Windows）：`LoadLibraryExW`（System32）+ `GetProcAddress`，一次加载、`OnceLock` 只读共享；
//! - [`probe_nvdec`]：校验适配器 LUID 并用 `cuvidGetDecoderCaps` 探测 H.264/HEVC/AV1 能力；
//! - [`is_available`]：本机能否使用 NVDEC（非 Windows / 无 NVIDIA 驱动恒为 `false`，不 panic）。
//!
//! unsafe 仅出现在 `abi` / `loader` / `probe` 三个模块内（局部 `allow`），其余为安全 Rust。

#![deny(unsafe_code)]

pub mod abi;
mod codec;
mod error;
#[cfg(target_os = "windows")]
pub mod loader;
mod probe;

pub use codec::{caps_from_raw, caps_query, codec_to_cuvid, luid_from_bytes, NvdecCaps};
pub use error::{check, classify_device_error, cuda_result_name, NvdecError};
pub use probe::probe_nvdec;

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
