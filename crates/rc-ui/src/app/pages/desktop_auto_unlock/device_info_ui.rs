//! 设备信息弹窗自动解锁配置、在线密码校验、设置页总览与级联清理子模块。

#![deny(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};

use rc_client_core::auto_unlock::canonical_device_cred_key;
use rc_win32core::terminal_cred::MAX_TERMINAL_PASSWORD_BYTES;
use windows::core::{Result, HSTRING};
use windows::UI::Xaml::Controls::{ContentControl, Control, PasswordBox, TextBox, ToggleSwitch};
use zeroize::Zeroizing;

use super::{PendingPasswordVerify, PASSWORD_VERIFY_TIMEOUT_TICKS};
use crate::app::actions::{AutoUnlockEvent, Event};
use crate::app::App;
use crate::biz::session::SessionView;

/// RAII 守卫：确保编程回填 `ToggleSwitch` 时抑制标记在任何返回路径均被复位。
struct AtomicFlagGuard<'a> {
    flag: &'a AtomicBool,
}

impl<'a> AtomicFlagGuard<'a> {
    fn acquire(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::Release);
        Self { flag }
    }
}

impl Drop for AtomicFlagGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

impl App {
    /// 判断 `DeviceAutoUnlockToggled(on)` 是否属于与当前生效状态一致的无操作回声（用于屏蔽 WinUI 延迟回声）。
    pub(crate) fn is_device_auto_unlock_toggle_noop(&self, on: bool) -> bool {
        let Some(device_key) = self.auto_unlock.device_info_device_key.as_deref() else {
            return true;
        };
        let pref_enabled = {
            let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
            prefs.auto_unlock_for_device(device_key)
        };
        let effective_on = self.auto_unlock.device_info_has_saved && pref_enabled;
        on == effective_on
    }

    /// 打开设备信息弹窗时初始化「连接时自动解锁」区块，并异步查 DPAPI 状态（保留原始 `device_id` 供历史回退键查询）。
    pub(crate) fn init_device_info_auto_unlock(
        &mut self,
        device_id: &str,
        is_local: bool,
        is_mobile: bool,
    ) -> Result<()> {
        self.auto_unlock.device_info_seq = self.auto_unlock.device_info_seq.wrapping_add(1).max(1);
        self.auto_unlock.device_info_editor_open = false;
        self.auto_unlock.device_info_busy = false;
        self.auto_unlock.device_info_has_saved = false;
        self.discard_pending_password_verify(true);
        self.clear_device_info_password_inputs();
        let _ = self.set_visible("DeviceAutoUnlockError", false);

        if is_local || is_mobile {
            self.auto_unlock.device_info_device_key = None;
            return self.set_visible("DeviceAutoUnlockSection", false);
        }

        let Some(canonical) = canonical_device_cred_key(device_id, Some(device_id)) else {
            self.auto_unlock.device_info_device_key = None;
            return self.set_visible("DeviceAutoUnlockSection", false);
        };
        self.auto_unlock.device_info_device_key = Some(canonical.clone());
        self.set_visible("DeviceAutoUnlockSection", true)?;
        self.sync_device_info_auto_unlock_ui()?;

        let seq = self.auto_unlock.device_info_seq;
        let clear_epoch = self.auto_unlock.cred_clear_epoch;
        let dk_reply = canonical;
        let events = self.sender();
        // 第一参数传原始 device_id，确保历史带空格/短横线的 DPAPI 文件仍能被回退命中
        self.device_cred
            .has(device_id, Some(device_id), move |has_saved| {
                events.send(Event::AutoUnlock(AutoUnlockEvent::DeviceInfoCredChecked {
                    seq,
                    clear_epoch,
                    device_key: dk_reply,
                    has_saved,
                }));
            });
        Ok(())
    }

    /// 模态框关闭或被其他模态框替换时立即清空密码输入框并安全放弃在途在线校验。
    pub(crate) fn on_device_info_modal_closed(&mut self) {
        self.auto_unlock.device_info_seq = self.auto_unlock.device_info_seq.wrapping_add(1).max(1);
        self.auto_unlock.device_info_editor_open = false;
        self.auto_unlock.device_info_busy = false;
        self.discard_pending_password_verify(true);
        self.clear_device_info_password_inputs();
    }

