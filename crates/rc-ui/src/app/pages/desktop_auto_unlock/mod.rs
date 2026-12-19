//! 被控端登录密码保存与自动解锁编排（对齐 macOS `commands/auto_unlock.rs` 与 `device-auto-unlock.js`）。
//!
//! 本模块负责会话级状态机、S1 可取消自动解锁横幅与 S2 安全盾解锁卡片；
//! 设备信息弹窗密码管理、在线校验与级联清理位于同目录 `device_info_ui.rs`。

#![deny(unsafe_code)]

mod device_info_ui;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use rc_client_core::auto_unlock::{
    canonical_device_cred_key, AutoDesktopUnlockAction, AutoDesktopUnlockContext,
    AutoDesktopUnlockMachine, AutoDesktopUnlockPhase, AutoDesktopUnlockSurface,
};
use rc_client_core::display_ctrl::DesktopUnlockPrivacyConfig;
use rc_win32core::terminal_cred::MAX_TERMINAL_PASSWORD_BYTES;
use windows::core::{Result, HSTRING};
use windows::UI::Xaml::Controls::Primitives::ToggleButton;
use windows::UI::Xaml::Controls::{ContentControl, Control, PasswordBox, TextBox};
use zeroize::Zeroizing;

use crate::app::actions::{AutoUnlockEvent, Event};
use crate::app::App;
use crate::biz::session::{self as sess, SessionView};

/// 50ms/tick → 20 ticks/秒。
pub(super) const TICKS_PER_SECOND: u64 = 20;
/// 在线密码校验超时（8 秒 = 160 ticks，与 macOS 端一致）。
pub(super) const PASSWORD_VERIFY_TIMEOUT_TICKS: u64 = 8 * TICKS_PER_SECOND;

/// 设备信息弹窗在途在线密码校验上下文（密码经 `Zeroizing` 托管）。
pub(crate) struct PendingPasswordVerify {
    pub(crate) seq: u64,
    pub(crate) device_key: String,
    pub(crate) password: Zeroizing<String>,
    pub(crate) preserve_toggle_if_editing: bool,
    pub(crate) deadline_tick: u64,
}

/// Windows 控制端桌面自动解锁与已保存密码 UI 聚合状态。
pub(crate) struct DesktopAutoUnlockUiState {
    pub(crate) machine: AutoDesktopUnlockMachine,
    pub(crate) session_gen: u64,
    pub(crate) load_seq: u64,
    pub(crate) cred_clear_epoch: u64,
    pub(crate) canceled_auto_unlock_replies: u32,
    pub(crate) orphaned_verify_replies: u32,
    pub(crate) session_has_saved_password: bool,
    pub(crate) session_screen_state_confirmed: bool,
    pub(crate) session_host_locked: bool,
    pub(crate) session_login_window: bool,
    pub(crate) session_supports_unlock: bool,
    pub(crate) session_username: Option<String>,
    pub(crate) session_unlock_cooldown_until_tick: Option<u64>,
    pub(crate) pending_manual_remember: Option<(String, Zeroizing<String>)>,
    pub(crate) pending_saved_unlock_manual: bool,
    pub(crate) device_info_seq: u64,
    pub(crate) device_info_device_key: Option<String>,
    pub(crate) device_info_has_saved: bool,
    pub(crate) device_info_editor_open: bool,
    pub(crate) device_info_busy: bool,
    pub(crate) device_info_toggle_suppress: Arc<AtomicBool>,
    pub(crate) pending_password_verify: Option<PendingPasswordVerify>,
}

impl Default for DesktopAutoUnlockUiState {
    fn default() -> Self {
        Self {
            machine: AutoDesktopUnlockMachine::new(0),
            session_gen: 0,
            load_seq: 0,
            cred_clear_epoch: 0,
            canceled_auto_unlock_replies: 0,
            orphaned_verify_replies: 0,
            session_has_saved_password: false,
            session_screen_state_confirmed: false,
            session_host_locked: false,
            session_login_window: false,
            session_supports_unlock: false,
            session_username: None,
            session_unlock_cooldown_until_tick: None,
            pending_manual_remember: None,
            pending_saved_unlock_manual: false,
            device_info_seq: 0,
            device_info_device_key: None,
            device_info_has_saved: false,
            device_info_editor_open: false,
            device_info_busy: false,
            device_info_toggle_suppress: Arc::new(AtomicBool::new(false)),
            pending_password_verify: None,
        }
    }
}

