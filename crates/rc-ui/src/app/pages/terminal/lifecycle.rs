//! W3 终端与桌面会话解耦生命周期：
//! - 关闭桌面会话窗且终端窗仍开时：降级为无头纯工具会话（保留 `ui_panel_surface` 防二次重开黑屏）；
//! - 独立终端窗热升级回桌面：若已有保留的 `ui_panel_surface` 则原地 `rebind_to_panel`，否则新建表面；
//! - 关闭独立终端窗：仅发 `Detach`（保留远端后台 PTY），仅当无桌面窗且无活跃单应用窗时才断开底层会话；
//! - 断线与重连：不自动关闭终端窗口，边沿触发断线提示并在重连就绪后自动刷新列表与重新附着。

use rc_client_core::session_bridge::SessionCommand;
use windows::core::Result;
use windows::UI::Xaml::Controls::SwapChainPanel;

use crate::app::actions::LaunchUiTarget;
use crate::app::{App, Page};

impl App {
    /// 当用户关闭桌面 `SessionWindow` 时，是否应降级为无头终端会话而非直接断开底层连接。
    pub(crate) fn should_downgrade_session_to_headless(&self) -> bool {
        self.term.host.is_some() && self.session.as_ref().is_some_and(|s| s.handle.is_running())
    }

    /// 桌面窗关闭时平滑降级为无头纯工具会话（保持底层连接、单应用窗口与 `TerminalWindow` 零中断）。
    pub(crate) fn downgrade_session_to_headless(&mut self) -> Result<()> {
        // 先退出沉浸全屏，防止 500ms 退役窗口与 SetMediaPaused 竞态
        if self.fullscreen {
            self.fullscreen = false;
            self.sync_fullscreen_chrome();
        }
        self.start_retiring_active_immersive(false);
        self.release_pressed_input();

        if let Some(active) = self.session.as_mut() {
            active
                .handle
                .send(SessionCommand::SetMediaPaused { paused: true });
            // 仅静默暂停会话音频，绝不覆写用户持久化的 `local_prefs.audio_muted`
            active
                .handle
                .send(SessionCommand::SetAudioMuted { muted: true });
            active.tools_only = true;
        }
        self.last_connect_tools_only = true;

        // 解绑 SessionPanel 并保留 `ui_panel_surface` / `session_panel_raw` 供再次打开桌面时原地 rebind
        if let Some(mut subs) = self.panel_layout_subs.take() {
            subs.revoke();
        }
        if let Some(mut subs) = self.panel_pointer_subs.take() {
            subs.revoke();
        }
        if let Some(ui_handle) = self.ui_panel_surface.as_ref() {
            ui_handle.state().control().hud().set_visible(false);
            if self.retiring_immersive.is_none() {
                ui_handle.state().clear_pending_retarget();
                ui_handle.state().set_ui_waker(None);
            }
            if let Some(panel) = self.find_opt::<SwapChainPanel>("SessionPanel") {
                crate::media::graphics::unbind_panel_swapchain(&panel);
            }
        }
        self.tool_panel_visible = false;
        self.tool_splitter_drag = None;
        self.stage_sync.detach_window();
        crate::ui::shortcut_hook::set_overlay_open(false);
        if let Some(host) = self.session_host.take() {
            host.close();
        }
        self.sync_pointer_context();
        self.sync_terminal_window_ui()?;
        self.render_p2_session_bar()?;
        if self.page == Page::DeviceDetail {
            self.render_p1()?;
        }
        self.sync_proxy_hide_guard();
        Ok(())
    }

    /// 若之前从桌面降级保留了 `ui_panel_surface`，将其重新绑定到新创建的 `SessionPanel` 避免二次打开黑屏。
    pub(crate) fn try_rebind_preserved_panel_surface(&mut self) -> Result<bool> {
        let Some(ui_handle) = self.ui_panel_surface.as_ref() else {
            return Ok(false);
        };
        let panel: SwapChainPanel = self.find("SessionPanel")?;
        ui_handle.rebind_to_panel(&panel).map_err(|err| {
            windows::core::Error::new(
                windows::core::HRESULT(0x8000_4005u32 as i32),
                format!("重新绑定会话画面表面失败：{err}").into(),
            )
        })?;
        let notifier = self.events.notifier;
        ui_handle
            .state()
            .set_ui_waker(Some(std::sync::Arc::new(move || notifier.notify())));
        if self.retiring_immersive.is_none() {
            ui_handle.state().clear_pending_retarget();
        }
        self.session_panel_raw = Some(ui_handle.chain_raw());
        self.sync_pointer_context();
        Ok(true)
    }

    /// 独立终端窗口收到关闭请求（点击 `×` / Alt+F4）：
    /// 1. 仅对活跃终端发送 `Detach`（保留远端后台 PTY）；
    /// 2. 销毁独立终端窗口；
    /// 3. 仅当无桌面会话窗口且无活跃单应用镜像窗时，断开无头底层会话。
    pub(crate) fn handle_terminal_window_close_request(&mut self) -> Result<()> {
        self.close_terminal_window(true);
        let keep_session = self.session_host.is_some() || self.window_mode.has_active_windows();
        let has_terminal_session_work = self.session.is_some()
            || self.connect_cancel_flag.is_some()
            || self.pending_reconnect_tick.is_some()
            || self.session_switch_reconnect.is_some()
            || self.pending_launch_target == Some(LaunchUiTarget::HeadlessTerminal);
        if !keep_session && has_terminal_session_work {
            self.stage_close_action(false)?;
        }
        Ok(())
    }