    /// 客户端进入安全锁定时立即关闭密码编辑器、擦除输入与待记忆密码，并放弃在途在线校验。
    pub(crate) fn on_client_locked_auto_unlock_cleanup(&mut self) {
        self.auto_unlock.device_info_seq = self.auto_unlock.device_info_seq.wrapping_add(1).max(1);
        self.auto_unlock.device_info_editor_open = false;
        self.auto_unlock.device_info_busy = false;
        self.auto_unlock.pending_manual_remember = None;
        self.discard_pending_password_verify(true);
        self.clear_device_info_password_inputs();
        let _ = self.set_visible("DeviceAutoUnlockError", false);
        let _ = self.sync_desktop_unlock_card();
        let _ = self.sync_device_info_auto_unlock_ui();
    }

    /// 收到设备信息弹窗 DPAPI 存在性查询结果。
    pub(crate) fn on_device_info_cred_checked(
        &mut self,
        seq: u64,
        clear_epoch: u64,
        device_key: String,
        has_saved: bool,
    ) -> Result<()> {
        if seq != self.auto_unlock.device_info_seq
            || clear_epoch != self.auto_unlock.cred_clear_epoch
            || self.auto_unlock.device_info_device_key.as_deref() != Some(device_key.as_str())
        {
            return Ok(());
        }
        self.auto_unlock.device_info_has_saved = has_saved;
        self.sync_device_info_auto_unlock_ui()
    }

    /// 渲染设备信息弹窗中的「连接时自动解锁」状态、按钮与编辑器。
    pub(crate) fn sync_device_info_auto_unlock_ui(&self) -> Result<()> {
        let Some(device_key) = self.auto_unlock.device_info_device_key.as_deref() else {
            return self.set_visible("DeviceAutoUnlockSection", false);
        };
        let pref_enabled = {
            let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
            prefs.auto_unlock_for_device(device_key)
        };
        let has_saved = self.auto_unlock.device_info_has_saved;
        let effective_on = has_saved && pref_enabled;

        {
            let _guard = AtomicFlagGuard::acquire(&self.auto_unlock.device_info_toggle_suppress);
            if let Some(toggle) = self.find_opt::<ToggleSwitch>("DeviceAutoUnlockToggle") {
                if toggle.IsOn().ok() != Some(effective_on) {
                    let _ = toggle.SetIsOn(effective_on);
                }
            }
        }

        let status = if self.auto_unlock.device_info_busy {
            "正在处理…"
        } else if has_saved && pref_enabled {
            "已保存系统密码 · 连接遇到锁屏时自动解锁"
        } else if has_saved {
            "已保存系统密码 · 自动解锁已暂停"
        } else {
            "未保存系统密码"
        };
        self.label("DeviceAutoUnlockStatus", status)?;

        if let Some(btn) = self.find_opt::<ContentControl>("DeviceAutoUnlockEditBtn") {
            let label = if has_saved {
                "修改密码"
            } else {
                "配置密码"
            };
            if let Ok(text) = windows::Foundation::PropertyValue::CreateString(HSTRING::from(label))
            {
                let _ = btn.SetContent(&text);
            }
        }
        self.set_visible("DeviceAutoUnlockClearBtn", has_saved)?;
        self.set_visible(
            "DeviceAutoUnlockEditor",
            self.auto_unlock.device_info_editor_open,
        )?;

        if self.auto_unlock.device_info_editor_open {
            let can_online_verify = self.active_session_supports_password_verify(device_key);
            let hint = if self.auto_unlock.device_info_busy {
                "正在向被控端在线校验密码，请稍候…"
            } else if can_online_verify {
                "当前已连接该设备：保存前将先在线校验密码正确性，仅经 Windows DPAPI 加密存本机"
            } else {
                "仅使用当前 Windows 账户 DPAPI 加密保存在本机，不上传云端；下次连接锁屏时生效"
            };
            self.label("DeviceAutoUnlockVerifyHint", hint)?;
        }

        let enabled = !self.client_lock.locked && !self.auto_unlock.device_info_busy;
        for name in [
            "DeviceAutoUnlockToggle",
            "DeviceAutoUnlockEditBtn",
            "DeviceAutoUnlockClearBtn",
            "DeviceAutoUnlockSaveBtn",
        ] {
            if let Some(ctrl) = self.find_opt::<Control>(name) {
                let _ = ctrl.SetIsEnabled(enabled);
            }
        }
        if let Some(cancel) = self.find_opt::<Control>("DeviceAutoUnlockCancelBtn") {
            let _ = cancel.SetIsEnabled(true);
        }
        Ok(())
    }

