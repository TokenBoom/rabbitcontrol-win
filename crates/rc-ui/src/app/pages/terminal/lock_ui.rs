//! W3 终端锁屏二次验证门禁 UI 与 Windows DPAPI 异步凭据桥接。
//!
//! - 所有 DPAPI 文件读写均在独立后台线程执行，零阻塞 UI 线程；
//! - 后台结果全部携带 `(session_gen, unlock_seq, device_key)` 代次门禁，杜绝切设备/重连串密；
//! - `ClientLock` 锁定期间禁止触发 DPAPI 静默自动解锁，解锁后自动补触发。

use rc_client_core::session_bridge::SessionUpdate;
use windows::core::{Interface, Result, HSTRING};
use windows::UI::Xaml::Controls::Primitives::ToggleButton;
use windows::UI::Xaml::Controls::{CheckBox, Control, PasswordBox, TextBox};
use windows::UI::Xaml::{FocusState, UIElement, Visibility};
use zeroize::Zeroizing;

use crate::app::actions::Event;
use crate::app::App;

impl App {
    /// 处理会话级 `TerminalLockState` / `TerminalUnlockResult` 更新。
    pub(crate) fn handle_terminal_lock_update(&mut self, update: &SessionUpdate) -> Result<()> {
        match update {
            SessionUpdate::TerminalLockState {
                required,
                unlocked,
                username,
                retry_after_secs,
            } => {
                if let Some(target_id) = self.session.as_ref().map(|s| s.target_id.clone()) {
                    if self.term.lock.device_key != target_id {
                        self.term.lock.reset_for_session(target_id);
                    }
                }
                let tr = self.term.lock.apply_remote_lock_state(
                    self.tick,
                    *required,
                    *unlocked,
                    username.clone(),
                    u64::from(*retry_after_secs),
                );
                if tr.newly_locked {
                    self.term.lock_password_visible = false;
                    self.clear_lock_password_inputs();
                    self.term.input_queue.clear(None);
                    let _ = self.close_terminal_rename_modal();
                    let _ = self.close_terminal_font_modal();
                    let _ = self.dismiss_terminal_more_menu();
                }
                if let Some((sgen, useq, dk)) = tr.query_saved_password {
                    self.spawn_check_saved_terminal_password(sgen, useq, dk);
                }
                if tr.newly_unlocked {
                    self.clear_lock_password_inputs();
                    self.on_terminal_unlocked()?;
                }
                self.sync_terminal_window_ui()?;
                self.sync_terminal_lock_ui()?;
            }
            SessionUpdate::TerminalUnlockResult {
                ok,
                error,
                retry_after_secs,
            } => {
                let tr = self.term.lock.apply_unlock_result(
                    self.tick,
                    *ok,
                    error.clone(),
                    u64::from(*retry_after_secs),
                );
                if let Some((dk, pw)) = tr.persist_password {
                    self.spawn_save_terminal_password(self.term.lock.session_gen, dk, pw);
                }
                if tr.newly_unlocked {
                    self.clear_lock_password_inputs();
                    self.on_terminal_unlocked()?;
                }
                self.sync_terminal_window_ui()?;
                self.sync_terminal_lock_ui()?;
            }
            _ => {}
        }
        Ok(())
    }

    fn on_terminal_unlocked(&mut self) -> Result<()> {
        self.term.lock_password_visible = false;
        if let Some(active) = self.session.as_ref() {
            if active.handle.is_running() && self.terminal_allowed {
                let (cols, rows) = self.current_terminal_u16_dims();
                let acts = self.term.manager.on_session_ready(cols, rows);
                self.apply_terminal_actions(acts)?;
                self.maybe_prefetch_saved_remote_font();
            }
        }
        if self.term.manager.view_mode == crate::biz::terminal_manager::TerminalViewMode::Live {
            let _ = self.focus_terminal();
        }
        self.terminal_dirty = true;
        Ok(())
    }