impl App {
    /// 统一分派来自后台 DPAPI 工作线程的自动解锁回调事件。
    pub(crate) fn handle_auto_unlock_event(&mut self, event: AutoUnlockEvent) -> Result<()> {
        match event {
            AutoUnlockEvent::CredChecked {
                session_gen,
                clear_epoch,
                has_saved,
            } => self.on_auto_unlock_cred_checked(session_gen, clear_epoch, has_saved),
            AutoUnlockEvent::CredLoaded {
                session_gen,
                load_seq,
                manual_trigger,
                result,
            } => self.on_auto_unlock_cred_loaded(session_gen, load_seq, manual_trigger, result),
            AutoUnlockEvent::CredSaved {
                device_key,
                enable_pref,
                clear_epoch,
                from_device_info_seq,
                result,
            } => self.on_auto_unlock_cred_saved(
                device_key,
                enable_pref,
                clear_epoch,
                from_device_info_seq,
                result,
            ),
            AutoUnlockEvent::CredDeleted {
                device_key,
                from_device_info_seq,
                result,
            } => self.on_auto_unlock_cred_deleted(device_key, from_device_info_seq, result),
            AutoUnlockEvent::DeviceInfoCredChecked {
                seq,
                clear_epoch,
                device_key,
                has_saved,
            } => self.on_device_info_cred_checked(seq, clear_epoch, device_key, has_saved),
            AutoUnlockEvent::AllCredsCleared {
                user_triggered,
                result,
            } => self.on_all_device_creds_cleared(user_triggered, result),
        }
    }

    /// 50ms 主循环心跳：检查在线密码校验超时与解锁冷却到期。
    pub(crate) fn tick_desktop_auto_unlock(&mut self) {
        if let Some(pending) = self.auto_unlock.pending_password_verify.as_ref() {
            if self.tick >= pending.deadline_tick {
                let expired_seq = pending.seq;
                self.discard_pending_password_verify(true);
                if expired_seq == self.auto_unlock.device_info_seq {
                    self.auto_unlock.device_info_busy = false;
                    let _ = self
                        .set_device_info_auto_unlock_error("在线校验超时，请检查网络连接后重试");
                    let _ = self.sync_device_info_auto_unlock_ui();
                }
            }
        }
        if let Some(until) = self.auto_unlock.session_unlock_cooldown_until_tick {
            if self.tick >= until {
                self.auto_unlock.session_unlock_cooldown_until_tick = None;
                self.evaluate_desktop_auto_unlock();
            }
        }
    }

    /// 新会话建立时重置自动解锁状态机、清空复用窗口的旧输入并异步查询 DPAPI 密码存在性。
    pub(crate) fn on_auto_unlock_session_started(&mut self, target_id: &str) {
        self.auto_unlock.session_gen = self.auto_unlock.session_gen.wrapping_add(1).max(1);
        self.auto_unlock.load_seq = self.auto_unlock.load_seq.wrapping_add(1).max(1);
        self.auto_unlock
            .machine
            .reset_for_new_session(self.auto_unlock.session_gen);
        self.auto_unlock.canceled_auto_unlock_replies = 0;
        self.auto_unlock.orphaned_verify_replies = 0;
        self.auto_unlock.session_has_saved_password = false;
        self.auto_unlock.session_screen_state_confirmed = false;
        self.auto_unlock.session_host_locked = false;
        self.auto_unlock.session_login_window = false;
        self.auto_unlock.session_supports_unlock = false;
        self.auto_unlock.session_username = None;
        self.auto_unlock.session_unlock_cooldown_until_tick = None;
        self.auto_unlock.pending_manual_remember = None;
        self.auto_unlock.pending_saved_unlock_manual = false;
        self.abort_pending_password_verify_if_active_disconnected();
        self.reset_desktop_unlock_card_inputs();
        let _ = self.sync_auto_unlock_banner();
        self.spawn_session_has_saved_password_check(target_id);
    }

    /// 会话进入自动重连（`SessionUpdate::Reconnecting`）：推进代次、清空在途回执计数并重查 DPAPI 存在性。
    pub(crate) fn on_auto_unlock_session_reconnecting(&mut self) {
        self.auto_unlock.session_gen = self.auto_unlock.session_gen.wrapping_add(1).max(1);
        self.auto_unlock.load_seq = self.auto_unlock.load_seq.wrapping_add(1).max(1);
        self.auto_unlock
            .machine
            .on_reconnected(self.auto_unlock.session_gen);
        self.auto_unlock.canceled_auto_unlock_replies = 0;
        self.auto_unlock.orphaned_verify_replies = 0;
        self.auto_unlock.session_screen_state_confirmed = false;
        self.auto_unlock.session_host_locked = false;
        self.auto_unlock.session_login_window = false;
        self.auto_unlock.session_supports_unlock = false;
        self.auto_unlock.session_username = None;
        self.auto_unlock.pending_manual_remember = None;
        self.auto_unlock.pending_saved_unlock_manual = false;
        self.abort_pending_password_verify_if_active_disconnected();
        let _ = self.sync_auto_unlock_banner();
        if let Some(target_id) = self.session.as_ref().map(|s| s.target_id.clone()) {
            self.spawn_session_has_saved_password_check(&target_id);
        }
    }

