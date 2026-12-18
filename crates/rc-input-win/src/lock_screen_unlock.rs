//! Windows 锁屏（`WinSta0\Winlogon`）密码自动键击注入引擎（全模块 `#![deny(unsafe_code)]`）。
//!
//! 设计要点：
//! - 通过 Session N `LocalSystem` `desktop-helper` 独立通道向活动输入桌面（`Winlogon`）投递键击，
//!   同时置位进程级 [`LOCK_SCREEN_UNLOCK_ACTIVE`] 抑制 `rc-win-input` 在途常规键鼠交错干扰；
//! - 所有锁屏键击与密码字符均附带服务端原子 [`LockScreenGate`]：清框、逐字符密码与 `Enter`
//!   严格要求 `desktop-helper` 在 `attach_input_desktop()` 后、调用 `SendInput` 前同时确认
//!   `WTS_SESSIONSTATE_LOCK` 且当前活动输入桌面精确匹配 `"Winlogon"`，彻底阻断 `SwitchDesktop`
//!   领先 `WTS_SESSION_UNLOCK` 或 `UOI_NAME` 失败时的明文密码泄入普通桌面窗口风险；
//! - 密码字符经 `KEYEVENTF_UNICODE`（`DesktopRequest::InjectUnicode`）逐字符注入，绕过 CapsLock、
//!   键盘布局与输入法干扰；使用布局无关的 `End → Shift+Home → Backspace` 清框，并用 `zeroize`
//!   立刻擦除单字符栈缓冲（防编译器 DSE 优化）；
//! - 组策略或 Windows Server 要求 `Ctrl+Alt+Del` 时通过 `SendSAS` 唤醒且错误直接 fail-closed，
//!   绝不盲注密码到 CAD 幕布上。

#![deny(unsafe_code)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use rc_appcore::desktop_ipc::{HelperInputEvent, LockScreenGate};
use zeroize::Zeroize;

use crate::helper_client::{GatedInjectResult, OneShotHelperClient};

const SCAN_BACKSPACE: u16 = 0x000E;
const SCAN_ENTER: u16 = 0x001C;
const SCAN_LCTRL: u16 = 0x001D;
const SCAN_RCTRL: u16 = 0xE01D;
const SCAN_LSHIFT: u16 = 0x002A;
const SCAN_RSHIFT: u16 = 0x0036;
const SCAN_LALT: u16 = 0x0038;
const SCAN_RALT: u16 = 0xE038;
const SCAN_SPACE: u16 = 0x0039;
const SCAN_HOME: u16 = 0xE047;
const SCAN_END: u16 = 0xE04F;
const SCAN_LWIN: u16 = 0xE05B;
const SCAN_RWIN: u16 = 0xE05C;

/// 进程级锁屏密码自动注入活动引用计数：大于 0 期间 `rc-win-input` 在锁屏态丢弃常规鼠标/按键按下
/// 及 Ctrl+Alt+Del 转发，防止远程实时键鼠与密码键击在 `rc-helper-input` 上交错破坏焦点或拼坏密码。
static LOCK_SCREEN_UNLOCK_ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// 当前是否正处于锁屏密码自动注入阶段（供 `rc-win-input` 热路径原子读取）。
#[inline]
pub(crate) fn is_lock_screen_unlock_active() -> bool {
    LOCK_SCREEN_UNLOCK_ACTIVE.load(Ordering::Acquire) > 0
}

struct LockScreenUnlockActiveGuard;