    /// 渲染锁屏二次验证门禁浮层状态（用户名提示/输入框、眼睛图标、记住密码、清除已保存、冷却倒计时）。
    pub(crate) fn sync_terminal_lock_ui(&self) -> Result<()> {
        if self.term.host.is_none() {
            return Ok(());
        }
        let running = self.session.as_ref().is_some_and(|s| s.handle.is_running());
        let blocking = running && self.term.lock.is_blocking();
        let was_visible = self
            .term_find_opt::<UIElement>("TermWinLockOverlay")
            .is_some_and(|el| el.Visibility().is_ok_and(|v| v == Visibility::Visible));
        self.term_set_visible("TermWinLockOverlay", blocking)?;
        if !blocking {
            return Ok(());
        }

        let username = self.term.lock.username.trim();
        self.term_label("TermWinLockUserHint", &format!("当前系统账号：{username}"))?;
        self.term_set_visible("TermWinLockUserHint", !username.is_empty())?;
        self.term_set_visible("TermWinLockUsername", username.is_empty())?;

        // 密文/明文输入框互斥显示 + 眼睛图标
        self.term_set_visible("TermWinLockPassword", !self.term.lock_password_visible)?;
        self.term_set_visible("TermWinLockPasswordPlain", self.term.lock_password_visible)?;
        if let Some(host) = self.term.host.as_ref() {
            let _ = crate::ui::icon::set_icon(
                &host.root,
                "TermWinLockEyeGlyph",
                if self.term.lock_password_visible {
                    "eye-off"
                } else {
                    "eye"
                },
            );
        }

        self.term_set_visible(
            "TermWinLockClearSavedBtn",
            self.term.lock.has_saved_password && !self.client_lock.locked,
        )?;

        let cooldown = self.term.lock.remaining_cooldown_secs(self.tick);
        let err_text = if cooldown > 0 {
            if self.term.lock.error_message.is_empty() {
                format!("验证过于频繁，请 {cooldown} 秒后再试")
            } else {
                format!("{}（请等待 {cooldown} 秒）", self.term.lock.error_message)
            }
        } else if self.term.lock.auto_in_flight {
            "正在使用已保存密码验证…".to_string()
        } else {
            self.term.lock.error_message.clone()
        };
        self.term_label("TermWinLockError", &err_text)?;
        self.term_set_visible("TermWinLockError", !err_text.is_empty())?;

        let submit_enabled =
            !self.term.lock.submitting && !self.term.lock.auto_in_flight && cooldown == 0;
        self.term_set_enabled("TermWinLockSubmitBtn", submit_enabled)?;

        if !was_visible {
            let focus_name = if username.is_empty() {
                "TermWinLockUsername"
            } else if self.term.lock_password_visible {
                "TermWinLockPasswordPlain"
            } else {
                "TermWinLockPassword"
            };
            if let Some(ctrl) = self.term_find_opt::<Control>(focus_name) {
                let _ = ctrl.Focus(FocusState::Programmatic);
            }
        }
        Ok(())
    }

    /// 切换锁屏密码明文/密文显示，并在两个控件间同步当前文本。
    pub(crate) fn on_terminal_lock_toggle_eye(&mut self) -> Result<()> {
        let current = self.read_lock_password_input();
        self.term.lock_password_visible = !self.term.lock_password_visible;
        if self.term.lock_password_visible {
            if let Some(plain) = self.term_find_opt::<TextBox>("TermWinLockPasswordPlain") {
                plain.SetText(HSTRING::from(current.as_str()))?;
            }
            if let Some(pw) = self.term_find_opt::<PasswordBox>("TermWinLockPassword") {
                pw.SetPassword(HSTRING::new())?;
            }
        } else {
            if let Some(pw) = self.term_find_opt::<PasswordBox>("TermWinLockPassword") {
                pw.SetPassword(HSTRING::from(current.as_str()))?;
            }
            if let Some(plain) = self.term_find_opt::<TextBox>("TermWinLockPasswordPlain") {
                plain.SetText(HSTRING::new())?;
            }
        }
        self.sync_terminal_lock_ui()
    }