    /// 会话结束、关闭或拨号取消：递增代次淘汰在途 DPAPI 回调，擦除待记忆密码、旧输入与横幅。
    pub(crate) fn on_auto_unlock_session_ended(&mut self) {
        self.auto_unlock.session_gen = self.auto_unlock.session_gen.wrapping_add(1).max(1);
        self.auto_unlock.load_seq = self.auto_unlock.load_seq.wrapping_add(1).max(1);
        self.auto_unlock
            .machine
            .reset_for_new_session(self.auto_unlock.session_gen);
        self.auto_unlock.canceled_auto_unlock_replies = 0;
        self.auto_unlock.orphaned_verify_replies = 0;
        self.auto_unlock.session_has_saved_password = false;
        self.auto_unlock.session_screen_state_confirmed = false;
        self.auto_unlock.session_host_locked = false;
        self.auto_unlock.session_login_window = false;
        self.auto_unlock.session_supports_unlock = false;
        self.auto_unlock.session_username = None;
        self.auto_unlock.session_unlock_cooldown_until_tick = None;
        self.auto_unlock.pending_manual_remember = None;
        self.auto_unlock.pending_saved_unlock_manual = false;
        self.abort_pending_password_verify_if_active_disconnected();
        self.reset_desktop_unlock_card_inputs();
        let _ = self.sync_auto_unlock_banner();
    }

    /// 用户主动在会话内点击「立即锁屏」：标记会话内已锁屏，禁止后续自动重新解锁。
    pub(crate) fn on_auto_unlock_user_locked_remote(&mut self) {
        self.auto_unlock.machine.on_user_locked_remote_screen();
        let _ = self.sync_auto_unlock_banner();
    }

    /// 消费 `SessionUpdate::HostScreenState` 刷新屏幕锁屏与解锁能力字段（评估由主循环在 `session_view` 迁移后统一触发）。
    pub(crate) fn record_auto_unlock_host_screen_state(
        &mut self,
        locked: bool,
        login_window: bool,
        supports_desktop_unlock: bool,
        username: Option<String>,
    ) {
        self.auto_unlock.session_screen_state_confirmed = true;
        self.auto_unlock.session_host_locked = locked;
        self.auto_unlock.session_login_window = login_window;
        self.auto_unlock.session_supports_unlock = supports_desktop_unlock;
        self.auto_unlock.session_username = username;
    }

    /// 旧版被控端未推初始未锁 `HostScreenState` 时的兜底确认。
    pub(crate) fn record_auto_unlock_terminal_lock_hint(&mut self, required: bool, unlocked: bool) {
        if !required && unlocked && !self.auto_unlock.session_screen_state_confirmed {
            self.auto_unlock.session_screen_state_confirmed = true;
            self.auto_unlock.session_host_locked = false;
        }
    }

    /// 收到当前会话设备 DPAPI 密码存在性查询结果。
    pub(crate) fn on_auto_unlock_cred_checked(
        &mut self,
        session_gen: u64,
        clear_epoch: u64,
        has_saved: bool,
    ) -> Result<()> {
        if session_gen != self.auto_unlock.session_gen
            || clear_epoch != self.auto_unlock.cred_clear_epoch
        {
            return Ok(());
        }
        self.auto_unlock.session_has_saved_password = has_saved;
        self.evaluate_desktop_auto_unlock();
        self.sync_desktop_unlock_card()
    }

    fn spawn_session_has_saved_password_check(&self, target_id: &str) {
        let sgen = self.auto_unlock.session_gen;
        let clear_epoch = self.auto_unlock.cred_clear_epoch;
        let events = self.sender();
        self.device_cred
            .has(target_id, Some(target_id), move |has_saved| {
                events.send(Event::AutoUnlock(AutoUnlockEvent::CredChecked {
                    session_gen: sgen,
                    clear_epoch,
                    has_saved,
                }));
            });
    }

    fn build_auto_unlock_context(&self) -> Option<(String, AutoDesktopUnlockContext)> {
        let active = self.session.as_ref()?;
        let connected = active.handle.is_running()
            && matches!(self.session_view, SessionView::Negotiated { .. });
        if !connected {
            return None;
        }
        let target_id = active.target_id.clone();
        let canonical_key = canonical_device_cred_key(&target_id, Some(&target_id))?;
        let surface = if !active.tools_only {
            AutoDesktopUnlockSurface::Desktop
        } else if self.window_mode.is_picker_open() || self.window_mode.has_active_windows() {
            AutoDesktopUnlockSurface::WindowMode
        } else {
            AutoDesktopUnlockSurface::ToolsOnly
        };
        let is_owner = self.is_device_in_my_account(&canonical_key);
        let auto_unlock_enabled = {
            let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
            prefs.auto_unlock_for_device(&canonical_key)
        };
        let cooldown_active = self
            .auto_unlock
            .session_unlock_cooldown_until_tick
            .is_some_and(|until| self.tick < until);

        let ctx = AutoDesktopUnlockContext {
            client_locked: self.client_lock.locked,
            authenticated: self.logged_in && is_owner,
            watch_only: active.watch_only,
            surface,
            screen_state_confirmed: self.auto_unlock.session_screen_state_confirmed,
            screen_locked: self.auto_unlock.session_host_locked,
            login_window: self.auto_unlock.session_login_window,
            supports_desktop_unlock: self.auto_unlock.session_supports_unlock,
            auto_unlock_enabled,
            has_saved_password: self.auto_unlock.session_has_saved_password,
            manual_in_flight: self.desktop_unlock_in_flight,
            cooldown_active,
        };
        Some((target_id, ctx))
    }