    /// 切换设备信息弹窗「连接时自动解锁」开关。
    pub(crate) fn on_device_auto_unlock_toggled(&mut self, on: bool) -> Result<()> {
        if self
            .auto_unlock
            .device_info_toggle_suppress
            .load(Ordering::Acquire)
        {
            return Ok(());
        }
        if self.is_device_auto_unlock_toggle_noop(on) {
            return Ok(());
        }
        if self.client_lock.locked {
            self.sync_device_info_auto_unlock_ui()?;
            return self.explain_lock();
        }
        let Some(device_key) = self.auto_unlock.device_info_device_key.clone() else {
            return Ok(());
        };
        if self.auto_unlock.device_info_busy {
            return self.sync_device_info_auto_unlock_ui();
        }
        if on && !self.auto_unlock.device_info_has_saved {
            self.auto_unlock.device_info_editor_open = true;
            self.set_device_info_auto_unlock_error("请先输入并保存该设备的系统登录密码")?;
            return self.sync_device_info_auto_unlock_ui();
        }
        self.save_prefs_patch(|prefs| {
            prefs.set_auto_unlock_for_device(&device_key, on);
            Ok(())
        })?;
        self.sync_saved_passwords_summary()?;
        self.sync_device_info_auto_unlock_ui()?;
        self.show_toast(if on {
            "已开启该设备连接时自动解锁"
        } else {
            "已关闭该设备连接时自动解锁"
        })
    }

    /// 展开或收起设备信息弹窗密码编辑器（忙碌态禁止误点打断在途校验）。
    pub(crate) fn on_device_auto_unlock_edit_open(&mut self) -> Result<()> {
        if self.client_lock.locked {
            return self.explain_lock();
        }
        if self.auto_unlock.device_info_busy {
            return Ok(());
        }
        self.auto_unlock.device_info_editor_open = !self.auto_unlock.device_info_editor_open;
        if !self.auto_unlock.device_info_editor_open {
            self.clear_device_info_password_inputs();
        }
        let _ = self.set_visible("DeviceAutoUnlockError", false);
        self.sync_device_info_auto_unlock_ui()
    }

    /// 取消设备信息弹窗密码编辑（若在线校验在途，递增代次并登记孤立回执计数，防止后续晚到回执误匹配新密码）。
    pub(crate) fn on_device_auto_unlock_edit_cancel(&mut self) -> Result<()> {
        self.auto_unlock.device_info_seq = self.auto_unlock.device_info_seq.wrapping_add(1).max(1);
        self.auto_unlock.device_info_editor_open = false;
        self.auto_unlock.device_info_busy = false;
        self.discard_pending_password_verify(true);
        self.clear_device_info_password_inputs();
        let _ = self.set_visible("DeviceAutoUnlockError", false);
        self.sync_device_info_auto_unlock_ui()
    }

