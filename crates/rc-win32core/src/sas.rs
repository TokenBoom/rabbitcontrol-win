//! Windows 安全注意序列（SAS：Ctrl+Alt+Del）触发模块（FFI 边界模块）。
//!
//! 安全性与限流不变量：
//! - 严格以 `LOAD_LIBRARY_SEARCH_SYSTEM32` 加载 `System32\sas.dll`，杜绝工作目录 DLL 劫持；
//! - `SendSAS(FALSE)` 仅应由运行在 Session 0 的 `LocalSystem` Windows 服务（`rc-daemon`）调用，
//!   并配合 `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System\SoftwareSASGeneration`
//!   （位掩码 bit 0 = 1）生效；
//! - 内置 2,000 ms 进程级单调时钟原子限流，防止连发或恶意触发 SAS 风暴。

#![allow(unsafe_code)]

use std::sync::atomic::{AtomicU64, Ordering};

use windows::core::{s, w};
use windows::Win32::Foundation::{FreeLibrary, BOOL};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

/// 两次 `SendSAS` 调用之间的最短允许间隔（微秒，2 秒）。
pub const SAS_MIN_INTERVAL_US: u64 = 2_000_000;

/// 上次成功放行 `SendSAS` 的主机单调时间戳（微秒，0 表示尚未调用）。
static LAST_SAS_US: AtomicU64 = AtomicU64::new(0);

/// 尝试获取一次 SAS 限流配额（纯逻辑，供单测验证边界与防风暴）。
pub(crate) fn try_acquire_sas_slot(
    last_slot: &AtomicU64,
    now_us: u64,
    min_interval_us: u64,
) -> bool {
    // 统一 +1 避开 0 哨兵值
    let stamped = now_us.saturating_add(1);
    loop {
        let prev = last_slot.load(Ordering::Acquire);
        if prev != 0 {
            let prev_us = prev - 1;
            if now_us.saturating_sub(prev_us) < min_interval_us {
                return false;
            }
        }
        if last_slot
            .compare_exchange(prev, stamped, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return true;
        }
    }
}

/// 向活动控制台会话模拟触发一次安全注意序列（`SendSAS(FALSE)`）。
///
/// 返回 `Ok(true)` 表示已调用 `SendSAS(FALSE)`；返回 `Ok(false)` 表示命中 2 秒限流已跳过；
/// 返回 `Err` 表示 `sas.dll` 加载或符号解析失败。
pub fn send_sas_from_service() -> Result<bool, String> {
    let now_us = crate::host_time_us();
    if !try_acquire_sas_slot(&LAST_SAS_US, now_us, SAS_MIN_INTERVAL_US) {
        return Ok(false);
    }
    type SendSasFn = unsafe extern "system" fn(BOOL);
    let module = unsafe { LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
        .map_err(|e| format!("加载 System32\\sas.dll 失败：{e}"))?;
    let proc = unsafe { GetProcAddress(module, s!("SendSAS")) };
    let outcome = match proc {
        Some(symbol) => {
            // SAFETY: `SendSAS` 的标准 Win32 C ABI 签名为 `VOID WINAPI SendSAS(BOOL AsUser)`。
            let send_sas: SendSasFn = unsafe {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, SendSasFn>(symbol)
            };
            unsafe { send_sas(BOOL(0)) };
            Ok(true)
        }
        None => Err("sas.dll 缺少导出符号 SendSAS".to_string()),
    };
    unsafe {
        let _ = FreeLibrary(module);
    }
    outcome
}

#[cfg(test)]
#[path = "sas_tests.rs"]
mod tests;