    /// 评估当前会话是否应触发一次自动解锁（或在远端已解锁时清理在途横幅）。
    pub(crate) fn evaluate_desktop_auto_unlock(&mut self) {
        let prev_phase = self.auto_unlock.machine.phase();
        let Some((target_id, ctx)) = self.build_auto_unlock_context() else {
            return;
        };

        let decision = self.auto_unlock.machine.evaluate(&ctx);
        let next_phase = self.auto_unlock.machine.phase();

        match decision {
            AutoDesktopUnlockAction::StartAutoUnlock { handle_gen, seq } => {
                let events = self.sender();
                let _ = self.sync_auto_unlock_banner();
                let _ = self.sync_desktop_unlock_card();
                self.device_cred
                    .load(&target_id, Some(&target_id), move |result| {
                        events.send(Event::AutoUnlock(AutoUnlockEvent::CredLoaded {
                            session_gen: handle_gen,
                            load_seq: seq,
                            manual_trigger: false,
                            result,
                        }));
                    });
            }
            AutoDesktopUnlockAction::None => {
                if prev_phase != AutoDesktopUnlockPhase::Idle
                    && next_phase == AutoDesktopUnlockPhase::Idle
                {
                    let _ = self.sync_auto_unlock_banner();
                    let _ = self.sync_desktop_unlock_card();
                }
            }
        }
    }

    /// 异步 DPAPI 解密回传：同时承接静默自动解锁与 S2「使用已保存密码解锁」。
    pub(crate) fn on_auto_unlock_cred_loaded(
        &mut self,
        session_gen: u64,
        load_seq: u64,
        manual_trigger: bool,
        result: std::result::Result<Option<Zeroizing<String>>, String>,
    ) -> Result<()> {
        if manual_trigger {
            if session_gen != self.auto_unlock.session_gen || load_seq != self.auto_unlock.load_seq
            {
                return Ok(());
            }
            return self.finish_manual_saved_password_unlock(result);
        }

        if session_gen != self.auto_unlock.machine.handle_gen() {
            return Ok(());
        }

        let Some((_, ctx)) = self.build_auto_unlock_context() else {
            self.auto_unlock
                .machine
                .on_dispatch_aborted(session_gen, load_seq);
            self.sync_auto_unlock_banner()?;
            return self.sync_desktop_unlock_card();
        };

        let password = match result {
            Ok(Some(pw)) if !pw.is_empty() && pw.len() <= MAX_TERMINAL_PASSWORD_BYTES => pw,
            Ok(_) => {
                self.auto_unlock.session_has_saved_password = false;
                self.auto_unlock
                    .machine
                    .on_dispatch_aborted(session_gen, load_seq);
                self.sync_auto_unlock_banner()?;
                return self.sync_desktop_unlock_card();
            }
            Err(err) => {
                tracing::warn!("[auto-unlock] 读取本机 DPAPI 密码失败：{err}");
                self.auto_unlock
                    .machine
                    .on_dispatch_aborted(session_gen, load_seq);
                self.sync_auto_unlock_banner()?;
                return self.sync_desktop_unlock_card();
            }
        };

        if !self
            .auto_unlock
            .machine
            .try_commit_dispatch(session_gen, load_seq, &ctx)
        {
            // 必须显式收敛 LoadingCredential，避免异步读凭据期间门禁变更导致横幅与解锁按钮永久锁死
            self.auto_unlock
                .machine
                .on_dispatch_aborted(session_gen, load_seq);
            self.sync_auto_unlock_banner()?;
            return self.sync_desktop_unlock_card();
        }

        let privacy_cfg = self.build_auto_unlock_privacy_cfg();
        let username = self.auto_unlock.session_username.clone();
        let submitted = self.session.as_ref().map(|active| {
            active
                .handle
                .submit_desktop_unlock(password.to_string(), username, privacy_cfg)
        });
        drop(password);

        match submitted {
            Some(Ok(())) => {
                self.sync_auto_unlock_banner()?;
                self.sync_desktop_unlock_card()
            }
            Some(Err(err)) => {
                tracing::warn!("[auto-unlock] 下发自动解锁请求失败：{err}");
                self.auto_unlock
                    .machine
                    .on_dispatch_aborted(session_gen, load_seq);
                self.sync_auto_unlock_banner()?;
                self.sync_desktop_unlock_card()
            }
            None => {
                self.auto_unlock
                    .machine
                    .on_dispatch_aborted(session_gen, load_seq);
                self.sync_auto_unlock_banner()?;
                self.sync_desktop_unlock_card()
            }
        }
    }

    /// 用户点击 S1 自动解锁横幅上的「取消」按钮。
    pub(crate) fn on_cancel_auto_unlock(&mut self) -> Result<()> {
        let outcome = self.auto_unlock.machine.on_cancel_auto_unlock();
        self.auto_unlock.load_seq = self.auto_unlock.load_seq.wrapping_add(1).max(1);
        if outcome.should_send_wire_cancel {
            self.auto_unlock.canceled_auto_unlock_replies = self
                .auto_unlock
                .canceled_auto_unlock_replies
                .saturating_add(1);
            if let Some(active) = self.session.as_ref() {
                active.handle.cancel_desktop_unlock();
            }
        }
        self.sync_auto_unlock_banner()?;
        self.sync_desktop_unlock_card()?;
        if outcome.was_in_flight {
            self.show_session_toast("已取消自动解锁")?;
        }
        Ok(())
    }

