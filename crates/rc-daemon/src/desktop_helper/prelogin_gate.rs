//! `desktop-helper` 登录前 `LocalSystem` 客户端三重零泄露门禁（采集与输入共享）。
//!
//! 安全不变量：
//! 1. **内核吊销事件零延迟熔断**：监听 `rc-daemon` 控制的 `Global\RabbitControlPreloginRevoked-s{S}`
//!    （`SYSTEM+BA` DACL），`WaitForSingleObject(handle, 0) == WAIT_OBJECT_0` 立即拒绝并唤醒阻塞读循环；
//! 2. **非 `"Default"` 桌面硬门禁**：严格要求 `!desktop_guard.is_on_default_desktop()`，绝不向已登录用户的
//!    `"Default"` 桌面采集 1 帧画面或注入 1 个按键/鼠标/防息屏抖动事件；
//! 3. **`WTSQueryUserToken(S)` 登录态探测（fail-closed）**：`CaptureStart` 与 `DesktopSwitch::Switched`
//!    强制实查，热路径 `AcquireFrame` / `InjectEvents` 使用 50 ms 无锁原子缓存（仅 `ERROR_NO_TOKEN` 判为无人登录，
//!    任何其他错误或成功拿到用户令牌一律 fail-closed 拒绝）。

#![allow(unsafe_code)] // CreateEventW / WaitForSingleObject / WTSQueryUserToken FFI 边界

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, ERROR_NO_TOKEN, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::RemoteDesktop::WTSQueryUserToken;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use rc_appcore::daemon_ipc::prelogin_revoked_event_name;
use rc_appcore::named_pipe::{encode_wide, OwnedEvent, PipeSecurity};
use rc_win32core::desktop::InputDesktopGuard;

use crate::security::SYSTEM_ADMIN_ONLY_SDDL;

/// `WTSQueryUserToken` 原子缓存有效期（毫秒）。
const USER_TOKEN_CACHE_MS: u64 = 50;

/// 未初始化缓存哨兵时间戳。
const UNSET_PROBE_MS: u64 = u64::MAX;

/// 登录前零泄露三重门禁（线程安全，供 `capture`、`input` 与连接循环共享）。
pub struct PreloginGate {
    session_id: u32,
    revoked_event: OwnedEvent,
    started_at: Instant,
    last_probe_ms: AtomicU64,
    cached_user_logged_in: AtomicBool,
}

impl PreloginGate {
    /// 打开或创建当前会话的 `Global\RabbitControlPreloginRevoked-s{S}` 事件（`SYSTEM+BA` DACL）。
    pub fn open_or_create(session_id: u32) -> Result<Self, String> {
        let sec = PipeSecurity::from_sddl(SYSTEM_ADMIN_ONLY_SDDL)
            .map_err(|e| format!("构造 PreloginRevoked SDDL 失败：{e}"))?;
        let sa = sec.attributes();
        let wide = encode_wide(&prelogin_revoked_event_name(session_id));
        let raw = unsafe { CreateEventW(Some(&sa), true, false, PCWSTR(wide.as_ptr())) }
            .map_err(|e| format!("创建/打开 PreloginRevoked 事件失败：{e}"))?;
        let revoked_event = OwnedEvent::from_raw(raw)
            .ok_or_else(|| "CreateEventW(PreloginRevoked) 返回无效句柄".to_string())?;
        Ok(Self {
            session_id,
            revoked_event,
            started_at: Instant::now(),
            last_probe_ms: AtomicU64::new(UNSET_PROBE_MS),
            cached_user_logged_in: AtomicBool::new(true),
        })
    }

    /// 供连接 `read_frame` / `write_frame` 作为 `cancel_events` 监听的裸事件句柄。
    pub fn revoked_event_raw(&self) -> HANDLE {
        self.revoked_event.raw()
    }

    /// 零开销检查 `Global\RabbitControlPreloginRevoked-s{S}` 是否已由 `rc-daemon` 置位。
    pub fn is_revoked_signaled(&self) -> bool {
        unsafe { WaitForSingleObject(self.revoked_event.raw(), 0) == WAIT_OBJECT_0 }
    }

    /// 实查 `WTSQueryUserToken(session_id)`：仅 `ERROR_NO_TOKEN` 判为未登录（`false`），其余一律 fail-closed（`true`）。
    pub fn has_logged_in_user_fresh(&self) -> bool {
        let mut token = HANDLE::default();
        let logged_in = match unsafe { WTSQueryUserToken(self.session_id, &mut token) } {
            Ok(()) => {
                if !token.is_invalid() {
                    unsafe {
                        let _ = CloseHandle(token);
                    }
                }
                true
            }
            Err(err) if err.code() == ERROR_NO_TOKEN.to_hresult() => false,
            Err(_) => true,
        };
        let now_ms = self
            .started_at
            .elapsed()
            .as_millis()
            .min(u128::from(u64::MAX - 1)) as u64;
        self.cached_user_logged_in
            .store(logged_in, Ordering::Release);
        self.last_probe_ms.store(now_ms, Ordering::Release);
        logged_in
    }

    /// 带 50 ms 原子缓存的登录态检查。
    fn has_logged_in_user_cached(&self) -> bool {
        let last = self.last_probe_ms.load(Ordering::Acquire);
        if last != UNSET_PROBE_MS {
            let now_ms = self
                .started_at
                .elapsed()
                .as_millis()
                .min(u128::from(u64::MAX - 1)) as u64;
            if now_ms.saturating_sub(last) < USER_TOKEN_CACHE_MS {
                return self.cached_user_logged_in.load(Ordering::Acquire);
            }
        }
        self.has_logged_in_user_fresh()
    }

    /// 三重门禁综合判定：返回 `Ok(())` 才允许登录前客户端继续执行采集或输入，否则返回拒绝原因并应立即断连。
    pub fn check_allowed(
        &self,
        desktop_guard: &InputDesktopGuard,
        force_fresh_user_check: bool,
    ) -> Result<(), &'static str> {
        if self.is_revoked_signaled() {
            return Err("登录前通道已被守护服务吊销");
        }
        // 桌面名称为空（如 UOI_NAME 查询失败）时严格 fail-closed，绝不误判为非 Default
        if desktop_guard.current_name().is_empty() || desktop_guard.is_on_default_desktop() {
            return Err("当前已切入用户 Default 桌面或桌面名称不可辨识，禁止登录前客户端访问");
        }
        let has_user = if force_fresh_user_check {
            self.has_logged_in_user_fresh()
        } else {
            self.has_logged_in_user_cached()
        };
        if has_user {
            return Err("当前会话已检测到登录用户，禁止登录前客户端访问");
        }
        Ok(())
    }
}