    /// 手动提交被控端系统登录密码。
    pub(crate) fn on_terminal_lock_submit(&mut self) -> Result<()> {
        let Some(active) = self.session.as_ref() else {
            return Ok(());
        };
        if !active.handle.is_running() {
            return Ok(());
        }
        let password = self.read_lock_password_input();
        let manual_user = self
            .term_find_opt::<TextBox>("TermWinLockUsername")
            .and_then(|b| b.Text().ok())
            .map(|s| s.to_string());
        let remember = self
            .term_find_opt::<CheckBox>("TermWinLockRemember")
            .and_then(|cb| cb.cast::<ToggleButton>().ok())
            .and_then(|tb| tb.IsChecked().ok())
            .and_then(|r| r.Value().ok())
            .unwrap_or(false)
            && !self.client_lock.locked;

        if let Ok((pw, user)) = self.term.lock.prepare_manual_submit(
            self.tick,
            password.to_string(),
            manual_user,
            remember,
        ) {
            if let Err(err) = active
                .handle
                .submit_terminal_unlock_typed(pw.to_string(), user)
            {
                self.term.lock.on_submit_send_err(err.to_string());
            }
        }
        self.sync_terminal_lock_ui()
    }

    /// 清除当前设备已保存的 DPAPI 终端锁屏密码。
    pub(crate) fn on_terminal_lock_clear_saved(&mut self) -> Result<()> {
        let dk = self.term.lock.device_key.clone();
        if dk.is_empty() {
            return Ok(());
        }
        let sgen = self.term.lock.session_gen;
        let events = self.sender();
        let base_dir = rc_client_core::config_paths::config_dir();
        let _ = std::thread::Builder::new()
            .name("rc-ui-term-cred-del".to_string())
            .spawn(move || {
                let res = rc_win32core::terminal_cred::delete_terminal_password_in(&base_dir, &dk);
                events.send(Event::TerminalCredDeleted {
                    session_gen: sgen,
                    result: res,
                });
            });
        Ok(())
    }

    /// ClientLock 解锁后若终端仍处于锁屏阻断态且有已保存密码，补触发一次静默自动解锁。
    pub(crate) fn maybe_resume_terminal_auto_unlock(&mut self) {
        let ready = self.session.as_ref().is_some_and(|s| s.handle.is_running());
        if let Some((sgen, useq, dk)) =
            self.term
                .lock
                .try_begin_auto_unlock(self.tick, self.client_lock.locked, ready)
        {
            self.spawn_load_saved_terminal_password(sgen, useq, dk);
            let _ = self.sync_terminal_lock_ui();
        }
    }

    pub(crate) fn on_terminal_cred_checked(
        &mut self,
        session_gen: u64,
        unlock_seq: u64,
        has_saved: bool,
    ) -> Result<()> {
        let ready = self.session.as_ref().is_some_and(|s| s.handle.is_running());
        if let Some((sgen, useq, dk)) = self.term.lock.on_saved_password_checked(
            self.tick,
            session_gen,
            unlock_seq,
            has_saved,
            self.client_lock.locked,
            ready,
        ) {
            self.spawn_load_saved_terminal_password(sgen, useq, dk);
        }
        self.sync_terminal_lock_ui()
    }

    pub(crate) fn on_terminal_cred_loaded(
        &mut self,
        session_gen: u64,
        unlock_seq: u64,
        device_key: String,
        result: std::result::Result<Option<Zeroizing<String>>, String>,
    ) -> Result<()> {
        let ready = self.session.as_ref().is_some_and(|s| s.handle.is_running());
        if let Some((pw, user)) = self.term.lock.on_auto_unlock_loaded(
            self.tick,
            session_gen,
            unlock_seq,
            &device_key,
            self.client_lock.locked,
            ready,
            result,
        ) {
            if let Some(active) = self.session.as_ref() {
                if let Err(err) = active
                    .handle
                    .submit_terminal_unlock_typed(pw.to_string(), user)
                {
                    self.term.lock.on_submit_send_err(err.to_string());
                }
            }
        }
        self.sync_terminal_lock_ui()
    }