    /// S1 自动解锁横幅显隐与文案同步。
    pub(crate) fn sync_auto_unlock_banner(&self) -> Result<()> {
        if self.session_host.is_none() {
            return Ok(());
        }
        let visible = self.auto_unlock.machine.is_auto_in_flight();
        self.set_visible("SessionAutoUnlockBanner", visible)?;
        if visible {
            let text = match self.auto_unlock.machine.phase() {
                AutoDesktopUnlockPhase::LoadingCredential => "正在读取本机已保存密码…",
                AutoDesktopUnlockPhase::AwaitingHostResult => "正在使用已保存密码自动解锁…",
                AutoDesktopUnlockPhase::Idle => "",
            };
            self.label("SessionAutoUnlockText", text)?;
        }
        Ok(())
    }

    /// 重置复用会话窗口中 S2 解锁卡片的旧输入与勾选状态，防止跨设备泄漏。
    pub(super) fn reset_desktop_unlock_card_inputs(&self) {
        if self.session_host.is_none() {
            return;
        }
        if let Some(box_) = self.find_opt::<TextBox>("SecUnlockUser") {
            let _ = box_.SetText(HSTRING::new());
        }
        if let Some(box_) = self.find_opt::<PasswordBox>("SecUnlockPassword") {
            let _ = box_.SetPassword(HSTRING::new());
        }
        let _ = self.set_checked_named("SecUnlockRememberCheck", false);
        let _ = self.label("SecUnlockStatus", "");
        let _ = self.set_visible("SecUnlockStatus", false);
    }

    /// S2 安全盾：解锁卡片的显隐与状态（打开浮层、收到解锁回执、会话状态变化时同步）。
    pub(crate) fn sync_desktop_unlock_card(&mut self) -> Result<()> {
        if self.session_host.is_none() {
            return Ok(());
        }
        let caps = self.host_unlock_caps.clone();
        let watch_only = self.session.as_ref().is_some_and(|s| s.watch_only);
        let show = !watch_only
            && self.session.as_ref().is_some_and(|s| s.handle.is_running())
            && caps.as_ref().is_some_and(|c| c.supports && !c.login_window);
        self.set_visible("SecUnlockPanel", show)?;
        if !show {
            return Ok(());
        }
        if let Some(box_) = self.find_opt::<TextBox>("SecUnlockUser") {
            let empty = box_.Text().map(|t| t.is_empty()).unwrap_or(true);
            if empty {
                if let Some(name) = caps.as_ref().and_then(|c| c.username.clone()) {
                    box_.SetText(HSTRING::from(&name))?;
                }
            }
        }
        let saved_privacy_mode = self.prefs.lock().unwrap().privacy_mode.clone();
        let norm_saved_mode = sess::normalize_privacy_mode(&saved_privacy_mode);
        if !self.unlock_privacy_default_init {
            let default_checked = norm_saved_mode != "off";
            let _ = self.set_checked_named("SecUnlockPrivacyCheck", default_checked);
            self.unlock_privacy_default_init = true;
        }
        if let Some(check) = self.find_opt::<ContentControl>("SecUnlockPrivacyCheck") {
            let label = if norm_saved_mode == "black" {
                "解锁后立即开启黑屏防窥"
            } else {
                "解锁后立即开启隐私屏保"
            };
            if let Ok(text) = windows::Foundation::PropertyValue::CreateString(HSTRING::from(label))
            {
                let _ = check.SetContent(&text);
            }
        }
        if let Some(remember_ctrl) = self.find_opt::<Control>("SecUnlockRememberCheck") {
            remember_ctrl.SetIsEnabled(!self.client_lock.locked)?;
        }
        if self.client_lock.locked {
            let _ = self.set_checked_named("SecUnlockRememberCheck", false);
        }
        let any_in_flight =
            self.desktop_unlock_in_flight || self.auto_unlock.machine.is_auto_in_flight();
        if let Some(control) = self.find_opt::<Control>("SecUnlockSubmit") {
            control.SetIsEnabled(!any_in_flight)?;
        }
        let show_use_saved =
            self.auto_unlock.session_has_saved_password && !self.client_lock.locked;
        self.set_visible("SecUnlockUseSavedBtn", show_use_saved)?;
        if let Some(control) = self.find_opt::<Control>("SecUnlockUseSavedBtn") {
            control.SetIsEnabled(!any_in_flight && show_use_saved)?;
        }
        Ok(())
    }

