//! Win32 活动输入桌面切换与安全桌面只读探测（FFI 边界模块）。
//!
//! 安全性与并发不变量：
//! - [`InputDesktopGuard`] 标记为 `!Send`（通过 `PhantomData<*mut ()>`），严格绑定在无窗口、
//!   无钩子、无 STA COM 的专用工作线程（如 `rc-helper-capture` / `rc-helper-input`）上使用；
//! - `SetThreadDesktop` 仅在活动输入桌面名称确实发生变化时调用，切换成功后才关闭旧的
//!   `owned_desktop`；`Drop` 时切回线程初始 `initial_desktop` 再关闭 `owned_desktop`，100% 零句柄泄漏；
//! - [`input_desktop_is_not_default`] 仅供只读状态判定，内部通过 [`OwnedDesktop`] RAII 释放
//!   `HDESK`，且在 Session 0 中直接短路返回 `false`。

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::marker::PhantomData;

use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, HANDLE};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};

/// 桌面切换访问掩码（`READ_CONTROL | 0x01FF`，排除 `DELETE | WRITE_DAC | WRITE_OWNER`，
/// 兼顾非 `LocalSystem` 交互进程与 `LocalSystem` 跨 `Default`/`Winlogon` 切换）。
const DESKTOP_SWITCH_ACCESS_MASK: u32 = 0x0002_01FF;

/// RAII 桌面句柄守卫：离开作用域自动 `CloseDesktop`，防泄漏。
///
/// 注意：不得对当前线程正在附着的 `HDESK` 直接关闭；因此 [`InputDesktopGuard`] 仅在
/// 成功切走或 `Drop` 切回初始桌面后再释放该句柄。
pub struct OwnedDesktop(HDESK);

impl OwnedDesktop {
    /// 接管一个由 `OpenInputDesktop` / `OpenDesktopW` 返回的有效句柄（仅 crate 内部构造，避免误传入非拥有句柄）。
    pub(crate) fn from_raw(handle: HDESK) -> Option<Self> {
        (!handle.is_invalid()).then_some(Self(handle))
    }

    /// 底层原始句柄。
    pub fn raw(&self) -> HDESK {
        self.0
    }
}

impl Drop for OwnedDesktop {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseDesktop(self.0);
            }
        }
    }
}

/// 活动输入桌面切换结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopSwitch {
    /// 线程已附着在该桌面上，零 `SetThreadDesktop` 调用。
    Unchanged {
        /// 当前桌面名称（如 `"Default"` / `"Winlogon"`）。
        name: String,
    },
    /// 线程已成功切换到新的活动输入桌面。
    Switched {
        /// 切换后的桌面名称。
        name: String,
    },
}

impl DesktopSwitch {
    /// 当前桌面名称。
    pub fn name(&self) -> &str {
        match self {
            DesktopSwitch::Unchanged { name } | DesktopSwitch::Switched { name } => name,
        }
    }

    /// 当前桌面是否为标准交互桌面 `"Default"`。
    pub fn is_default(&self) -> bool {
        is_default_desktop_name(self.name())
    }
}

/// 判定桌面名是否为普通桌面 `"Default"`（忽略大小写）。
pub fn is_default_desktop_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("default")
}