    /// 保存设备系统密码（活跃 Owner 会话且对端支持时先在线校验，否则直接经 DPAPI 加密保存）。
    pub(crate) fn on_device_auto_unlock_save(&mut self) -> Result<()> {
        if self.client_lock.locked {
            return self.explain_lock();
        }
        if self.auto_unlock.device_info_busy {
            return Ok(());
        }
        let Some(device_key) = self.auto_unlock.device_info_device_key.clone() else {
            return Ok(());
        };
        let password = Zeroizing::new(
            self.find_opt::<PasswordBox>("DeviceAutoUnlockPwBox")
                .and_then(|b| b.Password().ok())
                .map(|s| s.to_string())
                .unwrap_or_default(),
        );
        if password.is_empty() {
            return self.set_device_info_auto_unlock_error("请输入被控端系统登录密码");
        }
        if password.len() > MAX_TERMINAL_PASSWORD_BYTES {
            return self.set_device_info_auto_unlock_error("系统密码长度不能超过 512 字节");
        }
        let username = self
            .find_opt::<TextBox>("DeviceAutoUnlockUserBox")
            .and_then(|b| b.Text().ok())
            .map(|s| s.to_string().trim().to_string())
            .filter(|s| !s.is_empty());

        let _ = self.set_visible("DeviceAutoUnlockError", false);
        if let Some(b) = self.find_opt::<PasswordBox>("DeviceAutoUnlockPwBox") {
            let _ = b.SetPassword(HSTRING::new());
        }

        let preserve_toggle_if_editing = self.auto_unlock.device_info_has_saved;
        let seq = self.auto_unlock.device_info_seq;

        if self.active_session_supports_password_verify(&device_key) {
            self.auto_unlock.device_info_busy = true;
            self.auto_unlock.pending_password_verify = Some(PendingPasswordVerify {
                seq,
                device_key: device_key.clone(),
                password: password.clone(),
                preserve_toggle_if_editing,
                deadline_tick: self.tick.saturating_add(PASSWORD_VERIFY_TIMEOUT_TICKS),
            });
            let sent = self.session.as_ref().map(|active| {
                active
                    .handle
                    .submit_verify_system_password(password.to_string(), username)
            });
            drop(password);
            if let Some(Err(err)) = sent {
                self.auto_unlock.pending_password_verify = None;
                self.auto_unlock.device_info_busy = false;
                self.set_device_info_auto_unlock_error(&err)?;
            }
            return self.sync_device_info_auto_unlock_ui();
        }

        let enable_pref = if preserve_toggle_if_editing {
            self.prefs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .auto_unlock_for_device(&device_key)
        } else {
            true
        };
        self.auto_unlock.device_info_busy = true;
        self.sync_device_info_auto_unlock_ui()?;
        let events = self.sender();
        let dk_reply = device_key.clone();
        let clear_epoch = self.auto_unlock.cred_clear_epoch;
        self.device_cred
            .save(&device_key, Some(&device_key), password, move |result| {
                events.send(Event::AutoUnlock(AutoUnlockEvent::CredSaved {
                    device_key: dk_reply,
                    enable_pref,
                    clear_epoch,
                    from_device_info_seq: Some(seq),
                    result,
                }));
            });
        Ok(())
    }

    /// 收到远端 `SessionUpdate::VerifySystemPasswordResult` 回执。
    pub(crate) fn on_verify_system_password_result(
        &mut self,
        ok: bool,
        invalid_password: bool,
        error: Option<&str>,
        retry_after_secs: u32,
    ) -> Result<()> {
        // 先消费超时 / 取消 / 关窗产生的孤立晚到回执，杜绝误放行后续新提交的未校验密码
        if self.auto_unlock.orphaned_verify_replies > 0 {
            self.auto_unlock.orphaned_verify_replies -= 1;
            return Ok(());
        }
        let Some(pending) = self.auto_unlock.pending_password_verify.take() else {
            return Ok(());
        };
        let is_current_modal = pending.seq == self.auto_unlock.device_info_seq
            && self.auto_unlock.device_info_device_key.as_deref()
                == Some(pending.device_key.as_str());
        if !self.logged_in || self.client_lock.locked || !is_current_modal {
            if is_current_modal {
                self.auto_unlock.device_info_busy = false;
                let _ = self.sync_device_info_auto_unlock_ui();
            }
            return Ok(());
        }
        if !ok {
            self.auto_unlock.device_info_busy = false;
            let mut msg = if invalid_password {
                "系统密码错误，请重新输入".to_string()
            } else {
                error.unwrap_or("密码校验失败，请重试").to_string()
            };
            if retry_after_secs > 0 {
                msg.push_str(&format!("（请等待 {retry_after_secs} 秒后再试）"));
            }
            self.set_device_info_auto_unlock_error(&msg)?;
            return self.sync_device_info_auto_unlock_ui();
        }

        let enable_pref = if pending.preserve_toggle_if_editing {
            self.prefs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .auto_unlock_for_device(&pending.device_key)
        } else {
            true
        };
        let events = self.sender();
        let dk_reply = pending.device_key.clone();
        let clear_epoch = self.auto_unlock.cred_clear_epoch;
        self.device_cred.save(
            &pending.device_key,
            Some(&pending.device_key),
            pending.password,
            move |result| {
                events.send(Event::AutoUnlock(AutoUnlockEvent::CredSaved {
                    device_key: dk_reply,
                    enable_pref,
                    clear_epoch,
                    from_device_info_seq: Some(pending.seq),
                    result,
                }));
            },
        );
        Ok(())
    }