    /// S2 安全盾：提交本人自控的手动远程密码解锁（可选勾选记住密码并开启自动解锁）。
    pub(crate) fn on_desktop_unlock_submit(&mut self) -> Result<()> {
        if !self.session.as_ref().is_some_and(|s| s.handle.is_running()) {
            return Ok(());
        }
        if self.desktop_unlock_in_flight || self.auto_unlock.machine.is_auto_in_flight() {
            return self.show_session_toast("正在解锁被控端桌面，请稍候");
        }
        let (watch_only, target_id, caps) = match self.session.as_ref() {
            Some(active) => (
                active.watch_only,
                active.target_id.clone(),
                self.host_unlock_caps.clone(),
            ),
            None => return Ok(()),
        };
        if watch_only {
            return self.show_session_toast("观看模式下无法远程解锁桌面");
        }
        let Some(caps) = caps else {
            return self.show_session_toast("当前会话不支持远程密码解锁桌面");
        };
        if !caps.supports || caps.login_window {
            return self.show_session_toast(
                "当前会话不支持远程密码解锁桌面（仅限本人账号自控且非登录前界面）",
            );
        }
        let password = Zeroizing::new(
            self.find_opt::<PasswordBox>("SecUnlockPassword")
                .and_then(|box_| box_.Password().ok())
                .map(|text| text.to_string())
                .unwrap_or_default(),
        );
        if password.is_empty() {
            self.set_visible("SecUnlockStatus", true)?;
            return self.label("SecUnlockStatus", "请输入被控端的系统登录密码");
        }
        if password.len() > MAX_TERMINAL_PASSWORD_BYTES {
            self.set_visible("SecUnlockStatus", true)?;
            return self.label("SecUnlockStatus", "系统密码长度不能超过 512 字节");
        }
        let username = self
            .find_opt::<TextBox>("SecUnlockUser")
            .and_then(|box_| box_.Text().ok())
            .map(|text| text.to_string())
            .filter(|text| !text.trim().is_empty());
        let enable_privacy_after = self
            .find_opt::<ToggleButton>("SecUnlockPrivacyCheck")
            .and_then(|cb| cb.IsChecked().ok())
            .and_then(|v| v.Value().ok())
            .unwrap_or(false);
        let remember = !self.client_lock.locked
            && self
                .find_opt::<ToggleButton>("SecUnlockRememberCheck")
                .and_then(|cb| cb.IsChecked().ok())
                .and_then(|v| v.Value().ok())
                .unwrap_or(false);
        let privacy_cfg = self.build_privacy_after_unlock_config(enable_privacy_after);
        if let Some(box_) = self.find_opt::<PasswordBox>("SecUnlockPassword") {
            let _ = box_.SetPassword(HSTRING::new());
        }
        self.set_visible("SecUnlockStatus", true)?;
        self.label("SecUnlockStatus", "正在提交解锁请求…")?;
        let submitted = {
            let Some(active) = self.session.as_ref() else {
                return Ok(());
            };
            active
                .handle
                .submit_desktop_unlock(password.to_string(), username, privacy_cfg)
        };
        match submitted {
            Ok(()) => {
                self.desktop_unlock_in_flight = true;
                self.auto_unlock.pending_saved_unlock_manual = false;
                if remember {
                    if let Some(canonical) = canonical_device_cred_key(&target_id, Some(&target_id))
                    {
                        self.auto_unlock.pending_manual_remember = Some((canonical, password));
                    }
                } else {
                    self.auto_unlock.pending_manual_remember = None;
                }
                self.sync_desktop_unlock_card()
            }
            Err(err) => {
                self.auto_unlock.pending_manual_remember = None;
                self.sync_desktop_unlock_card()?;
                self.label("SecUnlockStatus", &err)
            }
        }
    }

    /// S2 安全盾：用户主动点击「使用已保存密码解锁」。
    pub(crate) fn on_desktop_unlock_with_saved_password(&mut self) -> Result<()> {
        if self.client_lock.locked {
            return self.explain_lock();
        }
        if !self.session.as_ref().is_some_and(|s| s.handle.is_running()) {
            return Ok(());
        }
        if self.desktop_unlock_in_flight || self.auto_unlock.machine.is_auto_in_flight() {
            return self.show_session_toast("正在解锁被控端桌面，请稍候");
        }
        let Some((watch_only, target_id)) = self
            .session
            .as_ref()
            .map(|s| (s.watch_only, s.target_id.clone()))
        else {
            return Ok(());
        };
        if watch_only {
            return self.show_session_toast("观看模式下无法远程解锁桌面");
        }
        if !self
            .host_unlock_caps
            .as_ref()
            .is_some_and(|c| c.supports && !c.login_window)
        {
            return self.show_session_toast("当前会话不支持远程密码解锁桌面");
        }
        self.desktop_unlock_in_flight = true;
        self.auto_unlock.pending_manual_remember = None;
        self.auto_unlock.pending_saved_unlock_manual = true;
        self.auto_unlock.load_seq = self.auto_unlock.load_seq.wrapping_add(1).max(1);
        let sgen = self.auto_unlock.session_gen;
        let lseq = self.auto_unlock.load_seq;
        let events = self.sender();
        self.set_visible("SecUnlockStatus", true)?;
        self.label("SecUnlockStatus", "正在读取已保存密码并解锁…")?;
        self.sync_desktop_unlock_card()?;
        self.device_cred
            .load(&target_id, Some(&target_id), move |result| {
                events.send(Event::AutoUnlock(AutoUnlockEvent::CredLoaded {
                    session_gen: sgen,
                    load_seq: lseq,
                    manual_trigger: true,
                    result,
                }));
            });
        Ok(())
    }

