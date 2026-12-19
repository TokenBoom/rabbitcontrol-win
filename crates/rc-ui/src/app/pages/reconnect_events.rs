//! 后台服务事件、桌面切换（`SessionSwitching`）8 次 25s 退避重连与建连错误分派（拆自 `app/mod.rs`）。

use windows::core::Result;

use super::super::App;
use super::proxy_sync;
use crate::biz::autostart::AutoStartResult;
use crate::biz::reconnect::{next_auto_reconnect_step, SessionSwitchReconnect};
use crate::biz::session::{self as sess, SessionView};

impl App {
    pub(crate) fn on_autostart_probed(&mut self, probe_gen: u64, state: AutoStartResult) {
        if probe_gen != self.autostart_probe_gen || self.handoff_in_flight {
            return;
        }
        self.autostart_running = state.running;
        self.sync_daemon_managed_from_autostart(&state);
        let _ = self.set_switch_on("AutoStartToggle", state.running);
        let caption = proxy_sync::format_autostart_caption(&state);
        let _ = self.label("AutoStartCaption", &caption);
    }

    pub(crate) fn on_autostart_finished(
        &mut self,
        result: std::result::Result<AutoStartResult, (String, bool)>,
    ) -> Result<()> {
        self.handoff_in_flight = false;
        self.set_busy(false)?;
        match result {
            Ok(state) => {
                self.autostart_running = state.running;
                let fallback = self.prefs.lock().unwrap().clone();
                match super::settings_page::update_default_prefs_locked(&fallback, |disk| {
                    disk.autostart = state.running;
                }) {
                    Ok(merged) => {
                        *self.prefs.lock().unwrap() = merged;
                    }
                    Err(err) => {
                        tracing::warn!("[autostart] 同步 autostart 偏好失败：{err}");
                    }
                }
                self.sync_daemon_managed_from_autostart(&state);
                self.set_switch_on("AutoStartToggle", state.running)?;
                let caption = proxy_sync::format_autostart_caption(&state);
                self.label("AutoStartCaption", &caption)?;
                self.restart_auth_maintainer();
            }
            Err((err, actual_running)) => {
                self.autostart_running = actual_running;
                if !actual_running || !crate::biz::daemon_auth::is_standard_user_config_dir() {
                    self.daemon_managed_cached = false;
                    self.known_auth_epoch = 0;
                }
                let _ = self.set_switch_on("AutoStartToggle", actual_running);
                // 提权被取消 / 失败：用错误目录里 Windows 专属的那条说法（带「去哪儿开」的建议）
                let caption = if err.contains("UAC") {
                    rc_appcore::auth_text::uac_required_text()
                } else {
                    format!("失败：{err}")
                };
                self.label("AutoStartCaption", &caption)?;
                self.restart_auth_maintainer();
            }
        }
        Ok(())
    }

    pub(crate) fn on_daemon_cert_synced(&mut self, epoch: Option<u64>) {
        if let Some(ep) = epoch {
            if self.daemon_managed_cached && ep > self.known_auth_epoch {
                self.known_auth_epoch = ep;
            }
        }
        if !self.proxy_mode {
            let _ = self.host_rt.refresh_mtls(&self.auth.manager());
        }
        let _ = self.refresh_cert_status();
        if let Some(id) = self.auth.server_config().cached_device_id {
            let _ = self.label(
                "LocalIdText",
                &rc_client_core::server_config::format_device_id(&id),
            );
        }
    }

    pub(crate) fn on_host_temp_code_rotated(
        &mut self,
        result: std::result::Result<String, String>,
    ) -> Result<()> {
        match result {
            Ok(code) => {
                if !code.is_empty() {
                    self.proxy_view.snapshot.temp_code = Some(code);
                }
                self.refresh_host_code()?;
                self.show_toast("临时验证码已刷新，旧码立即作废")
            }
            Err(err) => self.show_toast(&err),
        }
    }

    pub(crate) fn on_local_host_disconnect_finished(
        &mut self,
        seq: u64,
        result: std::result::Result<(), String>,
    ) -> Result<()> {
        if seq == self.host_banner_disconnect_seq {
            self.finish_disconnect_ui()?;
        }
        if let Err(err) = result {
            self.show_toast(&err)?;
        }
        Ok(())
    }

