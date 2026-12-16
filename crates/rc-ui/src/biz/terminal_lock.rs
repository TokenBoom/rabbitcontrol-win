//! 远程终端锁屏系统密码门禁状态机（GUI-free，对齐 macOS `terminal-events.js` + `tools_terminal.rs`）。
//!
//! 保障：
//! - 严格校验 `(session_gen, unlock_seq, device_key)`，杜绝后台 DPAPI 解密回传跨会话错发；
//! - 每次锁定周期至多静默自动解锁 1 次（`auto_attempted`），杜绝失败风暴；
//! - 修复旧版 `retry_after_secs.checked_sub(1)` 吞掉 1 秒冷却的缺陷，按 tick 精确倒计时；
//! - 待记忆密码经 `Zeroizing<String>` 持有，仅在 `TerminalUnlockResult { ok: true }` 时落盘，
//!   取消/失败/切会话/清除密码时立即擦除。

use zeroize::Zeroizing;

/// 每秒对应的 UI tick 数（50ms/tick）。
const TICKS_PER_SECOND: u64 = 20;

/// 锁屏密码最大字节长度（与 macOS `tools_terminal.rs:242` 一致）。
pub const MAX_LOCK_PASSWORD_BYTES: usize = 512;

/// 锁屏状态机更新结果提示。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LockStateTransition {
    /// 从「未锁/已解锁」新进入「锁屏拦截」态：UI 需关闭重命名/字体弹窗并清空输入队列。
    pub newly_locked: bool,
    /// 从「锁屏拦截」新进入「已放行」态：UI 需刷新会话列表并按需重附着。
    pub newly_unlocked: bool,
    /// 是否需要发起后台 DPAPI 查询 `has_saved_password`。
    pub query_saved_password: Option<(u64, u64, String)>,
    /// 解锁成功后需要异步落盘的 `(device_key, password)`。
    pub persist_password: Option<(String, Zeroizing<String>)>,
}

/// 终端锁屏门禁状态机。
#[derive(Debug, Default)]
pub struct TerminalLockState {
    pub required: bool,
    pub unlocked: bool,
    pub username: String,
    pub device_key: String,
    pub has_saved_password: bool,
    pub submitting: bool,
    pub auto_attempted: bool,
    pub auto_in_flight: bool,
    pub show_password: bool,
    pub error_message: String,
    pub session_gen: u64,
    pub unlock_seq: u64,
    cooldown_until_tick: Option<u64>,
    pending_remember: Option<(String, Zeroizing<String>)>,
}

impl TerminalLockState {
    pub fn new() -> Self {
        Self::default()
    }

    /// 是否正被锁屏门禁阻挡（未通过系统密码验证）。
    pub fn is_blocking(&self) -> bool {
        self.required && !self.unlocked
    }

    /// 当前剩余冷却秒数（向上取整，0 = 无冷却）。
    pub fn remaining_cooldown_secs(&self, now_tick: u64) -> u64 {
        let Some(until) = self.cooldown_until_tick else {
            return 0;
        };
        if now_tick >= until {
            return 0;
        }
        (until - now_tick).div_ceil(TICKS_PER_SECOND)
    }

    /// 每次 tick 推进：冷却到期自动清零，返回是否需要刷新倒计时 UI。
    pub fn on_tick(&mut self, now_tick: u64) -> bool {
        let Some(until) = self.cooldown_until_tick else {
            return false;
        };
        if now_tick >= until {
            self.cooldown_until_tick = None;
            self.error_message.clear();
            return true;
        }
        // 每 10 ticks（500ms）刷新一次倒计时按钮文案，对齐 macOS `500ms` 间隔
        (until - now_tick).is_multiple_of(10)
    }

    /// 会话切换、断开或重连开始时复位门禁态并递增 `session_gen` / `unlock_seq` 废弃在途异步任务。
    pub fn reset_for_session(&mut self, device_key: String) {
        self.session_gen = self.session_gen.wrapping_add(1);
        self.unlock_seq = self.unlock_seq.wrapping_add(1);
        self.required = false;
        self.unlocked = false;
        self.username.clear();
        self.device_key = device_key.trim().to_string();
        self.has_saved_password = false;
        self.submitting = false;
        self.auto_attempted = false;
        self.auto_in_flight = false;
        self.show_password = false;
        self.error_message.clear();
        self.cooldown_until_tick = None;
        self.clear_pending_remember();
    }

    /// 立即擦除内存中的待记忆密码。
    pub fn clear_pending_remember(&mut self) {
        self.pending_remember = None;
    }

