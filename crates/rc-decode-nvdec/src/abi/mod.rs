//! NVDEC 所需的 CUDA driver API 与 nvcuvid 手写 ABI（Windows x64）。
//!
//! 结构布局逐字段对照 FFmpeg `nv-codec-headers`（MIT）的 `dynlink_cuda.h` /
//! `dynlink_cuviddec.h` / `dynlink_nvcuvid.h`。要点：
//! - Windows 为 LLP64：头文件里的 `tcu_ulong`（`unsigned long`）= **32 位**；
//! - `CUDAAPI` = `__stdcall`，x64 上等同 `extern "system"`；
//! - 只含后续解码会用到的最小集；每个结构都有 `size_of`/`offset_of` 编译期断言
//!   （仅 64 位目标；推算依据写在各结构旁的注释里）。

#![allow(
    unsafe_code,
    non_snake_case,
    non_camel_case_types,
    clippy::upper_case_acronyms
)]

pub mod cuda;
pub mod cuviddec;
pub mod nvcuvid;
pub mod table;

pub use cuda::*;
pub use cuviddec::*;
pub use nvcuvid::*;
pub use table::*;