    pub(crate) fn on_session_launch_error(
        &mut self,
        takeover: bool,
        watch_only: bool,
        tools_only: bool,
        target_id: &str,
        message: String,
    ) -> Result<()> {
        let is_auto_retry =
            self.auto_reconnect_in_flight && self.reconnect_target.as_deref() == Some(target_id);
        self.auto_reconnect_in_flight = false;
        let is_switch_retry = self
            .session_switch_reconnect
            .as_ref()
            .is_some_and(|sw| sw.target_id == target_id && sw.in_flight_attempt);
        if is_switch_retry
            && !takeover
            && !self.manual_disconnect
            && !sess::is_target_in_session(&message)
            && SessionSwitchReconnect::is_transient_launch_error(&message)
            && self.schedule_next_session_switch_attempt()
        {
            // 桌面交接期瞬态建连失败：保留会话窗口并进入下一次退避重试
            self.apply_session_view();
            return Ok(());
        }
        self.session_switch_reconnect = None;
        if is_auto_retry
            && !takeover
            && !self.manual_disconnect
            && !sess::is_target_in_session(&message)
            && SessionSwitchReconnect::is_transient_launch_error(&message)
            && self.schedule_next_auto_reconnect(target_id.to_string(), &message)
        {
            // 常规 8 阶自动重连遇瞬态建连失败（如 Wi-Fi 切换中短暂离线/超时）：继续按阶梯退避等待下一次重试
            self.session_view = SessionView::Ended(message);
            self.apply_session_view();
            return Ok(());
        }
        self.reconnect_attempts = 0;
        self.reconnect_target = None;
        // 目标正被别的设备控制、而我们手上的名单过期了没拦住：直接切常驻接管面板或问要不要接管
        if !takeover && sess::is_target_in_session(&message) {
            // 名单过期了：重新拉一遍，设备的「被控中」标记跟上
            self.refresh_devices_silently()?;
            if !tools_only {
                self.pending_launch_target = None;
            }
            if self.session_host.is_some() {
                self.pending_launch_target = None;
                self.session_ended_busy_controlled = true;
                self.session_view = SessionView::Ended(message.clone());
                self.apply_session_view();
                if self.term.host.is_some() {
                    let _ = self.on_terminal_session_disconnected(&message, false);
                }
            } else {
                self.open_takeover_prompt(
                    target_id,
                    Some(&message),
                    if tools_only {
                        Some(false)
                    } else {
                        Some(watch_only)
                    },
                )?;
            }
        } else {
            self.pending_launch_target = None;
            self.label("AssistError", &format!("连接失败：{message}"))?;
            if is_switch_retry || is_auto_retry {
                // 桌面交接或常规 8 阶自动重连耗尽/遇终态错误：若存在桌面窗必须显式关闭防僵尸窗；终端窗保留并展示断线提示
                if self.session_host.is_some() {
                    self.stage_close_action(false)?;
                }
                if self.term.host.is_some() {
                    let _ = self.on_terminal_session_disconnected(&message, false);
                }
                self.show_toast(&format!("重连失败：{message}"))?;
            } else {
                self.session_view = SessionView::Ended(message.clone());
                self.apply_session_view();
                if self.term.host.is_some() {
                    let _ = self.on_terminal_session_disconnected(&message, false);
                }
            }
        }
        Ok(())
    }

    /// 按 8 阶退避表（`[1, 2, 3, 5, 8, 10, 10, 10]`s，总计 ~49s）预约下一次常规自动重连；
    /// 耗尽 8 次返回 `false`。
    pub(crate) fn schedule_next_auto_reconnect(&mut self, target_id: String, reason: &str) -> bool {
        let Some((attempt, total, delay_secs, delay_ticks)) =
            next_auto_reconnect_step(self.reconnect_attempts)
        else {
            return false;
        };
        self.reconnect_target = Some(target_id);
        self.pending_reconnect_tick = Some(self.tick + delay_ticks);
        self.set_session_overlay(
            &format!(
                "连接已断开（{reason}），{delay_secs} 秒后自动重连（第 {attempt}/{total} 次）…"
            ),
            true,
        );
        true
    }

    pub(crate) fn on_session_ended_reconnect(&mut self, reason: &str, recoverable: bool) {
        self.auto_reconnect_in_flight = false;
        if self.pending_reconnect_tick.is_some() || self.manual_disconnect {
            return;
        }
        if !self.session_seen_connected
            && self
                .session_switch_reconnect
                .as_ref()
                .is_some_and(|sw| sw.in_flight_attempt)
        {
            if !SessionSwitchReconnect::is_non_retryable_session_end(
                self.session_preempted,
                self.session_ended_busy_controlled,
                reason,
            ) && self.schedule_next_session_switch_attempt()
            {
                // 已安排下一轮桌面交接重试，保持等待态不关闭窗口
            } else {
                self.session_switch_reconnect = None;
            }
        } else if recoverable && self.session_switch_reconnect.is_none() {
            let target = self
                .session
                .as_ref()
                .map(|s| s.target_id.clone())
                .or_else(|| self.reconnect_target.clone());
            if let Some(target_id) = target {
                if !self.schedule_next_auto_reconnect(target_id, reason) {
                    self.reconnect_attempts = 0;
                    self.reconnect_target = None;
                }
            }
        } else {
            self.reconnect_attempts = 0;
            self.reconnect_target = None;
        }
    }