    /// 收到远端 `SessionUpdate::TerminalLockState`。
    pub fn apply_remote_lock_state(
        &mut self,
        now_tick: u64,
        required: bool,
        unlocked: bool,
        username: Option<String>,
        retry_after_secs: u64,
    ) -> LockStateTransition {
        let was_blocking = self.is_blocking();
        self.required = required;
        self.unlocked = unlocked;
        self.username = username
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
            .unwrap_or_default();
        let now_blocking = self.is_blocking();
        if retry_after_secs > 0 {
            self.set_cooldown(now_tick, retry_after_secs);
            self.error_message = "尝试次数过多，请稍后再试".to_string();
            if self.auto_in_flight {
                // 冷却期中止在途自动解锁并递增代次，绝不残留 auto_in_flight 死锁手动提交
                self.auto_in_flight = false;
                self.unlock_seq = self.unlock_seq.wrapping_add(1);
            }
        }
        if !now_blocking {
            self.unlock_seq = self.unlock_seq.wrapping_add(1);
            self.submitting = false;
            self.auto_attempted = false;
            self.auto_in_flight = false;
            self.show_password = false;
            self.error_message.clear();
            self.cooldown_until_tick = None;
            self.clear_pending_remember();
        } else if !was_blocking {
            // 仅在新进入锁屏周期时递增代次并触发一次已保存密码查询，杜绝重复推送引发 DPAPI 风暴或误杀在途 auto_in_flight
            self.unlock_seq = self.unlock_seq.wrapping_add(1);
            self.auto_in_flight = false;
        }
        let query_saved_password = if !was_blocking && now_blocking && !self.device_key.is_empty() {
            Some((self.session_gen, self.unlock_seq, self.device_key.clone()))
        } else {
            None
        };
        LockStateTransition {
            newly_locked: !was_blocking && now_blocking,
            newly_unlocked: was_blocking && !now_blocking,
            query_saved_password,
            persist_password: None,
        }
    }

    /// 收到后台查询「本机是否保存了该设备密码」的结果，返回是否应触发静默自动解锁 `(session_gen, unlock_seq, device_key)`。
    pub fn on_saved_password_checked(
        &mut self,
        now_tick: u64,
        session_gen: u64,
        unlock_seq: u64,
        has_saved: bool,
        client_locked: bool,
        session_ready_for_unlock: bool,
    ) -> Option<(u64, u64, String)> {
        if session_gen != self.session_gen || unlock_seq != self.unlock_seq {
            return None;
        }
        self.has_saved_password = has_saved;
        self.try_begin_auto_unlock(now_tick, client_locked, session_ready_for_unlock)
    }

    /// 判断并开始一次静默自动解锁（每周期至多 1 次）。
    pub fn try_begin_auto_unlock(
        &mut self,
        now_tick: u64,
        client_locked: bool,
        session_ready_for_unlock: bool,
    ) -> Option<(u64, u64, String)> {
        if !session_ready_for_unlock
            || client_locked
            || !self.is_blocking()
            || !self.has_saved_password
            || self.auto_attempted
            || self.auto_in_flight
            || self.submitting
            || self.remaining_cooldown_secs(now_tick) > 0
            || self.device_key.is_empty()
        {
            return None;
        }
        self.auto_attempted = true;
        self.auto_in_flight = true;
        self.clear_pending_remember();
        self.unlock_seq = self.unlock_seq.wrapping_add(1);
        self.error_message.clear();
        Some((self.session_gen, self.unlock_seq, self.device_key.clone()))
    }

    /// 收到后台 DPAPI 读取密码结果；仅在代次、归属与冷却均满足时返回待发给远端的 `(password, username)`。
    #[allow(clippy::too_many_arguments)]
    pub fn on_auto_unlock_loaded(
        &mut self,
        now_tick: u64,
        session_gen: u64,
        unlock_seq: u64,
        device_key: &str,
        client_locked: bool,
        session_ready_for_unlock: bool,
        loaded: Result<Option<Zeroizing<String>>, String>,
    ) -> Option<(Zeroizing<String>, Option<String>)> {
        if session_gen != self.session_gen
            || unlock_seq != self.unlock_seq
            || !self.auto_in_flight
            || device_key != self.device_key
        {
            return None;
        }
        if !session_ready_for_unlock
            || client_locked
            || !self.is_blocking()
            || self.remaining_cooldown_secs(now_tick) > 0
        {
            self.auto_in_flight = false;
            return None;
        }
        match loaded {
            Ok(Some(pw)) if !pw.is_empty() && pw.len() <= MAX_LOCK_PASSWORD_BYTES => {
                let user = (!self.username.is_empty()).then(|| self.username.clone());
                Some((pw, user))
            }
            Ok(_) => {
                self.auto_in_flight = false;
                self.has_saved_password = false;
                None
            }
            Err(_) => {
                self.auto_in_flight = false;
                None
            }
        }
    }