    pub(crate) fn on_terminal_cred_saved(
        &mut self,
        session_gen: u64,
        result: std::result::Result<(), String>,
    ) -> Result<()> {
        if session_gen != self.term.lock.session_gen {
            return Ok(());
        }
        match result {
            Ok(()) => {
                self.term.lock.has_saved_password = true;
            }
            Err(err) => {
                let _ = self.show_terminal_toast(&format!("保存密码失败：{err}"));
            }
        }
        self.sync_terminal_lock_ui()
    }

    pub(crate) fn on_terminal_cred_deleted(
        &mut self,
        session_gen: u64,
        result: std::result::Result<(), String>,
    ) -> Result<()> {
        if session_gen != self.term.lock.session_gen {
            return Ok(());
        }
        match result {
            Ok(()) => {
                self.term.lock.on_saved_password_cleared();
                let _ = self.show_terminal_toast("已清除该设备的保存密码");
            }
            Err(err) => {
                let _ = self.show_terminal_toast(&format!("清除密码失败：{err}"));
            }
        }
        self.sync_terminal_lock_ui()
    }

    fn spawn_check_saved_terminal_password(&self, sgen: u64, useq: u64, dk: String) {
        let events = self.sender();
        let base_dir = rc_client_core::config_paths::config_dir();
        let _ = std::thread::Builder::new()
            .name("rc-ui-term-cred-chk".to_string())
            .spawn(move || {
                let has_saved =
                    rc_win32core::terminal_cred::has_terminal_password_in(&base_dir, &dk);
                events.send(Event::TerminalCredChecked {
                    session_gen: sgen,
                    unlock_seq: useq,
                    has_saved,
                });
            });
    }

    fn spawn_load_saved_terminal_password(&self, sgen: u64, useq: u64, dk: String) {
        let events = self.sender();
        let base_dir = rc_client_core::config_paths::config_dir();
        let _ = std::thread::Builder::new()
            .name("rc-ui-term-cred-load".to_string())
            .spawn(move || {
                let res = rc_win32core::terminal_cred::load_terminal_password_in(&base_dir, &dk);
                events.send(Event::TerminalCredLoaded {
                    session_gen: sgen,
                    unlock_seq: useq,
                    device_key: dk,
                    result: res,
                });
            });
    }

    fn spawn_save_terminal_password(&self, sgen: u64, dk: String, pw: Zeroizing<String>) {
        let events = self.sender();
        let base_dir = rc_client_core::config_paths::config_dir();
        let _ = std::thread::Builder::new()
            .name("rc-ui-term-cred-save".to_string())
            .spawn(move || {
                let res =
                    rc_win32core::terminal_cred::save_terminal_password_in(&base_dir, &dk, &pw);
                events.send(Event::TerminalCredSaved {
                    session_gen: sgen,
                    result: res,
                });
            });
    }

    fn read_lock_password_input(&self) -> Zeroizing<String> {
        let raw = if self.term.lock_password_visible {
            self.term_find_opt::<TextBox>("TermWinLockPasswordPlain")
                .and_then(|b| b.Text().ok())
                .map(|s| s.to_string())
                .unwrap_or_default()
        } else {
            self.term_find_opt::<PasswordBox>("TermWinLockPassword")
                .and_then(|b| b.Password().ok())
                .map(|s| s.to_string())
                .unwrap_or_default()
        };
        Zeroizing::new(raw)
    }

    pub(super) fn clear_lock_password_inputs(&self) {
        if let Some(pw) = self.term_find_opt::<PasswordBox>("TermWinLockPassword") {
            let _ = pw.SetPassword(HSTRING::new());
        }
        if let Some(plain) = self.term_find_opt::<TextBox>("TermWinLockPasswordPlain") {
            let _ = plain.SetText(HSTRING::new());
        }
    }
}