    pub(crate) fn tick_pending_reconnect(&mut self) -> Result<()> {
        let Some(at) = self.pending_reconnect_tick else {
            return Ok(());
        };
        let Some(target) = self.reconnect_target.clone() else {
            return Ok(());
        };
        if self.tick < at
            || self.session.as_ref().map(|s| s.handle.is_running()) == Some(true)
            || self.connect_cancel_flag.is_some()
        {
            return Ok(());
        }
        self.pending_reconnect_tick = None;
        self.manual_disconnect = false;
        if let Some(sw) = self.session_switch_reconnect.as_mut() {
            let sw_target = sw.target_id.clone();
            let watch_only = sw.watch_only;
            let tools_only = sw.tools_only;
            sw.mark_attempt_dispatched();
            let launch_target =
                if tools_only && self.session_host.is_none() && self.term.host.is_some() {
                    crate::app::actions::LaunchUiTarget::HeadlessTerminal
                } else if tools_only {
                    crate::app::actions::LaunchUiTarget::ToolPanel(self.tool_tab.max(1))
                } else {
                    crate::app::actions::LaunchUiTarget::Desktop
                };
            if self.prepare_controlled_launch(&sw_target, Some(watch_only), Some(launch_target))? {
                // 抢在 begin_connect_attempt 之前标记重连态，杜绝与 on_tick 尾部 !session_running 竞态倒挂
                self.window_mode.on_reconnecting();
                self.launch_session_with_options(
                    &sw_target,
                    false,
                    Some(watch_only),
                    tools_only,
                    launch_target,
                )?;
            } else if self.logged_in
                && self.takeover_target.is_none()
                && self.effective_signal_device_id().is_none()
                && self.schedule_next_session_switch_attempt()
            {
                // 本端信令短暂未就绪：继续等待下一次 SessionSwitching 重试，不关窗放弃
                self.apply_session_view();
            } else {
                self.session_switch_reconnect = None;
                if self.takeover_target.is_none() {
                    if self.term.host.is_some() && self.session_host.is_none() {
                        let _ =
                            self.on_terminal_session_disconnected("远端桌面切换后重连失败", false);
                    } else {
                        // 耗尽或不可恢复时显式关闭会话窗口，防止留下空白僵尸窗与卡住 HIDE_INSTEAD_OF_CLOSE_UI
                        self.stage_close_action(false)?;
                    }
                    self.show_toast("远端桌面切换后重连失败")?;
                }
            }
        } else {
            self.reconnect_attempts += 1;
            let tools_only = self.last_connect_tools_only;
            let watch_only = self.last_connect_target.as_ref().map(|(_, w)| *w);
            let launch_target =
                if tools_only && self.session_host.is_none() && self.term.host.is_some() {
                    crate::app::actions::LaunchUiTarget::HeadlessTerminal
                } else if tools_only {
                    crate::app::actions::LaunchUiTarget::ToolPanel(self.tool_tab.max(1))
                } else {
                    crate::app::actions::LaunchUiTarget::Desktop
                };
            if self.prepare_controlled_launch(&target, watch_only, Some(launch_target))? {
                self.auto_reconnect_in_flight = true;
                self.window_mode.on_reconnecting();
                self.launch_session_with_options(
                    &target,
                    false,
                    watch_only,
                    tools_only,
                    launch_target,
                )?;
            } else if self.logged_in
                && self.takeover_target.is_none()
                && self.effective_signal_device_id().is_none()
                && self.schedule_next_auto_reconnect(target, "信令重连中")
            {
                // 本端切网后信令短暂离线：保留窗口并继续 8 阶自动重连，待信令/网络恢复自动拉起
                self.apply_session_view();
            } else {
                self.auto_reconnect_in_flight = false;
                self.reconnect_attempts = 0;
                self.reconnect_target = None;
                if self.takeover_target.is_none() {
                    if self.term.host.is_some() && self.session_host.is_none() {
                        let _ = self.on_terminal_session_disconnected("自动重连失败", false);
                    } else if self.session_host.is_some() {
                        // 常规 8 阶重连耗尽或目标不可再连：显式关闭会话窗，避免留下永久转圈的僵尸窗
                        self.stage_close_action(false)?;
                    }
                    self.show_toast("自动重连失败，请稍后重试")?;
                }
            }
        }
        Ok(())
    }
}