/// 读取给定 `HDESK` 的对象名称（`UOI_NAME`，如 `"Default"` / `"Winlogon"`）。
pub fn desktop_name(hdesk: HDESK) -> Option<String> {
    if hdesk.is_invalid() {
        return None;
    }
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    let ok = unsafe {
        GetUserObjectInformationW(
            HANDLE(hdesk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            (buf.len() * std::mem::size_of::<u16>()) as u32,
            Some(&mut needed),
        )
    };
    if ok.is_err() {
        return None;
    }
    let name = crate::wide_to_string(&buf);
    (!name.is_empty()).then_some(name)
}

/// 线程局部输入桌面守卫：仅允许绑定在无窗口、无钩子、无 STA COM 的工作线程上使用。
pub struct InputDesktopGuard {
    initial_desktop: HDESK,
    owned_desktop: Option<OwnedDesktop>,
    current_name: String,
    _not_send: PhantomData<*mut ()>,
}

impl InputDesktopGuard {
    /// 在当前工作线程初始化守卫并记录线程初始桌面。
    pub fn new() -> Result<Self, String> {
        let initial_desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) }
            .map_err(|e| format!("GetThreadDesktop 失败：{e}"))?;
        let current_name = desktop_name(initial_desktop).unwrap_or_default();
        Ok(Self {
            initial_desktop,
            owned_desktop: None,
            current_name,
            _not_send: PhantomData,
        })
    }

    /// 返回当前已缓存的线程桌面名称。
    pub fn current_name(&self) -> &str {
        &self.current_name
    }

    /// 当前线程是否附着在 `"Default"` 桌面。
    pub fn is_on_default_desktop(&self) -> bool {
        is_default_desktop_name(&self.current_name)
    }

    /// 探测当前会话活动输入桌面；若名称与当前线程桌面不同则调用 `SetThreadDesktop` 切换。
    pub fn attach_input_desktop(&mut self) -> Result<DesktopSwitch, String> {
        let input_raw = unsafe {
            OpenInputDesktop(
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_ACCESS_FLAGS(DESKTOP_SWITCH_ACCESS_MASK),
            )
        }
        .map_err(|e| format!("OpenInputDesktop 失败：{e}"))?;
        let Some(input) = OwnedDesktop::from_raw(input_raw) else {
            return Err("OpenInputDesktop 返回了无效句柄".to_string());
        };
        let name = desktop_name(input.raw()).unwrap_or_default();
        if !name.is_empty() && name.eq_ignore_ascii_case(&self.current_name) {
            // 名称一致：直接关闭本次打开的句柄，零 SetThreadDesktop 开销
            drop(input);
            return Ok(DesktopSwitch::Unchanged { name });
        }
        unsafe { SetThreadDesktop(input.raw()) }
            .map_err(|e| format!("SetThreadDesktop({name}) 失败：{e}"))?;
        // 切换已生效：此时可以安全释放先前的 owned_desktop，并保存新句柄
        self.owned_desktop = Some(input);
        self.current_name = name.clone();
        Ok(DesktopSwitch::Switched { name })
    }
}

impl Drop for InputDesktopGuard {
    fn drop(&mut self) {
        if let Some(owned) = self.owned_desktop.take() {
            // 必须先切回初始桌面，CloseDesktop 才能成功回收当前 owned_desktop
            if !self.initial_desktop.is_invalid() {
                unsafe {
                    let _ = SetThreadDesktop(self.initial_desktop);
                }
            }
            drop(owned);
        }
    }
}

/// 当前进程所在 Windows 会话号（失败时返回 0）。
fn current_process_session_id() -> u32 {
    let mut sid = 0u32;
    let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut sid) };
    if ok.is_ok() {
        sid
    } else {
        0
    }
}

/// 只读探测当前活动输入桌面是否处于非 `"Default"` 桌面（如 `Winlogon` 锁屏 / UAC 安全桌面 / 屏保）。
///
/// - Session 0（Windows 服务会话）直接返回 `false`，避免把服务无交互桌面误判成锁屏；
/// - `LocalSystem` 进程直接读取活动输入桌面名称并与 `"Default"` 比对；
/// - 普通用户进程调用 `OpenInputDesktop(DESKTOP_READOBJECTS)`：若成功则核对名称非 `"Default"`；
///   若返回 `ERROR_ACCESS_DENIED`，说明当前活动输入桌面是只有 `SYSTEM` 可访问的安全桌面
///   （锁屏或 UAC `Winlogon`），直接判定为 `true`。
pub fn input_desktop_is_not_default() -> bool {
    if current_process_session_id() == 0 {
        return false;
    }
    let opened = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) };
    match opened {
        Ok(raw) => {
            let Some(owned) = OwnedDesktop::from_raw(raw) else {
                return false;
            };
            let Some(name) = desktop_name(owned.raw()) else {
                return false;
            };
            !is_default_desktop_name(&name)
        }
        Err(err) => err.code() == ERROR_ACCESS_DENIED.to_hresult(),
    }
}

#[cfg(test)]
#[path = "desktop_tests.rs"]
mod tests;