    fn finish_manual_saved_password_unlock(
        &mut self,
        result: std::result::Result<Option<Zeroizing<String>>, String>,
    ) -> Result<()> {
        if !self.desktop_unlock_in_flight || !self.auto_unlock.pending_saved_unlock_manual {
            return Ok(());
        }
        if self.client_lock.locked
            || !self
                .session
                .as_ref()
                .is_some_and(|s| s.handle.is_running() && !s.watch_only)
        {
            self.desktop_unlock_in_flight = false;
            self.auto_unlock.pending_saved_unlock_manual = false;
            return self.sync_desktop_unlock_card();
        }
        let password = match result {
            Ok(Some(pw)) if !pw.is_empty() && pw.len() <= MAX_TERMINAL_PASSWORD_BYTES => pw,
            Ok(_) => {
                self.desktop_unlock_in_flight = false;
                self.auto_unlock.pending_saved_unlock_manual = false;
                self.auto_unlock.session_has_saved_password = false;
                self.set_visible("SecUnlockStatus", true)?;
                self.label("SecUnlockStatus", "未找到已保存的系统密码，请手动输入")?;
                return self.sync_desktop_unlock_card();
            }
            Err(err) => {
                self.desktop_unlock_in_flight = false;
                self.auto_unlock.pending_saved_unlock_manual = false;
                self.set_visible("SecUnlockStatus", true)?;
                self.label("SecUnlockStatus", &format!("读取已保存密码失败：{err}"))?;
                return self.sync_desktop_unlock_card();
            }
        };
        let username = self
            .find_opt::<TextBox>("SecUnlockUser")
            .and_then(|box_| box_.Text().ok())
            .map(|text| text.to_string())
            .filter(|text| !text.trim().is_empty())
            .or_else(|| self.auto_unlock.session_username.clone());
        let enable_privacy_after = self
            .find_opt::<ToggleButton>("SecUnlockPrivacyCheck")
            .and_then(|cb| cb.IsChecked().ok())
            .and_then(|v| v.Value().ok())
            .unwrap_or(false);
        let privacy_cfg = self.build_privacy_after_unlock_config(enable_privacy_after);
        let submitted = self.session.as_ref().map(|active| {
            active
                .handle
                .submit_desktop_unlock(password.to_string(), username, privacy_cfg)
        });
        drop(password);
        match submitted {
            Some(Ok(())) => self.sync_desktop_unlock_card(),
            Some(Err(err)) => {
                self.desktop_unlock_in_flight = false;
                self.auto_unlock.pending_saved_unlock_manual = false;
                self.set_visible("SecUnlockStatus", true)?;
                self.label("SecUnlockStatus", &err)?;
                self.sync_desktop_unlock_card()
            }
            None => {
                self.desktop_unlock_in_flight = false;
                self.auto_unlock.pending_saved_unlock_manual = false;
                self.sync_desktop_unlock_card()
            }
        }
    }