    /// 新建连接或切换目标设备时重置终端锁屏/远程字体/输入队列；若更换设备则一并重置多会话与画布。
    pub(crate) fn reset_terminal_for_new_connect(&mut self, target_id: &str) {
        let switched_device =
            !self.term.lock.device_key.is_empty() && self.term.lock.device_key != target_id;
        self.term.lock.reset_for_session(target_id.to_string());
        self.term.fonts.reset_remote_for_session();
        self.term.input_queue.clear(None);
        self.term.last_session_running = false;
        self.term.lock_password_visible = false;
        self.clear_lock_password_inputs();
        if switched_device {
            self.term.manager.reset_for_new_target();
            self.terminal.reset();
            self.terminal_view.invalidate();
            self.terminal_dirty = true;
            let _ = self.close_terminal_rename_modal();
            let _ = self.dismiss_terminal_more_menu();
        } else if self.term.manager.notice_message.is_some() {
            self.term.manager.notice_message = Some("正在重新连接…".to_string());
            self.term.manager.notice_allow_reconnect = false;
        }
        if self.term.host.is_some() {
            let _ = self.close_terminal_font_modal();
            let name = self.device_name_by_id(target_id);
            if let Some(host) = self.term.host.as_ref() {
                host.set_title(&format!("{name} - 远程终端"));
            }
            let _ = self.sync_terminal_lock_ui();
            let _ = self.sync_terminal_window_ui();
        }
    }

    /// 会话协商就绪（`SessionUpdate::Negotiated`）：通知终端管理器拉取列表并按需自动重附着。
    pub(crate) fn on_terminal_session_connected(&mut self) -> Result<()> {
        self.term.last_session_running = true;
        self.sync_terminal_allowed();
        if self.term.host.is_none() {
            return Ok(());
        }
        if self.terminal_allowed && !self.term.lock.is_blocking() {
            let (cols, rows) = self.current_terminal_u16_dims();
            let acts = self.term.manager.on_session_ready(cols, rows);
            self.apply_terminal_actions(acts)?;
            self.maybe_prefetch_saved_remote_font();
        }
        self.sync_terminal_window_ui()?;
        self.sync_terminal_lock_ui()
    }

    /// 会话运行态边沿跌落（`running: true -> false`）：绝不销毁 `TerminalWindow`，保留画面并展示断线/重连状态。
    pub(crate) fn on_terminal_session_disconnected(
        &mut self,
        reason: &str,
        will_reconnect: bool,
    ) -> Result<()> {
        if self.term.host.is_none() {
            return Ok(());
        }
        // 断线时立刻复位锁屏门禁并废弃在途 DPAPI，避免高 ZIndex 的锁屏层永久遮挡断线与重连提示
        let dk = self.term.lock.device_key.clone();
        self.term.lock.reset_for_session(dk);
        self.term.lock_password_visible = false;
        self.clear_lock_password_inputs();
        let _ = self.sync_terminal_lock_ui();
        let acts =
            self.term
                .manager
                .on_disconnected(reason, true, !will_reconnect, !will_reconnect);
        self.apply_terminal_actions(acts)?;
        self.sync_terminal_window_ui()
    }

    /// 从当前权限与观看态同步 `self.terminal_allowed`。
    pub(crate) fn sync_terminal_allowed(&mut self) {
        let watch_only = self.session.as_ref().is_some_and(|s| s.watch_only);
        self.terminal_allowed = self.tool_perms.allow_terminal && !watch_only;
    }

    /// 在终端窗口断线提示浮层点击「重新连接」：底层会话仍健康时绝不断线（就绪时仅原地重试附着/刷列表），否则重连原设备。
    pub(crate) fn trigger_terminal_reconnect(&mut self) -> Result<()> {
        if self.session.as_ref().is_some_and(|s| s.handle.is_running()) {
            if !self.is_terminal_session_ready() {
                return self.sync_terminal_window_ui();
            }
            let (cols, rows) = self.current_terminal_u16_dims();
            let acts = if let Some(tid) = self.term.manager.active_term_id {
                self.term.manager.request_open_session(tid, cols, rows)
            } else {
                self.term.manager.on_session_ready(cols, rows)
            };
            self.apply_terminal_actions(acts)?;
            return self.sync_terminal_window_ui();
        }
        if self.connect_cancel_flag.is_some() {
            return Ok(());
        }
        let target_id = self
            .last_connect_target
            .as_ref()
            .map(|(id, _)| id.clone())
            .or_else(|| self.session.as_ref().map(|s| s.target_id.clone()));
        let Some(code) = target_id else {
            return Ok(());
        };
        let target = if self.session_host.is_some() {
            LaunchUiTarget::Desktop
        } else {
            LaunchUiTarget::HeadlessTerminal
        };
        let tools_only = matches!(target, LaunchUiTarget::HeadlessTerminal);
        let takeover = self.session_preempted || self.session_ended_busy_controlled;
        self.pending_launch_target = Some(target);
        self.launch_session_with_options(&code, takeover, Some(false), tools_only, target)
    }
}