    /// 清除设备信息弹窗目标设备的已保存密码。
    pub(crate) fn on_device_auto_unlock_clear(&mut self) -> Result<()> {
        if self.client_lock.locked {
            return self.explain_lock();
        }
        if self.auto_unlock.device_info_busy {
            return Ok(());
        }
        let Some(device_key) = self
            .device_info_target
            .clone()
            .or_else(|| self.auto_unlock.device_info_device_key.clone())
        else {
            return Ok(());
        };
        self.auto_unlock.device_info_busy = true;
        self.discard_pending_password_verify(true);
        self.sync_device_info_auto_unlock_ui()?;
        self.clear_single_device_saved_password_and_pref(
            &device_key,
            Some(self.auto_unlock.device_info_seq),
        );
        Ok(())
    }

    /// 收到 DPAPI 保存回调：校验 `clear_epoch` 后再持久化偏好，杜绝清除竞态残留孤立开关。
    pub(crate) fn on_auto_unlock_cred_saved(
        &mut self,
        device_key: String,
        enable_pref: bool,
        clear_epoch: u64,
        from_device_info_seq: Option<u64>,
        result: std::result::Result<(), String>,
    ) -> Result<()> {
        let is_current_modal = from_device_info_seq
            .is_some_and(|seq| seq == self.auto_unlock.device_info_seq)
            && self.auto_unlock.device_info_device_key.as_deref() == Some(device_key.as_str());
        if is_current_modal {
            self.auto_unlock.device_info_busy = false;
        }
        if clear_epoch != self.auto_unlock.cred_clear_epoch {
            if is_current_modal {
                let _ = self.sync_device_info_auto_unlock_ui();
            }
            return Ok(());
        }
        match result {
            Ok(()) => {
                if self.logged_in && !self.client_lock.locked {
                    let _ = self.save_prefs_patch(|prefs| {
                        prefs.set_auto_unlock_for_device(&device_key, enable_pref);
                        Ok(())
                    });
                }
                if self.active_session_canonical_key().as_deref() == Some(device_key.as_str()) {
                    self.auto_unlock.session_has_saved_password = true;
                    let _ = self.sync_desktop_unlock_card();
                }
                if canonical_device_cred_key(&self.term.lock.device_key, None).as_deref()
                    == Some(device_key.as_str())
                {
                    self.term.lock.has_saved_password = true;
                    let _ = self.sync_terminal_lock_ui();
                }
                if is_current_modal {
                    self.auto_unlock.device_info_has_saved = true;
                    self.auto_unlock.device_info_editor_open = false;
                    self.clear_device_info_password_inputs();
                    let _ = self.set_visible("DeviceAutoUnlockError", false);
                    self.sync_device_info_auto_unlock_ui()?;
                    self.show_toast("系统登录密码已加密保存到本机")?;
                }
                self.sync_saved_passwords_summary()?;
            }
            Err(err) => {
                if is_current_modal {
                    self.set_device_info_auto_unlock_error(&format!("保存密码失败：{err}"))?;
                    self.sync_device_info_auto_unlock_ui()?;
                } else {
                    let _ = self.show_session_toast(&format!("保存系统密码失败：{err}"));
                }
            }
        }
        Ok(())
    }

    /// 收到单设备 DPAPI 删除回调。
    pub(crate) fn on_auto_unlock_cred_deleted(
        &mut self,
        device_key: String,
        from_device_info_seq: Option<u64>,
        result: std::result::Result<(), String>,
    ) -> Result<()> {
        let is_current_modal = from_device_info_seq
            .is_some_and(|seq| seq == self.auto_unlock.device_info_seq)
            && self.auto_unlock.device_info_device_key.as_deref() == Some(device_key.as_str());
        if is_current_modal {
            self.auto_unlock.device_info_busy = false;
        }
        match result {
            Ok(()) => {
                if self.active_session_canonical_key().as_deref() == Some(device_key.as_str()) {
                    self.auto_unlock.session_has_saved_password = false;
                    let _ = self.sync_desktop_unlock_card();
                }
                if canonical_device_cred_key(&self.term.lock.device_key, None).as_deref()
                    == Some(device_key.as_str())
                {
                    self.term.lock.on_saved_password_cleared();
                    let _ = self.sync_terminal_lock_ui();
                }
                if is_current_modal {
                    self.auto_unlock.device_info_has_saved = false;
                    self.auto_unlock.device_info_editor_open = false;
                    self.clear_device_info_password_inputs();
                    let _ = self.set_visible("DeviceAutoUnlockError", false);
                    self.sync_device_info_auto_unlock_ui()?;
                    self.show_toast("已清除该设备的系统密码")?;
                }
                self.sync_saved_passwords_summary()?;
            }
            Err(err) => {
                if is_current_modal {
                    self.set_device_info_auto_unlock_error(&format!("清除密码失败：{err}"))?;
                    self.sync_device_info_auto_unlock_ui()?;
                }
            }
        }
        Ok(())
    }