impl LockScreenUnlockActiveGuard {
    fn enter() -> Self {
        LOCK_SCREEN_UNLOCK_ACTIVE.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for LockScreenUnlockActiveGuard {
    fn drop(&mut self) {
        LOCK_SCREEN_UNLOCK_ACTIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 锁屏键击注入执行结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockScreenTypeOutcome {
    /// 已完成完整密码输入与回车提交（调用方继续轮询锁屏解除态）。
    Submitted,
    /// 注入前或注入途中检测到桌面已解锁（立即中止，未继续投递）。
    AlreadyUnlocked,
    /// 收到外部取消信号（如会话断开/切换）。
    Cancelled,
}

/// 锁屏键击时序参数（测试可替换为零延时，生产使用经实测的温和节拍）。
#[derive(Debug, Clone, Copy)]
pub struct LockScreenTypeTiming {
    /// 轻触 `Space`（或触发 `SendSAS`）唤醒 Windows 锁屏输入框后的初始等待时长。
    pub wake_ui_wait: Duration,
    /// 唤醒等待期间轮询取消/已解锁的步进间隔。
    pub poll_step: Duration,
    /// 等待活动输入桌面切换至 `"Winlogon"` 的最大重试次数（含首次探测，每次间隔 `winlogon_retry_wait`）。
    pub winlogon_ready_attempts: usize,
    /// 每次检测到 `WinlogonNotReady` 后的退避重试间隔。
    pub winlogon_retry_wait: Duration,
    /// `End + Shift+Home + Backspace` 清空残留后的等待时长。
    pub after_clear_wait: Duration,
    /// 密码相邻字符之间的温和节拍间隔。
    pub inter_key_delay: Duration,
}

impl Default for LockScreenTypeTiming {
    fn default() -> Self {
        Self {
            wake_ui_wait: Duration::from_millis(650),
            poll_step: Duration::from_millis(40),
            winlogon_ready_attempts: 12,
            winlogon_retry_wait: Duration::from_millis(150),
            after_clear_wait: Duration::from_millis(60),
            inter_key_delay: Duration::from_millis(12),
        }
    }
}

/// 锁屏键击投递抽象（生产由 `OneShotHelperClient` + `daemon_ipc::send_sas` 实现，单测注入 Mock）。
pub(crate) trait LockScreenPoster {
    fn post_events(
        &mut self,
        events: &[HelperInputEvent],
        gate: LockScreenGate,
    ) -> Result<GatedInjectResult, String>;
    fn post_unicode(
        &mut self,
        text: &str,
        gate: LockScreenGate,
    ) -> Result<GatedInjectResult, String>;
    fn send_sas(&mut self) -> Result<bool, String>;
}

struct HelperLockScreenPoster {
    client: OneShotHelperClient,
}

impl LockScreenPoster for HelperLockScreenPoster {
    fn post_events(
        &mut self,
        events: &[HelperInputEvent],
        gate: LockScreenGate,
    ) -> Result<GatedInjectResult, String> {
        self.client.inject_events_gated(events, gate)
    }

    fn post_unicode(
        &mut self,
        text: &str,
        gate: LockScreenGate,
    ) -> Result<GatedInjectResult, String> {
        self.client.inject_unicode_gated(text, gate)
    }

    fn send_sas(&mut self) -> Result<bool, String> {
        rc_appcore::daemon_ipc::send_sas()
    }
}

fn check_abort<F>(cancel: &AtomicBool, is_still_locked: &F) -> Option<LockScreenTypeOutcome>
where
    F: Fn() -> bool,
{
    if cancel.load(Ordering::Acquire) {
        return Some(LockScreenTypeOutcome::Cancelled);
    }
    if !is_still_locked() {
        return Some(LockScreenTypeOutcome::AlreadyUnlocked);
    }
    None
}

/// 按步进可中断休眠（仅在确实发生休眠分片时检查中止，避免与调用方紧邻的 `check_abort` 重复 RPC）。
fn sleep_interruptible<F>(
    total: Duration,
    step: Duration,
    cancel: &AtomicBool,
    is_still_locked: &F,
) -> Option<LockScreenTypeOutcome>
where
    F: Fn() -> bool,
{
    if total.is_zero() {
        return None;
    }
    let step = if step.is_zero() { total } else { step };
    let mut remaining = total;
    while !remaining.is_zero() {
        let slice = remaining.min(step);
        std::thread::sleep(slice);
        remaining = remaining.saturating_sub(slice);
        if !remaining.is_zero() {
            if let Some(early) = check_abort(cancel, is_still_locked) {
                return Some(early);
            }
        }
    }
    None
}

fn key_event(scancode: u16, pressed: bool) -> HelperInputEvent {
    HelperInputEvent::Key { scancode, pressed }
}

/// 纯逻辑核心：按安全顺序向 Windows 锁屏投递唤醒、清框、逐字符密码与回车提交。
pub(crate) fn type_password_with_poster<P, F>(
    poster: &mut P,
    password: &str,
    require_cad: bool,
    cancel: &AtomicBool,
    is_still_locked: F,
    timing: LockScreenTypeTiming,
) -> Result<LockScreenTypeOutcome, String>
where
    P: LockScreenPoster,
    F: Fn() -> bool,
{
    if let Some(early) = check_abort(cancel, &is_still_locked) {
        return Ok(early);
    }

    // 1. 先释放全部可能残留的修饰键（含 LWin/RWin，防 Win+L 残留导致 Win+Space 切输入法）。
    let release_mods = [
        key_event(SCAN_LCTRL, false),
        key_event(SCAN_RCTRL, false),
        key_event(SCAN_LSHIFT, false),
        key_event(SCAN_RSHIFT, false),
        key_event(SCAN_LALT, false),
        key_event(SCAN_RALT, false),
        key_event(SCAN_LWIN, false),
        key_event(SCAN_RWIN, false),
    ];
    match poster.post_events(&release_mods, LockScreenGate::WtsLocked)? {
        GatedInjectResult::Injected => {}
        GatedInjectResult::LockScreenCleared => {
            return Ok(LockScreenTypeOutcome::AlreadyUnlocked);
        }
        GatedInjectResult::WinlogonNotReady => {
            return Err("释放锁屏修饰键时活动桌面状态异常，已安全中止".to_string());
        }
    }

    if let Some(early) = check_abort(cancel, &is_still_locked) {
        return Ok(early);
    }

    // 2. 唤起锁屏输入框：若策略要求 Ctrl+Alt+Del 则经 Session 0 SendSAS 唤醒（失败或冷却跳过均严格 fail-closed，
    //    绝不回退 Space 盲注密码）；常规锁屏轻触 Space 滑开 LockApp 幕布。
    if require_cad {
        let triggered = poster
            .send_sas()
            .map_err(|err| format!("被控端要求 Ctrl+Alt+Del 解锁，触发 SendSAS 失败：{err}"))?;
        if !triggered {
            return Err("被控端 Ctrl+Alt+Del 触发冷却中，请稍后重试".to_string());
        }
    } else {
        match poster.post_events(
            &[key_event(SCAN_SPACE, true), key_event(SCAN_SPACE, false)],
            LockScreenGate::WtsLocked,
        )? {
            GatedInjectResult::Injected => {}
            GatedInjectResult::LockScreenCleared => {
                return Ok(LockScreenTypeOutcome::AlreadyUnlocked);
            }
            GatedInjectResult::WinlogonNotReady => {
                return Err("唤醒锁屏幕布时活动桌面状态异常，已安全中止".to_string());
            }
        }
    }

    if let Some(early) = sleep_interruptible(
        timing.wake_ui_wait,
        timing.poll_step,
        cancel,
        &is_still_locked,
    ) {
        return Ok(early);
    }

    // 3. 布局无关清框（End -> Shift+Home -> Backspace，兼容 QWERTY/AZERTY/QWERTZ）：
    //    附带 WinlogonLocked 原子门禁，要求桌面精确切至 "Winlogon" 后才执行；
    //    若 Win11 LockApp.exe 幕布滑动较慢返回 WinlogonNotReady，则按上限退避等待并在中点补触一次 Space，
    //    严禁把 WinlogonNotReady 误判为 AlreadyUnlocked。
    let clear_events = [
        key_event(SCAN_END, true),
        key_event(SCAN_END, false),
        key_event(SCAN_LSHIFT, true),
        key_event(SCAN_HOME, true),
        key_event(SCAN_HOME, false),
        key_event(SCAN_LSHIFT, false),
        key_event(SCAN_BACKSPACE, true),
        key_event(SCAN_BACKSPACE, false),
    ];
    let max_attempts = timing.winlogon_ready_attempts.max(1);
    let mut winlogon_ready = false;
    for attempt in 0..max_attempts {
        if let Some(early) = check_abort(cancel, &is_still_locked) {
            return Ok(early);
        }
        match poster.post_events(&clear_events, LockScreenGate::WinlogonLocked)? {
            GatedInjectResult::Injected => {
                winlogon_ready = true;
                break;
            }
            GatedInjectResult::LockScreenCleared => {
                return Ok(LockScreenTypeOutcome::AlreadyUnlocked);
            }
            GatedInjectResult::WinlogonNotReady => {
                if attempt + 1 >= max_attempts {
                    break;
                }
                // 常规锁屏若首触 Space 被亮屏吞掉，在中点重试补轻触一次 Space 滑开幕布。
                if !require_cad
                    && attempt == max_attempts / 3
                    && matches!(
                        poster.post_events(
                            &[key_event(SCAN_SPACE, true), key_event(SCAN_SPACE, false)],
                            LockScreenGate::WtsLocked,
                        )?,
                        GatedInjectResult::LockScreenCleared
                    )
                {
                    return Ok(LockScreenTypeOutcome::AlreadyUnlocked);
                }
                if let Some(early) = sleep_interruptible(
                    timing.winlogon_retry_wait,
                    timing.poll_step,
                    cancel,
                    &is_still_locked,
                ) {
                    return Ok(early);
                }
            }
        }
    }
    if !winlogon_ready {
        return Err(
            "被控端锁屏密码输入桌面（Winlogon）未就绪，请重试或点击「进入完整桌面」手动解锁"
                .to_string(),
        );
    }

    if let Some(early) = sleep_interruptible(
        timing.after_clear_wait,
        timing.poll_step,
        cancel,
        &is_still_locked,
    ) {
        return Ok(early);
    }

    // 4. 逐字符注入密码：客户端复检 + 服务端 WinlogonLocked 原子门禁双保险，栈缓冲用完立即 zeroize。
    let mut char_buf = [0u8; 4];
    for ch in password.chars() {
        if let Some(early) = check_abort(cancel, &is_still_locked) {
            char_buf.zeroize();
            return Ok(early);
        }
        let encoded = ch.encode_utf8(&mut char_buf);
        let res = poster.post_unicode(encoded, LockScreenGate::WinlogonLocked);
        char_buf.zeroize();
        match res? {
            GatedInjectResult::Injected => {}
            GatedInjectResult::LockScreenCleared => {
                return Ok(LockScreenTypeOutcome::AlreadyUnlocked);
            }
            GatedInjectResult::WinlogonNotReady => {
                return Err("注入锁屏密码途中活动桌面已离开 Winlogon，已安全中止防泄露".to_string());
            }
        }
        if let Some(early) = sleep_interruptible(
            timing.inter_key_delay,
            timing.poll_step,
            cancel,
            &is_still_locked,
        ) {
            return Ok(early);
        }
    }

    if let Some(early) = check_abort(cancel, &is_still_locked) {
        return Ok(early);
    }

    // 5. 按下 Enter 提交密码（同样受 WinlogonLocked 原子门禁保护，绝不向 Default 桌面发 Enter）。
    match poster.post_events(
        &[key_event(SCAN_ENTER, true), key_event(SCAN_ENTER, false)],
        LockScreenGate::WinlogonLocked,
    )? {
        GatedInjectResult::Injected => Ok(LockScreenTypeOutcome::Submitted),
        GatedInjectResult::LockScreenCleared => Ok(LockScreenTypeOutcome::AlreadyUnlocked),
        GatedInjectResult::WinlogonNotReady => {
            Err("提交锁屏密码前活动桌面已离开 Winlogon，已安全中止防泄露".to_string())
        }
    }
}

/// 通过当前会话的 `LocalSystem` `desktop-helper` 向 Windows 锁屏界面输入密码并提交。
///
/// 调用前应已由 `LogonUserW` 完成口令预校验且确认处于 WTS 锁屏态（非 UAC、非登录前模式）。
pub fn type_password_into_lock_screen<F>(
    password: &str,
    cancel: &AtomicBool,
    is_still_locked: F,
) -> Result<LockScreenTypeOutcome, String>
where
    F: Fn() -> bool,
{
    if let Some(early) = check_abort(cancel, &is_still_locked) {
        return Ok(early);
    }
    let _active_guard = LockScreenUnlockActiveGuard::enter();
    let client = OneShotHelperClient::connect()?;
    let mut poster = HelperLockScreenPoster { client };
    let require_cad = rc_win32core::sas::is_ctrl_alt_del_required();
    type_password_with_poster(
        &mut poster,
        password,
        require_cad,
        cancel,
        is_still_locked,
        LockScreenTypeTiming::default(),
    )
}

#[cfg(test)]
#[path = "lock_screen_unlock_tests.rs"]
mod tests;
