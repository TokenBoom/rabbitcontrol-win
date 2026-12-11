//! `nvcuda.dll` / `nvcuvid.dll` 动态加载（仅 Windows）。
//!
//! 只从 System32 加载（`LOAD_LIBRARY_SEARCH_SYSTEM32`，防 DLL 搜索劫持）；库在进程内常驻
//! （永不 `FreeLibrary`），函数表加载一次后只读共享（`OnceLock`，读取无锁）。

#![allow(unsafe_code)]

use std::ffi::{c_void, CStr};
use std::sync::OnceLock;

use windows::core::{PCSTR, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

use crate::abi::{CudaFns, CuvidFns, CUDA_SUCCESS};
use crate::error::{check, NvdecError};

/// 已加载的两个驱动库及其函数表。
pub struct NvdecLib {
    _cuda: HMODULE,
    _cuvid: HMODULE,
    /// CUDA driver API 函数表。
    pub cuda: CudaFns,
    /// nvcuvid 函数表。
    pub cuvid: CuvidFns,
}

// SAFETY: 两个 DLL 在进程内常驻不卸载，`HMODULE` 仅作保活句柄；函数表是只读的函数指针。
unsafe impl Send for NvdecLib {}
// SAFETY: 同上，加载后全部只读。
unsafe impl Sync for NvdecLib {}

static LIB: OnceLock<Result<NvdecLib, String>> = OnceLock::new();

fn load_module(name: &str) -> Result<HMODULE, String> {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` 以 NUL 结尾并在调用期间存活；仅搜索 System32。
    unsafe { LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
        .map_err(|e| format!("未找到系统驱动 {name}：{e}"))
}

fn proc_resolver(module: HMODULE) -> impl FnMut(&'static CStr) -> Option<*const c_void> {
    move |sym: &'static CStr| {
        // SAFETY: `module` 为有效且常驻的模块句柄；`sym` 是 NUL 结尾的静态 C 字符串。
        let p = unsafe { GetProcAddress(module, PCSTR(sym.as_ptr().cast())) };
        p.map(|f| f as *const c_void)
    }
}

fn load_all() -> Result<NvdecLib, String> {
    let cuda_mod = load_module("nvcuda.dll")?;
    let cuvid_mod = match load_module("nvcuvid.dll") {
        Ok(m) => m,
        Err(e) => {
            // SAFETY: `cuda_mod` 刚加载成功且尚无其它引用。
            unsafe {
                let _ = FreeLibrary(cuda_mod);
            }
            return Err(e);
        }
    };
    let cuda = CudaFns::resolve(proc_resolver(cuda_mod));
    let cuvid = CuvidFns::resolve(proc_resolver(cuvid_mod));
    match (cuda, cuvid) {
        (Ok(cuda), Ok(cuvid)) => Ok(NvdecLib {
            _cuda: cuda_mod,
            _cuvid: cuvid_mod,
            cuda,
            cuvid,
        }),
        (cuda, cuvid) => {
            let msg = [cuda.err(), cuvid.err()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("；");
            // SAFETY: 加载失败路径，函数表未被使用，库无其它引用。
            unsafe {
                let _ = FreeLibrary(cuda_mod);
                let _ = FreeLibrary(cuvid_mod);
            }
            Err(msg)
        }
    }
}

/// 获取（必要时首次加载）函数表；库缺失/符号缺失返回 [`NvdecError::Load`]。结果缓存，不重复加载。
pub fn get() -> Result<&'static NvdecLib, NvdecError> {
    LIB.get_or_init(load_all)
        .as_ref()
        .map_err(|e| NvdecError::Load(e.clone()))
}

/// 在 [`get`] 基础上调用 `cuInit(0)`（幂等、廉价；不缓存其结果，驱动重置后可恢复）。
pub fn ready() -> Result<&'static NvdecLib, NvdecError> {
    let lib = get()?;
    // SAFETY: `cuInit` 取值为保留标志 0，可在任意线程重复调用。
    let code = unsafe { (lib.cuda.cu_init)(0) };
    if code != CUDA_SUCCESS {
        // 无 NVIDIA GPU / 驱动异常：对工厂等价于“不可用”。
        return Err(match check("cuInit", code) {
            Err(NvdecError::Cuda { call, code }) => crate::error::classify_device_error(call, code),
            _ => NvdecError::Other("cuInit".into()),
        });
    }
    Ok(lib)
}