    // ===== W3 终端凭据读写与 S1 / 设备信息弹窗双向联动 =====

    /// W3 终端保存密码成功后同步 S1 解锁卡片与设备信息弹窗存在态。
    pub(crate) fn on_terminal_saved_password_synced(&mut self, raw_device_key: &str) {
        let Some(canonical) = canonical_device_cred_key(raw_device_key, Some(raw_device_key))
        else {
            return;
        };
        if self.active_session_canonical_key().as_deref() == Some(canonical.as_str()) {
            self.auto_unlock.session_has_saved_password = true;
            let _ = self.sync_desktop_unlock_card();
        }
        if self.auto_unlock.device_info_device_key.as_deref() == Some(canonical.as_str()) {
            self.auto_unlock.device_info_has_saved = true;
            let _ = self.sync_device_info_auto_unlock_ui();
        }
    }

    /// W3 终端清除密码时级联关闭该设备 `device_auto_unlock` 偏好并同步所有界面。
    pub(crate) fn on_terminal_saved_password_cleared_sync(&mut self, raw_device_key: &str) {
        let Some(canonical) = canonical_device_cred_key(raw_device_key, Some(raw_device_key))
        else {
            return;
        };
        self.auto_unlock.cred_clear_epoch = self.auto_unlock.cred_clear_epoch.wrapping_add(1);
        let _ = self.save_prefs_patch(|prefs| {
            prefs.remove_auto_unlock_for_device(&canonical);
            Ok(())
        });
        if self.active_session_canonical_key().as_deref() == Some(canonical.as_str()) {
            self.auto_unlock.session_has_saved_password = false;
            let _ = self.sync_desktop_unlock_card();
        }
        if self.auto_unlock.device_info_device_key.as_deref() == Some(canonical.as_str()) {
            self.auto_unlock.device_info_has_saved = false;
            let _ = self.sync_device_info_auto_unlock_ui();
        }
        let _ = self.sync_saved_passwords_summary();
    }

    // ===== 设置页 → 安全：清除全部已保存密码 & 登出 / 切服 / 删设备级联清理 =====

    /// 同步设置页「已保存的被控端登录密码」摘要文案。
    pub(crate) fn sync_saved_passwords_summary(&self) -> Result<()> {
        let enabled_count = {
            let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
            prefs.device_auto_unlock.values().filter(|&&v| v).count()
        };
        let text = if enabled_count > 0 {
            format!(
                "当前有 {enabled_count} 台设备已开启连接时自动解锁；密码仅经本机 Windows DPAPI 加密存储，不上传云端"
            )
        } else {
            "密码仅使用本机 Windows DPAPI 加密存储，不上传云端（可在设备信息中单独配置自动解锁）"
                .to_string()
        };
        self.label("SavedAutoUnlockSummary", &text)
    }

    /// 设置页点击「清除全部已保存密码」。
    pub(crate) fn on_clear_all_device_passwords_clicked(&mut self) -> Result<()> {
        if self.client_lock.locked {
            return self.explain_lock();
        }
        self.clear_all_device_auto_unlock_and_creds(true);
        Ok(())
    }

    /// 清空全部 `device_auto_unlock` 偏好与本机所有 DPAPI 凭据文件（登出 / 切服 / 主动清除共用）。
    pub(crate) fn clear_all_device_auto_unlock_and_creds(&mut self, user_triggered: bool) {
        self.auto_unlock.cred_clear_epoch = self.auto_unlock.cred_clear_epoch.wrapping_add(1);
        self.auto_unlock.session_has_saved_password = false;
        self.auto_unlock.device_info_has_saved = false;
        self.auto_unlock.pending_manual_remember = None;
        self.discard_pending_password_verify(user_triggered);
        self.term.lock.on_saved_password_cleared();
        let _ = self.save_prefs_patch(|prefs| {
            prefs.clear_all_device_auto_unlock();
            Ok(())
        });
        let _ = self.sync_saved_passwords_summary();
        let _ = self.sync_desktop_unlock_card();
        let _ = self.sync_terminal_lock_ui();
        let _ = self.sync_device_info_auto_unlock_ui();
        let events = self.sender();
        self.device_cred.delete_all(move |result| {
            events.send(Event::AutoUnlock(AutoUnlockEvent::AllCredsCleared {
                user_triggered,
                result,
            }));
        });
    }