    /// 手动提交密码校验：校验输入、记下可选待落盘副本并递增 `unlock_seq`。
    pub fn prepare_manual_submit(
        &mut self,
        now_tick: u64,
        password: String,
        manual_username: Option<String>,
        remember: bool,
    ) -> Result<(Zeroizing<String>, Option<String>), String> {
        let password = Zeroizing::new(password);
        if !self.is_blocking() || self.submitting || self.auto_in_flight {
            return Err(String::new());
        }
        let rem = self.remaining_cooldown_secs(now_tick);
        if rem > 0 {
            let msg = "验证过于频繁，请稍后再试".to_string();
            self.error_message = msg.clone();
            return Err(msg);
        }
        if password.is_empty() {
            let msg = "请输入被控端系统登录密码".to_string();
            self.error_message = msg.clone();
            return Err(msg);
        }
        if password.len() > MAX_LOCK_PASSWORD_BYTES {
            let msg = "系统密码长度不能超过 512 字节".to_string();
            self.error_message = msg.clone();
            return Err(msg);
        }
        let clean_user = if self.username.is_empty() {
            let trimmed = manual_username
                .map(|u| u.trim().to_string())
                .filter(|u| !u.is_empty());
            if trimmed.is_none() {
                let msg = "当前处于登录界面，请输入系统用户名".to_string();
                self.error_message = msg.clone();
                return Err(msg);
            }
            trimmed
        } else {
            None
        };

        if remember && !self.device_key.is_empty() {
            self.pending_remember = Some((self.device_key.clone(), password.clone()));
        } else {
            self.clear_pending_remember();
        }
        self.submitting = true;
        self.auto_in_flight = false;
        self.unlock_seq = self.unlock_seq.wrapping_add(1);
        self.error_message.clear();
        Ok((password, clean_user))
    }

    /// 发送解锁命令同步失败时回滚。
    pub fn on_submit_send_err(&mut self, err: String) {
        self.submitting = false;
        self.auto_in_flight = false;
        self.clear_pending_remember();
        self.error_message = err;
    }

    /// 收到远端 `SessionUpdate::TerminalUnlockResult`。
    pub fn apply_unlock_result(
        &mut self,
        now_tick: u64,
        ok: bool,
        error: Option<String>,
        retry_after_secs: u64,
    ) -> LockStateTransition {
        let was_auto = self.auto_in_flight;
        let was_blocking = self.is_blocking();
        self.unlock_seq = self.unlock_seq.wrapping_add(1);
        self.submitting = false;
        self.auto_in_flight = false;
        if retry_after_secs > 0 {
            self.set_cooldown(now_tick, retry_after_secs);
        }
        if ok {
            self.required = false;
            self.unlocked = true;
            self.auto_attempted = false;
            self.show_password = false;
            self.error_message.clear();
            self.cooldown_until_tick = None;
            let persist_password = self.pending_remember.take();
            if persist_password.is_some() {
                self.has_saved_password = true;
            }
            LockStateTransition {
                newly_locked: false,
                newly_unlocked: was_blocking,
                query_saved_password: None,
                persist_password,
            }
        } else {
            self.clear_pending_remember();
            if was_auto {
                self.has_saved_password = false;
                self.error_message = "已保存的系统密码已失效，请重新输入".to_string();
            } else {
                self.error_message = error
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "系统密码错误，请重试".to_string());
            }
            LockStateTransition::default()
        }
    }

    /// 清除本机已保存密码后同步本地状态。
    pub fn on_saved_password_cleared(&mut self) {
        self.has_saved_password = false;
        self.clear_pending_remember();
    }

    fn set_cooldown(&mut self, now_tick: u64, secs: u64) {
        if secs == 0 {
            self.cooldown_until_tick = None;
        } else {
            self.cooldown_until_tick =
                Some(now_tick.saturating_add(secs.saturating_mul(TICKS_PER_SECOND)));
        }
    }
}

#[cfg(test)]
#[path = "terminal_lock_tests.rs"]
mod tests;
