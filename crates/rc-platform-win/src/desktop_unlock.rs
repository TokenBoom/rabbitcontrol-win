//! Windows 被控端锁屏远程密码解锁编排（仅限本人账号自控，全模块 `#![deny(unsafe_code)]`）。
//!
//! 执行顺序：
//! 1. 拒绝登录前受限模式（`--prelogin`）与普通桌面 UAC 提权弹窗（优先核查 `WTS_SESSIONSTATE_LOCK`，
//!    消除解锁竞态误判 UAC）；
//! 2. 确认当前会话 `LocalSystem` `desktop-helper` 在线；
//! 3. 调用 `LogonUserW` 预校验系统密码（支持本地 / AD 域 / Entra ID 账号，错密绝不触碰键盘）；
//! 4. 可取消唤醒可能熄屏的显示器并持有 RAII 电源请求守卫；
//! 5. 经 `rc_input_win::type_password_into_lock_screen` 附带服务端 `WinlogonLocked` 原子门禁逐字符注入并提交；
//! 6. 最长 5 秒（每 100 ms 步进）轮询确认 `is_wts_session_locked()` 与 `is_secure_desktop_or_locked_fresh()`
//!    均归零（刷新 50 ms 微缓存，避免解锁瞬间 `HostScreenState` 回弹为 `locked: true`）。

#![deny(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rc_client_core::platform::DesktopUnlockOutcome;

/// 远程解锁提交后等待 Windows 会话解锁生效的最长轮询时长。
const UNLOCK_CONFIRM_TIMEOUT: Duration = Duration::from_millis(5_000);
/// 轮询步进间隔。
const UNLOCK_POLL_STEP: Duration = Duration::from_millis(100);
/// 唤醒显示器最大等待时长。
const WAKE_DISPLAY_TIMEOUT: Duration = Duration::from_millis(2_000);

/// 快速零阻塞判定当前 Windows 被控端是否具备远程密码解锁锁屏的能力。
///
/// 仅在非登录前受限模式、非普通桌面 UAC 弹窗且 `LocalSystem` `desktop-helper` 管道在线时返回 `true`；
/// 便携模式（未装系统后台服务）、UAC 提权框与 `--prelogin` 阶段严格 fail-closed 返回 `false`。
pub(crate) fn supports_desktop_unlock() -> bool {
    if rc_win32core::is_prelogin_mode() {
        return false;
    }
    if rc_win32core::is_secure_desktop_or_locked() && !rc_win32core::is_wts_session_locked() {
        return false;
    }
    rc_input_win::is_desktop_helper_available()
}

/// 在后台工作线程中执行 Windows 锁屏远程密码解锁闭环。
pub(crate) fn unlock_desktop_screen(
    username: Option<&str>,
    password: &str,
    cancel: &AtomicBool,
) -> DesktopUnlockOutcome {
    if cancel.load(Ordering::Acquire) {
        return DesktopUnlockOutcome::Failed("解锁已取消".to_string());
    }
    if rc_win32core::is_prelogin_mode() {
        return DesktopUnlockOutcome::Failed(
            "当前处于系统登录前界面（Winlogon），请点击「进入完整桌面」手动登录".to_string(),
        );
    }
    // 先查权威 WTS 锁屏态，再按需复检安全桌面，避免解锁瞬间误判为 UAC 弹窗。
    if !rc_win32core::is_wts_session_locked() {
        if rc_win32core::is_secure_desktop_or_locked_fresh() {
            return DesktopUnlockOutcome::Failed(
                "当前处于系统安全提示（UAC）而非锁屏状态，请点击「进入完整桌面」处理".to_string(),
            );
        }
        return DesktopUnlockOutcome::AlreadyUnlocked;
    }
    if !rc_input_win::is_desktop_helper_available() {
        return DesktopUnlockOutcome::Failed(
            "被控端未运行系统后台服务，无法远程输入锁屏密码，请安装系统后台服务或点击「进入完整桌面」"
                .to_string(),
        );
    }

    // Stage 1: 先经 LogonUserW 预校验系统账号密码，密码错误绝不触碰锁屏键盘。
    match rc_win32core::auth_win::verify_system_password(username, password) {
        Ok(true) => {}
        Ok(false) => return DesktopUnlockOutcome::InvalidPassword,
        Err(err) => return DesktopUnlockOutcome::Failed(err),
    }
    if cancel.load(Ordering::Acquire) {
        return DesktopUnlockOutcome::Failed("解锁已取消".to_string());
    }
    if !rc_win32core::is_wts_session_locked() {
        let _ = rc_win32core::is_secure_desktop_or_locked_fresh();
        return DesktopUnlockOutcome::AlreadyUnlocked;
    }

    // Stage 2: 可取消地唤醒可能熄屏的显示器（持有 RAII 电源请求守卫直到解锁结束）。
    let _wake_guard = rc_win32core::wake_display_if_asleep_cancellable(
        "RabbitControl 远程密码解锁桌面",
        WAKE_DISPLAY_TIMEOUT,
        cancel,
    );
    if cancel.load(Ordering::Acquire) {
        return DesktopUnlockOutcome::Failed("解锁已取消".to_string());
    }
    if !rc_win32core::is_wts_session_locked() {
        let _ = rc_win32core::is_secure_desktop_or_locked_fresh();
        return DesktopUnlockOutcome::AlreadyUnlocked;
    }

    // Stage 3: 经 desktop-helper 向 Winlogon 锁屏界面投递唤醒键 + 清框 + 密码 + Enter。
    match rc_input_win::type_password_into_lock_screen(
        password,
        cancel,
        rc_win32core::is_wts_session_locked,
    ) {
        Ok(rc_input_win::LockScreenTypeOutcome::AlreadyUnlocked) => {
            if !rc_win32core::is_wts_session_locked() {
                let _ = rc_win32core::is_secure_desktop_or_locked_fresh();
                return DesktopUnlockOutcome::AlreadyUnlocked;
            }
            return DesktopUnlockOutcome::Failed(
                "被控端仍处于锁屏状态，未能完成自动解锁，请重试".to_string(),
            );
        }
        Ok(rc_input_win::LockScreenTypeOutcome::Cancelled) => {
            return DesktopUnlockOutcome::Failed("解锁已取消".to_string());
        }
        Ok(rc_input_win::LockScreenTypeOutcome::Submitted) => {}
        Err(err) => return DesktopUnlockOutcome::Failed(err),
    }

    // Stage 4: 轮询确认 WTS 解锁且 Default 桌面已恢复（同时刷新 50 ms 微缓存防回弹）。
    let deadline = Instant::now() + UNLOCK_CONFIRM_TIMEOUT;
    while Instant::now() < deadline {
        if cancel.load(Ordering::Acquire) {
            return DesktopUnlockOutcome::Failed("解锁已取消".to_string());
        }
        if !rc_win32core::is_wts_session_locked()
            && !rc_win32core::is_secure_desktop_or_locked_fresh()
        {
            return DesktopUnlockOutcome::Unlocked;
        }
        std::thread::sleep(UNLOCK_POLL_STEP);
    }
    if !rc_win32core::is_wts_session_locked() {
        let _ = rc_win32core::is_secure_desktop_or_locked_fresh();
        DesktopUnlockOutcome::Unlocked
    } else {
        DesktopUnlockOutcome::Failed(
            "系统密码已校验通过，但未能自动完成锁屏解锁（若锁屏当前默认停留在 Windows Hello PIN / 生物识别或需要 Ctrl+Alt+Del，请点击「进入完整桌面」手动解锁）"
                .to_string(),
        )
    }
}
