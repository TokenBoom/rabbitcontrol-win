//! `kernel32.dll` ConPTY API 动态解析层与系统目录安全查询。
//!
//! 安全性：仅使用 `windows` crate 的 `COORD`/`HPCON` 类型定义，通过
//! `GetModuleHandleW("kernel32.dll")` + `GetProcAddress` 动态解析 ConPTY 符号，
//! 不向静态导入表写入 Windows 10 1809+ 专有符号，确保旧版 Windows 启动进程零崩溃。

#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::path::PathBuf;
use std::sync::OnceLock;

use windows::core::{s, w, HRESULT};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Console::{COORD, HPCON};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;

type CreatePseudoConsoleFn =
    unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> HRESULT;
type ResizePseudoConsoleFn = unsafe extern "system" fn(HPCON, COORD) -> HRESULT;
type ClosePseudoConsoleFn = unsafe extern "system" fn(HPCON);

/// 缓存后的 `kernel32.dll` ConPTY 函数表。
#[derive(Clone, Copy)]
pub(crate) struct ConPtyApi {
    create: CreatePseudoConsoleFn,
    resize: ResizePseudoConsoleFn,
    close: ClosePseudoConsoleFn,
}

static CONPTY_API: OnceLock<Result<ConPtyApi, String>> = OnceLock::new();

impl ConPtyApi {
    /// 获取或延迟解析 `kernel32.dll` 中的 ConPTY 函数表。
    pub(crate) fn load() -> Result<Self, String> {
        CONPTY_API.get_or_init(resolve_conpty_api).clone()
    }

    /// 调用 `CreatePseudoConsole(size, h_input, h_output, dw_flags, &mut hpc)`。
    pub(crate) fn create(
        self,
        size: COORD,
        h_input: HANDLE,
        h_output: HANDLE,
        dw_flags: u32,
    ) -> Result<HPCON, String> {
        let mut hpc = HPCON::default();
        // SAFETY: `self.create` 为 `kernel32!CreatePseudoConsole` 真实函数指针；
        // `h_input`/`h_output` 由调用方保证为有效管道句柄，`&mut hpc` 指向可写栈内存。
        let hr = unsafe { (self.create)(size, h_input, h_output, dw_flags, &mut hpc) };
        if hr.is_err() || hpc.is_invalid() {
            return Err(format!("CreatePseudoConsole 失败：0x{:08X}", hr.0 as u32));
        }
        Ok(hpc)
    }

    /// 调用 `ResizePseudoConsole(hpc, size)`。
    pub(crate) fn resize(self, hpc: HPCON, size: COORD) -> Result<(), String> {
        // SAFETY: `self.resize` 为 `kernel32!ResizePseudoConsole` 真实函数指针；
        // 调用方持有独占 `&mut self` 且保证 `hpc` 尚未关闭。
        let hr = unsafe { (self.resize)(hpc, size) };
        if hr.is_err() {
            return Err(format!("ResizePseudoConsole 失败：0x{:08X}", hr.0 as u32));
        }
        Ok(())
    }

    /// 调用 `ClosePseudoConsole(hpc)`。
    pub(crate) fn close(self, hpc: HPCON) {
        if hpc.is_invalid() {
            return;
        }
        // SAFETY: `self.close` 为 `kernel32!ClosePseudoConsole` 真实函数指针；
        // 调用方保证仅关闭每个有效 `HPCON` 一次且此时无并发 `resize`。
        unsafe {
            (self.close)(hpc);
        }
    }
}

fn resolve_conpty_api() -> Result<ConPtyApi, String> {
    // SAFETY: `kernel32.dll` 在所有 Win32 进程生命周期内常驻映射，无需 `FreeLibrary`。
    let module = unsafe { GetModuleHandleW(w!("kernel32.dll")) }
        .map_err(|e| format!("无法获取 kernel32.dll 模块句柄：{e}"))?;

    // SAFETY: `module` 为有效的 `kernel32.dll` 句柄，符号名均为以 NUL 结尾的 ASCII 静态字面量。
    let create_raw = unsafe { GetProcAddress(module, s!("CreatePseudoConsole")) };
    // SAFETY: 同上。
    let resize_raw = unsafe { GetProcAddress(module, s!("ResizePseudoConsole")) };
    // SAFETY: 同上。
    let close_raw = unsafe { GetProcAddress(module, s!("ClosePseudoConsole")) };

    let (Some(create_fn), Some(resize_fn), Some(close_fn)) = (create_raw, resize_raw, close_raw)
    else {
        return Err("当前 Windows 版本不支持 ConPTY（需要 Windows 10 1809 及以上）".to_string());
    };

    // SAFETY: 上述三个符号来自系统 `kernel32.dll`，签名严格匹配 Windows SDK `consoleapi.h` 声明。
    let api = unsafe {
        ConPtyApi {
            create: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                CreatePseudoConsoleFn,
            >(create_fn),
            resize: std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                ResizePseudoConsoleFn,
            >(resize_fn),
            close: std::mem::transmute::<unsafe extern "system" fn() -> isize, ClosePseudoConsoleFn>(
                close_fn,
            ),
        }
    };
    Ok(api)
}

/// 通过 Win32 `GetSystemDirectoryW` 安全获取系统 `System32` 目录（不依赖可被篡改的 `%SystemRoot%`）。
pub(crate) fn system32_dir() -> Option<PathBuf> {
    // SAFETY: 传入 `None` 仅查询所需字符数（含末尾 NUL）。
    let needed = unsafe { GetSystemDirectoryW(None) } as usize;
    if needed == 0 || needed > 32_768 {
        return None;
    }
    let mut buf = vec![0u16; needed + 1];
    // SAFETY: `buf` 为可写 UTF-16 切片，长度由本函数独占控制。
    let written = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    if written == 0 || written >= buf.len() {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..written])))
}
