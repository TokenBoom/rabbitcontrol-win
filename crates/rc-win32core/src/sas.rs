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

use windows::core::{s, w, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, BOOL, ERROR_SUCCESS};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD,
    REG_SZ, REG_VALUE_TYPE,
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

/// 读取 `HKLM` 下指定子键的 `REG_DWORD` 值（仅只读，失败返回 `None`；供 crate 内其它模块复用）。
pub(crate) fn read_hklm_dword(subkey: PCWSTR, value_name: PCWSTR) -> Option<u32> {
    let mut hkey = HKEY::default();
    let opened = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey, 0, KEY_READ, &mut hkey) };
    if opened != ERROR_SUCCESS || hkey.is_invalid() {
        return None;
    }
    let mut val_type = REG_VALUE_TYPE::default();
    let mut data = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let queried = unsafe {
        RegQueryValueExW(
            hkey,
            value_name,
            None,
            Some(&mut val_type),
            Some((&mut data as *mut u32).cast::<u8>()),
            Some(&mut size),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if queried == ERROR_SUCCESS
        && val_type == REG_DWORD
        && size == std::mem::size_of::<u32>() as u32
    {
        Some(data)
    } else {
        None
    }
}

/// 读取 `HKLM` 下指定子键的 `REG_SZ` 值（仅只读，失败返回 `None`；供 crate 内其它模块复用）。
pub(crate) fn read_hklm_string(subkey: PCWSTR, value_name: PCWSTR) -> Option<String> {
    let mut hkey = HKEY::default();
    let opened = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey, 0, KEY_READ, &mut hkey) };
    if opened != ERROR_SUCCESS || hkey.is_invalid() {
        return None;
    }
    let mut val_type = REG_VALUE_TYPE::default();
    let mut buf = [0u16; 64];
    let mut size = (buf.len() * std::mem::size_of::<u16>()) as u32;
    let queried = unsafe {
        RegQueryValueExW(
            hkey,
            value_name,
            None,
            Some(&mut val_type),
            Some(buf.as_mut_ptr().cast::<u8>()),
            Some(&mut size),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if queried == ERROR_SUCCESS && val_type == REG_SZ {
        let len = (size as usize / std::mem::size_of::<u16>()).min(buf.len());
        let s = crate::wide_to_string(&buf[..len]).trim().to_string();
        (!s.is_empty()).then_some(s)
    } else {
        None
    }
}

/// 纯逻辑：综合 `Policies\System\DisableCAD`、`Winlogon\DisableCAD` 与是否 Windows Server 判定是否需要 `Ctrl+Alt+Del`。
pub(crate) fn resolve_cad_required(
    policies_disable_cad: Option<u32>,
    winlogon_disable_cad: Option<u32>,
    is_server_os: bool,
) -> bool {
    if let Some(v) = policies_disable_cad {
        return v == 0;
    }
    if let Some(v) = winlogon_disable_cad {
        return v == 0;
    }
    is_server_os
}

/// 查询当前系统是否为 Windows Server / 域控（`ProductType` 为 `"ServerNT"` 或 `"LanmanNT"`）。
fn is_windows_server_os() -> bool {
    read_hklm_string(
        w!(r"SYSTEM\CurrentControlSet\Control\ProductOptions"),
        w!("ProductType"),
    )
    .is_some_and(|pt| !pt.eq_ignore_ascii_case("WinNT"))
}

/// 查询当前系统策略是否要求锁屏解锁前必须先按 `Ctrl+Alt+Del`（SAS）。
///
/// 依次检查组策略 `Policies\System\DisableCAD` 与 `Winlogon\DisableCAD`：
/// 显式配置为 `0` 时返回 `true`，配置为非 `0` 时返回 `false`；均未配置时，
/// Windows 工作站默认返回 `false`，Windows Server / 域控默认返回 `true`。
pub fn is_ctrl_alt_del_required() -> bool {
    let policies = read_hklm_dword(
        w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System"),
        w!("DisableCAD"),
    );
    let winlogon = read_hklm_dword(
        w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon"),
        w!("DisableCAD"),
    );
    resolve_cad_required(policies, winlogon, is_windows_server_os())
}

#[cfg(test)]
#[path = "sas_tests.rs"]
mod tests;