    /// 收到全部 DPAPI 凭据清理回执。
    pub(crate) fn on_all_device_creds_cleared(
        &mut self,
        user_triggered: bool,
        result: std::result::Result<(), String>,
    ) -> Result<()> {
        if !user_triggered {
            if let Err(err) = result {
                tracing::warn!("[auto-unlock] 级联清理全部 DPAPI 凭据失败：{err}");
            }
            return Ok(());
        }
        self.sync_saved_passwords_summary()?;
        match result {
            Ok(()) => self.show_toast("已清除全部已保存的设备系统密码"),
            Err(err) => self.show_toast(&format!("清除已保存密码失败：{err}")),
        }
    }

    /// 删除单台设备的自动解锁偏好与本机 DPAPI 凭据（解绑设备 / 失效自动清理 / 主动清除共用）。
    pub(crate) fn clear_single_device_saved_password_and_pref(
        &mut self,
        device_id: &str,
        from_device_info_seq: Option<u64>,
    ) {
        let Some(canonical) = canonical_device_cred_key(device_id, Some(device_id)) else {
            return;
        };
        self.auto_unlock.cred_clear_epoch = self.auto_unlock.cred_clear_epoch.wrapping_add(1);
        let _ = self.save_prefs_patch(|prefs| {
            prefs.remove_auto_unlock_for_device(&canonical);
            Ok(())
        });
        let _ = self.sync_saved_passwords_summary();
        let events = self.sender();
        let dk_reply = canonical;
        // 第一参数传原始 device_id，确保规范键与历史回退键一并删除
        self.device_cred
            .delete(device_id, Some(device_id), move |result| {
                events.send(Event::AutoUnlock(AutoUnlockEvent::CredDeleted {
                    device_key: dk_reply,
                    from_device_info_seq,
                    result,
                }));
            });
    }

    // ===== 内部辅助 =====

    pub(super) fn discard_pending_password_verify(&mut self, session_still_running: bool) {
        if self.auto_unlock.pending_password_verify.take().is_some()
            && session_still_running
            && self.session.as_ref().is_some_and(|s| s.handle.is_running())
        {
            self.auto_unlock.orphaned_verify_replies =
                self.auto_unlock.orphaned_verify_replies.saturating_add(1);
        }
    }

    pub(super) fn abort_pending_password_verify_if_active_disconnected(&mut self) {
        if let Some(pending) = self.auto_unlock.pending_password_verify.take() {
            if pending.seq == self.auto_unlock.device_info_seq {
                self.auto_unlock.device_info_busy = false;
                let _ = self.set_device_info_auto_unlock_error("会话已断开，在线密码校验已中止");
                let _ = self.sync_device_info_auto_unlock_ui();
            }
        }
    }

    fn active_session_supports_password_verify(&self, canonical_key: &str) -> bool {
        let Some(active) = self.session.as_ref() else {
            return false;
        };
        if !active.handle.is_running()
            || active.watch_only
            || !matches!(self.session_view, SessionView::Negotiated { .. })
        {
            return false;
        }
        let same_device = canonical_device_cred_key(&active.target_id, Some(&active.target_id))
            .as_deref()
            == Some(canonical_key);
        same_device && active.handle.peer_supports_password_verify()
    }

    fn clear_device_info_password_inputs(&self) {
        if let Some(b) = self.find_opt::<PasswordBox>("DeviceAutoUnlockPwBox") {
            let _ = b.SetPassword(HSTRING::new());
        }
        if let Some(b) = self.find_opt::<TextBox>("DeviceAutoUnlockUserBox") {
            let _ = b.SetText(HSTRING::new());
        }
    }

    pub(super) fn set_device_info_auto_unlock_error(&self, msg: &str) -> Result<()> {
        self.label("DeviceAutoUnlockError", msg)?;
        self.set_visible("DeviceAutoUnlockError", !msg.is_empty())
    }
}