    /// 桌面解锁结果回执（覆盖自动解锁、已取消自动解锁晚到回执、手动输入与手动使用已保存密码）。
    pub(crate) fn on_desktop_unlock_result(
        &mut self,
        ok: bool,
        already_unlocked: bool,
        invalid_password: bool,
        error: Option<&str>,
        retry_after_secs: u32,
    ) -> Result<()> {
        let disp =
            self.auto_unlock
                .machine
                .on_unlock_result(ok, already_unlocked, invalid_password);
        if retry_after_secs > 0 {
            self.auto_unlock.session_unlock_cooldown_until_tick = Some(
                self.tick
                    .saturating_add(u64::from(retry_after_secs) * TICKS_PER_SECOND),
            );
        } else if ok {
            self.auto_unlock.session_unlock_cooldown_until_tick = None;
        }
        self.sync_auto_unlock_banner()?;

        let target_id = self.session.as_ref().map(|s| s.target_id.clone());

        if disp.was_auto {
            self.sync_desktop_unlock_card()?;
            if ok {
                if self.session_host.is_some() {
                    let _ = self.set_visible("SecUnlockStatus", false);
                }
                return self.show_session_toast(if already_unlocked {
                    "远端桌面本就未锁屏"
                } else {
                    "已自动解锁被控端桌面"
                });
            }
            if disp.should_delete_saved_password {
                if let Some(tid) = target_id.as_deref() {
                    self.clear_single_device_saved_password_and_pref(tid, None);
                }
                self.auto_unlock.session_has_saved_password = false;
                let _ = self.sync_desktop_unlock_card();
                let mut msg = "已保存的系统密码已失效，已自动清除，请手动输入解锁".to_string();
                if retry_after_secs > 0 {
                    msg.push_str(&format!("（请等待 {retry_after_secs} 秒后再试）"));
                }
                if self.session_host.is_some() {
                    let _ = self.set_visible("SecUnlockStatus", true);
                    let _ = self.label("SecUnlockStatus", &msg);
                }
                return self.show_session_toast(&msg);
            }
            let mut text = error.unwrap_or("自动解锁失败").to_string();
            if retry_after_secs > 0 {
                text.push_str(&format!("（请等待 {retry_after_secs} 秒后再试）"));
            }
            if self.session_host.is_some() {
                let _ = self.set_visible("SecUnlockStatus", true);
                let _ = self.label("SecUnlockStatus", &text);
            }
            return self.show_session_toast(&text);
        }

        // 已发线协议取消的自动解锁晚到回执：独立消费，绝不串染手动解锁状态或保存未校验手动密码
        if self.auto_unlock.canceled_auto_unlock_replies > 0 {
            self.auto_unlock.canceled_auto_unlock_replies -= 1;
            self.sync_desktop_unlock_card()?;
            if ok && !already_unlocked {
                return self.show_session_toast("远端桌面已解锁");
            }
            return Ok(());
        }

        if !self.desktop_unlock_in_flight {
            return Ok(());
        }

        // 手动提交 / 手动使用已保存密码回执
        self.desktop_unlock_in_flight = false;
        let pending_remember = self.auto_unlock.pending_manual_remember.take();
        let was_manual_saved = std::mem::take(&mut self.auto_unlock.pending_saved_unlock_manual);
        self.sync_desktop_unlock_card()?;

        if ok {
            if let Some(box_) = self.find_opt::<PasswordBox>("SecUnlockPassword") {
                let _ = box_.SetPassword(HSTRING::new());
            }
            let _ = self.set_visible("SecUnlockStatus", false);
            // 仅当被控端真正完成密码验证（!already_unlocked）时才将记住密码写入 DPAPI
            if let Some((canonical_key, pw)) = pending_remember {
                if !already_unlocked && !self.client_lock.locked {
                    let events = self.sender();
                    let dk_reply = canonical_key.clone();
                    let clear_epoch = self.auto_unlock.cred_clear_epoch;
                    self.device_cred.save(
                        &canonical_key,
                        target_id.as_deref(),
                        pw,
                        move |result| {
                            events.send(Event::AutoUnlock(AutoUnlockEvent::CredSaved {
                                device_key: dk_reply,
                                enable_pref: true,
                                clear_epoch,
                                from_device_info_seq: None,
                                result,
                            }));
                        },
                    );
                }
            }
            return self.show_session_toast(if already_unlocked {
                "远端桌面本就未锁屏"
            } else {
                "远端桌面已解锁"
            });
        }

        if invalid_password && was_manual_saved {
            if let Some(tid) = target_id.as_deref() {
                self.clear_single_device_saved_password_and_pref(tid, None);
            }
            self.auto_unlock.session_has_saved_password = false;
            let _ = self.sync_desktop_unlock_card();
            let mut msg = "已保存的系统密码已失效，已自动清除，请重新输入".to_string();
            if retry_after_secs > 0 {
                msg.push_str(&format!("（请等待 {retry_after_secs} 秒后再试）"));
            }
            let _ = self.set_visible("SecUnlockStatus", true);
            return self.label("SecUnlockStatus", &msg);
        }

        let mut text = if invalid_password {
            "系统密码不匹配，请重试".to_string()
        } else {
            error.unwrap_or("解锁失败").to_string()
        };
        if retry_after_secs > 0 {
            text.push_str(&format!("（请等待 {retry_after_secs} 秒后再试）"));
        }
        let _ = self.set_visible("SecUnlockStatus", true);
        self.label("SecUnlockStatus", &text)
    }

    // ===== 共享内部辅助 =====

    pub(super) fn active_session_canonical_key(&self) -> Option<String> {
        let tid = self.session.as_ref()?.target_id.as_str();
        canonical_device_cred_key(tid, Some(tid))
    }

    fn is_device_in_my_account(&self, canonical_key: &str) -> bool {
        if self.devices.is_empty() {
            return self.auto_unlock.session_supports_unlock;
        }
        self.devices.iter().any(|d| {
            canonical_device_cred_key(&d.device_id, Some(&d.device_id)).as_deref()
                == Some(canonical_key)
        })
    }

    fn build_auto_unlock_privacy_cfg(&self) -> Option<DesktopUnlockPrivacyConfig> {
        let saved_mode = self
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .privacy_mode
            .clone();
        let enable = sess::normalize_privacy_mode(&saved_mode) != "off";
        self.build_privacy_after_unlock_config(enable)
    }

    fn build_privacy_after_unlock_config(
        &self,
        enable: bool,
    ) -> Option<DesktopUnlockPrivacyConfig> {
        if !enable {
            return None;
        }
        let (saved_mode, saved_preset, custom_file) = {
            let p = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
            (
                p.privacy_mode.clone(),
                p.privacy_preset.clone(),
                p.privacy_custom_image.clone(),
            )
        };
        let custom_bytes = custom_file.as_deref().and_then(|file| {
            rc_client_core::app_prefs::load_privacy_custom_image(
                &rc_client_core::app_prefs::default_privacy_dir(),
                file,
            )
        });
        sess::build_privacy_after_unlock_config(
            true,
            &saved_mode,
            &saved_preset,
            custom_bytes.as_deref(),
        )
    }
}
