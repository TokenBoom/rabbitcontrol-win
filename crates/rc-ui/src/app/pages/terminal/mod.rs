//! W3 独立远程终端窗口协调器（对齐 macOS `terminal.html` / `terminal.js`）。
//!
//! 拆分为 5 个单一职责子模块：
//! - `mod.rs`：窗口宿主、事件接线、统一 `TermWin*` 动作分发与 50ms tick 驱动；
//! - `sessions_ui.rs`：列表/实况双视图切换、会话卡片、重命名弹窗、更多菜单与 Toast；
//! - `lock_ui.rs`：锁屏二次验证门禁、明文切换与后台 DPAPI 异步读写/静默自动解锁；
//! - `fonts_ui.rs`：本机/远程字体设置弹窗、LRU 16 磁盘缓存、GDI 私有字体注册与画布重测；
//! - `lifecycle.rs`：无头终端降级/热升级桌面、关窗不杀后台 PTY 与断线重连同步。

mod fonts_ui;
mod lifecycle;
mod lock_ui;
mod sessions_ui;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use rc_client_core::session_bridge::ToolClientError;
use rc_tools::terminal::TerminalEvent as WireTerminalEvent;
use windows::core::{Interface, Result, HSTRING};
use windows::UI::Xaml::Controls::Primitives::{
    ButtonBase, RangeBase, RangeBaseValueChangedEventHandler, ToggleButton,
};
use windows::UI::Xaml::Controls::{CheckBox, Control, TextBox, TextChangedEventHandler};
use windows::UI::Xaml::Input::KeyEventHandler;
use windows::UI::Xaml::Media::Animation::Storyboard;
use windows::UI::Xaml::{RoutedEventHandler, UIElement, Visibility};

use crate::app::actions::{Action, Event, LaunchUiTarget};
use crate::app::App;
use crate::biz::terminal_fonts::{TerminalFontState, DEFAULT_TERMINAL_FONT_STACK};
use crate::biz::terminal_input_queue::{EnqueueOutcome, SendResult, TerminalInputQueue};
use crate::biz::terminal_lock::TerminalLockState;
use crate::biz::terminal_manager::{TerminalManager, TerminalViewMode};
use crate::ui::terminal_window::TerminalWindow;

/// 独立远程终端窗口的聚合运行态（作为单一字段挂载在 `App` 上，保持 `app/mod.rs` 精简）。
pub(crate) struct TerminalUiState {
    pub host: Option<TerminalWindow>,
    pub manager: TerminalManager,
    pub input_queue: TerminalInputQueue,
    pub lock: TerminalLockState,
    pub fonts: TerminalFontState,
    pub private_fonts: rc_win32core::terminal_font_win::PrivateFontRegistry,
    pub toast_until: Option<u64>,
    pub lock_password_visible: bool,
    pub more_menu_open: bool,
    pub font_ui_suppress: Arc<AtomicBool>,
    pub last_session_running: bool,
    pub last_applied_font_key: (String, u16),
}

impl Default for TerminalUiState {
    fn default() -> Self {
        Self {
            host: None,
            manager: TerminalManager::new(),
            input_queue: TerminalInputQueue::new(),
            lock: TerminalLockState::new(),
            fonts: TerminalFontState::new(),
            private_fonts: rc_win32core::terminal_font_win::PrivateFontRegistry::new(),
            toast_until: None,
            lock_password_visible: false,
            more_menu_open: false,
            font_ui_suppress: Arc::new(AtomicBool::new(false)),
            last_session_running: false,
            last_applied_font_key: (
                DEFAULT_TERMINAL_FONT_STACK.to_string(),
                rc_client_core::app_prefs::DEFAULT_TERMINAL_FONT_SIZE,
            ),
        }
    }
}

impl App {
    /// 在独立终端窗口 XAML 根内查找元素（不回退主窗/会话窗）。
    pub(crate) fn term_find<T: Interface>(&self, name: &str) -> Result<T> {
        let host = self.term.host.as_ref().ok_or_else(|| {
            windows::core::Error::new(
                windows::core::HRESULT(0x8000_4005u32 as i32),
                format!("终端窗口未打开：{name}").into(),
            )
        })?;
        host.root.FindName(name)?.cast()
    }

    /// 在独立终端窗口 XAML 根内可选查找元素。
    pub(crate) fn term_find_opt<T: Interface>(&self, name: &str) -> Option<T> {
        self.term
            .host
            .as_ref()
            .and_then(|host| host.root.FindName(name).ok())
            .and_then(|obj| obj.cast().ok())
    }

    pub(crate) fn term_label(&self, name: &str, text: &str) -> Result<()> {
        if let Some(tb) = self.term_find_opt::<windows::UI::Xaml::Controls::TextBlock>(name) {
            tb.SetText(HSTRING::from(text))?;
        }
        Ok(())
    }

    pub(crate) fn term_set_visible(&self, name: &str, visible: bool) -> Result<()> {
        if let Some(el) = self.term_find_opt::<UIElement>(name) {
            el.SetVisibility(if visible {
                Visibility::Visible
            } else {
                Visibility::Collapsed
            })?;
        }
        Ok(())
    }

    pub(crate) fn term_set_enabled(&self, name: &str, enabled: bool) -> Result<()> {
        if let Some(ctrl) = self.term_find_opt::<Control>(name) {
            ctrl.SetIsEnabled(enabled)?;
        }
        Ok(())
    }

    pub(crate) fn term_click(&self, name: &str, action: Action) -> Result<()> {
        let button: ButtonBase = self.term_find(name)?;
        let sender = self.sender();
        button.Click(RoutedEventHandler::new(move |_, _| {
            sender.send(Event::Click(action.clone()));
            Ok(())
        }))?;
        Ok(())
    }

    pub(crate) fn term_play_storyboard(&self, name: &str) -> Result<()> {
        let Some(host) = self.term.host.as_ref() else {
            return Ok(());
        };
        if let Ok(sb) = host
            .root
            .FindName(name)
            .and_then(|o| o.cast::<Storyboard>())
        {
            let _ = sb.Stop();
            let _ = sb.Begin();
        }
        Ok(())
    }

    /// 创建（若尚未创建）并前置独立远程终端窗口。
    pub(crate) fn ensure_terminal_window(&mut self, title: &str) -> Result<()> {
        if self.term.host.is_none() {
            let host = TerminalWindow::new()?;
            host.bind_title_bar("TermWinDragRegion")?;
            self.term.host = Some(host);
            self.wire_terminal_window()?;
            self.wire_terminal()?;
            self.sync_terminal_font_from_prefs();
            self.apply_terminal_font_to_canvas()?;
            self.sync_terminal_window_ui()?;
        }
        if let Some(host) = self.term.host.as_ref() {
            host.set_title(&format!("{title} - 远程终端"));
            host.show();
        }
        self.sync_proxy_hide_guard();
        Ok(())
    }

    /// 绑定独立远程终端窗口的静态交互控件。
    fn wire_terminal_window(&mut self) -> Result<()> {
        // 顶栏与系统窗口按钮
        self.term_click("TermWinBackBtn", Action::TermWinBackToList)?;
        self.term_click("TermWinMoreBtn", Action::TermWinMoreToggle)?;
        self.term_click("TermWinMoreMenuBackdrop", Action::TermWinMoreDismiss)?;
        self.term_click("TermWinMenuRename", Action::TermWinMenuRename)?;
        self.term_click("TermWinMenuTerminate", Action::TermWinMenuTerminate)?;
        self.term_click("TermWinNewLiveBtn", Action::TermWinNewLive)?;
        self.term_click("TermWinFontBtn", Action::TermWinFontOpen)?;
        self.term_click("TermWinOpenDesktopBtn", Action::TermWinOpenDesktop)?;
        self.term_click("TermWinMinimize", Action::TermWinMinimize)?;
        self.term_click("TermWinMaximize", Action::TermWinToggleMaximize)?;
        self.term_click("TermWinClose", Action::TermWinClose)?;

        // 列表视图按钮
        self.term_click("TermWinListRefreshBtn", Action::TermWinListRefresh)?;
        self.term_click("TermWinListCreateBtn", Action::TermWinListCreate)?;
        self.term_click("TermWinEmptyCreateBtn", Action::TermWinListCreate)?;

        // 实况视图辅助按钮
        self.term_click("TerminalBehind", Action::TerminalToBottom)?;
        self.term_click("TermWinNoticeReconnectBtn", Action::TermWinNoticeReconnect)?;
        self.term_click("TermWinOpenFontDirQuickBtn", Action::TermWinFontOpenDir)?;
        self.term_click(
            "TermWinDismissFallbackBtn",
            Action::TermWinFontDismissFallback,
        )?;

        // 锁屏门禁按钮与回车提交
        self.term_click("TermWinLockEyeBtn", Action::TermWinLockToggleEye)?;
        self.term_click("TermWinLockClearSavedBtn", Action::TermWinLockClearSaved)?;
        self.term_click("TermWinLockSubmitBtn", Action::TermWinLockSubmit)?;
        for input_name in [
            "TermWinLockUsername",
            "TermWinLockPassword",
            "TermWinLockPasswordPlain",
        ] {
            if let Some(el) = self.term_find_opt::<UIElement>(input_name) {
                let events = self.sender();
                el.KeyDown(KeyEventHandler::new(move |_, args| {
                    if let Some(args) = args {
                        if args.Key()? == windows::System::VirtualKey::Enter {
                            args.SetHandled(true)?;
                            events.send(Event::Click(Action::TermWinLockSubmit));
                        }
                    }
                    Ok(())
                }))?;
            }
        }
        // CheckBox 被静态核对要求有代码引用（实际值在提交时读取）
        let _ = self.term_find_opt::<CheckBox>("TermWinLockRemember");

        // 重命名弹窗
        self.term_click("TermWinRenameCloseBtn", Action::TermWinRenameClose)?;
        self.term_click("TermWinRenameCancelBtn", Action::TermWinRenameClose)?;
        self.term_click("TermWinRenameSaveBtn", Action::TermWinRenameSave)?;
        if let Some(input) = self.term_find_opt::<TextBox>("TermWinRenameInput") {
            let el: UIElement = input.cast()?;
            let events = self.sender();
            el.KeyDown(KeyEventHandler::new(move |_, args| {
                if let Some(args) = args {
                    match args.Key()? {
                        windows::System::VirtualKey::Enter => {
                            args.SetHandled(true)?;
                            events.send(Event::Click(Action::TermWinRenameSave));
                        }
                        windows::System::VirtualKey::Escape => {
                            args.SetHandled(true)?;
                            events.send(Event::Click(Action::TermWinRenameClose));
                        }
                        _ => {}
                    }
                }
                Ok(())
            }))?;
        }

        // 字体设置弹窗
        self.term_click("TermWinFontCloseBtn", Action::TermWinFontClose)?;
        self.term_click("TermWinFontCancelBtn", Action::TermWinFontClose)?;
        self.term_click("TermWinFontResetBtn", Action::TermWinFontReset)?;
        self.term_click("TermWinFontSaveBtn", Action::TermWinFontSave)?;
        self.term_click("TermWinFontOpenDirBtn", Action::TermWinFontOpenDir)?;
        self.term_click("TermWinFontRefreshBtn", Action::TermWinFontRefresh)?;
        for (name, tab) in [
            ("TermWinFontTabDefault", 0u8),
            ("TermWinFontTabLocal", 1u8),
            ("TermWinFontTabRemote", 2u8),
        ] {
            let toggle: ToggleButton = self.term_find(name)?;
            let btn: ButtonBase = toggle.cast()?;
            let events = self.sender();
            let suppress = Arc::clone(&self.term.font_ui_suppress);
            btn.Click(RoutedEventHandler::new(move |_, _| {
                if !suppress.load(Ordering::Acquire) {
                    events.send(Event::Click(Action::TermWinFontTab(tab)));
                }
                Ok(())
            }))?;
        }
        if let Some(search) = self.term_find_opt::<TextBox>("TermWinFontSearch") {
            let events = self.sender();
            let suppress = Arc::clone(&self.term.font_ui_suppress);
            let search_clone = search.clone();
            search.TextChanged(TextChangedEventHandler::new(move |_, _| {
                if !suppress.load(Ordering::Acquire) {
                    let q = search_clone.Text().unwrap_or_default().to_string();
                    events.send(Event::Click(Action::TermWinFontSearch(q)));
                }
                Ok(())
            }))?;
        }
        if let Some(mono) = self.term_find_opt::<CheckBox>("TermWinFontMonoOnly") {
            let toggle: ToggleButton = mono.cast()?;
            let events = self.sender();
            let suppress = Arc::clone(&self.term.font_ui_suppress);
            let toggle_ref = toggle.clone();
            let btn: ButtonBase = toggle.cast()?;
            btn.Click(RoutedEventHandler::new(move |_, _| {
                if !suppress.load(Ordering::Acquire) {
                    let checked = toggle_ref
                        .IsChecked()
                        .ok()
                        .and_then(|r| r.Value().ok())
                        .unwrap_or(true);
                    events.send(Event::Click(Action::TermWinFontMonoOnly(checked)));
                }
                Ok(())
            }))?;
        }
        if let Some(slider) = self.term_find_opt::<RangeBase>("TermWinFontSizeSlider") {
            let events = self.sender();
            let suppress = Arc::clone(&self.term.font_ui_suppress);
            slider.ValueChanged(RangeBaseValueChangedEventHandler::new(move |_, args| {
                if !suppress.load(Ordering::Acquire) {
                    if let Some(args) = args {
                        let val = args.NewValue()?.round().clamp(11.0, 24.0) as u16;
                        events.send(Event::Click(Action::TermWinFontSizeChanged(val)));
                    }
                }
                Ok(())
            }))?;
        }
        Ok(())
    }

    /// 销毁独立远程终端窗口并释放本地画布元素池；`send_detach` 为真时仅发 `Detach` 保留远端后台 PTY。
    pub(crate) fn close_terminal_window(&mut self, send_detach: bool) {
        if send_detach {
            let session_ready = self.session.as_ref().is_some_and(|s| s.handle.is_running());
            let actions = self.term.manager.on_window_closing(session_ready);
            let _ = self.apply_terminal_actions(actions);
            if let Some(active) = self.session.as_ref() {
                if active.handle.is_running() {
                    let _ = active.handle.tools().detach_all_terminals();
                }
            }
        }
        self.term.input_queue.clear(None);
        self.term.more_menu_open = false;
        self.term.fonts.close_modal();
        self.term.toast_until = None;
        self.terminal_resize_due = None;
        self.terminal_focused = false;
        self.terminal_composing = false;
        #[cfg(debug_assertions)]
        {
            self.terminal_demo = None;
        }
        self.terminal_view.reset_pool();
        if let Some(host) = self.term.host.take() {
            host.close();
        }
        self.sync_proxy_hide_guard();
    }

    /// 针对指定设备打开独立远程终端（同设备已连复用当前会话；未连则建立无头纯工具会话）。
    pub(crate) fn open_terminal_for_device(&mut self, code: &str) -> Result<()> {
        let same_running = self
            .session
            .as_ref()
            .is_some_and(|s| s.target_id == code && s.handle.is_running());
        if same_running {
            self.pending_launch_target = None;
            return self.open_terminal_for_current_session();
        }
        if !self.prepare_controlled_launch(
            code,
            Some(false),
            Some(LaunchUiTarget::HeadlessTerminal),
        )? {
            return Ok(());
        }
        self.session_switch_reconnect = None;
        self.pending_reconnect_tick = None;
        self.launch_session_with_options(
            code,
            false,
            Some(false),
            true,
            LaunchUiTarget::HeadlessTerminal,
        )
    }

    /// 在当前活跃会话上打开或前置独立远程终端窗口。
    pub(crate) fn open_terminal_for_current_session(&mut self) -> Result<()> {
        let Some((target_id, target_name, running)) = self.session.as_ref().map(|s| {
            (
                s.target_id.clone(),
                s.target_name.clone(),
                s.handle.is_running(),
            )
        }) else {
            return Ok(());
        };
        if self.term.lock.device_key != target_id {
            self.term.lock.reset_for_session(target_id);
            self.term.fonts.reset_remote_for_session();
            self.term.manager.reset_for_new_target();
        }
        self.ensure_terminal_window(&target_name)?;
        self.sync_terminal_allowed();
        self.sync_terminal_window_ui()?;
        self.sync_terminal_lock_ui()?;
        if running && self.terminal_allowed && !self.term.lock.is_blocking() {
            if let Some(active) = self.session.as_ref() {
                let _ = active.handle.tools().terminal_list();
            }
            self.maybe_prefetch_saved_remote_font();
        }
        Ok(())
    }

    /// 处理全部 `TermWin*` 动作；返回 `Ok(true)` 表示已消费。
    pub(crate) fn dispatch_terminal_action(&mut self, action: Action) -> Result<bool> {
        match action {
            Action::TermWinBackToList => {
                let ready = self.is_terminal_session_ready();
                let acts = self.term.manager.request_return_to_list(ready);
                self.apply_terminal_actions(acts)?;
                self.sync_terminal_window_ui()?;
            }
            Action::TermWinListRefresh => {
                if let Some(active) = self.session.as_ref() {
                    if let Err(err) = active.handle.tools().terminal_list() {
                        self.show_terminal_toast(&format!("刷新列表失败：{err}"))?;
                    }
                }
            }
            Action::TermWinListCreate => {
                if !self.terminal_allowed {
                    self.show_terminal_toast("对端未开启远程终端权限")?;
                    return Ok(true);
                }
                let acts = self.term.manager.request_create_background(self.tick);
                self.apply_terminal_actions(acts)?;
                self.sync_terminal_window_ui()?;
            }
            Action::TermWinOpenSession(term_id) => {
                if !self.terminal_allowed {
                    self.show_terminal_toast("对端未开启远程终端权限")?;
                    return Ok(true);
                }
                let (cols, rows) = self.current_terminal_u16_dims();
                let acts = self.term.manager.request_open_session(term_id, cols, rows);
                self.apply_terminal_actions(acts)?;
                self.sync_terminal_window_ui()?;
            }
            Action::TermWinRenameStart(term_id) => {
                self.open_terminal_rename_modal(term_id)?;
            }
            Action::TermWinTerminateSession(term_id) => {
                let acts = self.term.manager.request_terminate(term_id);
                self.apply_terminal_actions(acts)?;
                self.sync_terminal_window_ui()?;
            }
            Action::TermWinMoreToggle => {
                self.toggle_terminal_more_menu()?;
            }
            Action::TermWinMoreDismiss => {
                self.dismiss_terminal_more_menu()?;
            }
            Action::TermWinMenuRename => {
                self.dismiss_terminal_more_menu()?;
                if let Some(tid) = self.term.manager.active_term_id {
                    self.open_terminal_rename_modal(tid)?;
                }
            }
            Action::TermWinMenuTerminate => {
                self.dismiss_terminal_more_menu()?;
                if let Some(tid) = self.term.manager.active_term_id {
                    let acts = self.term.manager.request_terminate(tid);
                    self.apply_terminal_actions(acts)?;
                    self.sync_terminal_window_ui()?;
                }
            }
            Action::TermWinNewLive => {
                if !self.terminal_allowed {
                    self.show_terminal_toast("对端未开启远程终端权限")?;
                    return Ok(true);
                }
                let (cols, rows) = self.current_terminal_u16_dims();
                let acts = self
                    .term
                    .manager
                    .request_create_and_attach(self.tick, cols, rows);
                self.apply_terminal_actions(acts)?;
                self.sync_terminal_window_ui()?;
            }
            Action::TermWinOpenDesktop => {
                self.upgrade_current_session_to_desktop(Some(false))?;
            }
            Action::TermWinMinimize => {
                if let Some(host) = self.term.host.as_ref() {
                    host.minimize();
                }
            }
            Action::TermWinToggleMaximize => {
                if let Some(host) = self.term.host.as_ref() {
                    host.toggle_maximize();
                }
                self.sync_terminal_maximize_glyph();
            }
            Action::TermWinClose => {
                self.handle_terminal_window_close_request()?;
            }
            Action::TermWinNoticeReconnect => {
                self.trigger_terminal_reconnect()?;
            }
            Action::TermWinLockToggleEye => {
                self.on_terminal_lock_toggle_eye()?;
            }
            Action::TermWinLockSubmit => {
                self.on_terminal_lock_submit()?;
            }
            Action::TermWinLockClearSaved => {
                self.on_terminal_lock_clear_saved()?;
            }
            Action::TermWinRenameClose => {
                self.close_terminal_rename_modal()?;
            }
            Action::TermWinRenameSave => {
                self.submit_terminal_rename_modal()?;
            }
            Action::TermWinFontOpen => {
                self.open_terminal_font_modal()?;
            }
            Action::TermWinFontClose => {
                self.close_terminal_font_modal()?;
            }
            Action::TermWinFontTab(tab) => {
                self.on_terminal_font_tab(tab)?;
            }
            Action::TermWinFontSearch(q) => {
                self.on_terminal_font_search(q)?;
            }
            Action::TermWinFontMonoOnly(only) => {
                self.on_terminal_font_mono_only(only)?;
            }
            Action::TermWinFontRefresh => {
                self.on_terminal_font_refresh()?;
            }
            Action::TermWinFontSelect(id, family) => {
                self.on_terminal_font_select(id, family)?;
            }
            Action::TermWinFontSizeChanged(size) => {
                self.on_terminal_font_size_changed(size)?;
            }
            Action::TermWinFontReset => {
                self.on_terminal_font_reset()?;
            }
            Action::TermWinFontSave => {
                self.on_terminal_font_save()?;
            }
            Action::TermWinFontOpenDir => {
                self.on_terminal_font_open_dir()?;
            }
            Action::TermWinFontDismissFallback => {
                self.on_terminal_font_dismiss_fallback()?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// 排空远端 W3 终端通道事件并更新双视图 / 画布 / 字体状态。
    pub(crate) fn drain_terminal_events(&mut self) {
        let mut events = Vec::new();
        if let Some(active) = self.session.as_ref() {
            while let Some(ev) = active.handle.try_recv_terminal_event() {
                events.push(ev);
            }
        }
        if events.is_empty() {
            return;
        }
        let (cols, rows) = self.current_terminal_u16_dims();
        let mut ui_dirty = false;
        for ev in events {
            match ev {
                WireTerminalEvent::FontList { fonts } => {
                    let _ = self.on_terminal_remote_font_list(fonts);
                }
                WireTerminalEvent::FontReady {
                    font_id,
                    family,
                    ok,
                    error,
                    ..
                } => {
                    let _ = self.on_terminal_remote_font_ready(font_id, family, ok, error);
                }
                other => {
                    let is_output = matches!(other, WireTerminalEvent::Output { .. });
                    let actions = self.term.manager.handle_event(other, cols, rows);
                    let _ = self.apply_terminal_actions(actions);
                    if !is_output {
                        ui_dirty = true;
                    }
                }
            }
        }
        // 将 VT 解析出的 OSC 0/2 标题与 OSC 7 工作目录同步到顶栏副标题与列表元数据
        if self.term.manager.view_mode == TerminalViewMode::Live {
            let title = self.terminal.screen().title().to_string();
            let cwd = self.terminal.screen().cwd().to_string();
            if self.term.manager.update_active_osc(
                (!title.is_empty()).then_some(title.as_str()),
                (!cwd.is_empty()).then_some(cwd.as_str()),
            ) {
                ui_dirty = true;
            }
        }
        if ui_dirty {
            let _ = self.sync_terminal_window_ui();
        }
        // 屏幕模型对远端查询（DA / DSR）的应答经输入队列回传
        let replies = self.terminal.take_responses();
        if !replies.is_empty() {
            let _ = self.send_terminal_input(&replies);
        }
    }

    /// 独立终端窗口每 50ms tick 驱动（不依赖 `SessionWindow` 存在）。
    pub(crate) fn terminal_tick(&mut self) -> Result<()> {
        if crate::ui::terminal_window::take_close_request() {
            self.handle_terminal_window_close_request()?;
        }
        if self.term.host.is_none() && !self.term.input_queue.has_pending() {
            return Ok(());
        }
        if crate::ui::terminal_window::take_window_state_dirty() {
            self.sync_terminal_maximize_glyph();
        }
        let prev_mode = self.term.manager.view_mode;
        if self.term.manager.on_tick(self.tick) {
            if self.term.manager.view_mode != prev_mode {
                self.sync_terminal_window_ui()?;
            } else {
                self.sync_terminal_topbar_and_list_busy()?;
            }
        }
        if self.term.lock.on_tick(self.tick) {
            self.sync_terminal_lock_ui()?;
        }
        if self
            .term
            .toast_until
            .is_some_and(|until| self.tick >= until)
        {
            self.term.toast_until = None;
            let _ = self.term_set_visible("TermWinToast", false);
        }
        // 排空分块输入队列（带 QueueFull 200-tick 退避与每拍上限 4 块）
        self.drain_terminal_input_queue()?;

        // 面板尺寸稳定后通知远端 PTY 调整行列
        if self.terminal_resize_due.is_some_and(|due| self.tick >= due) {
            self.terminal_resize_due = None;
            let (cols, rows) = self.current_terminal_u16_dims();
            if let (Some(term_id), Some(active)) =
                (self.term.manager.active_term_id, self.session.as_ref())
            {
                if self.term.manager.is_active_connected() {
                    if let Err(err) = active.handle.tools().terminal_resize(term_id, cols, rows) {
                        let _ = self.show_terminal_toast(&format!("调整终端尺寸失败：{err}"));
                    }
                }
            }
        }
        self.render_terminal()
    }

    /// 将键盘/文本输入入队（分块、限流、支持 Ctrl+C 中止超长粘贴）。
    pub(crate) fn enqueue_terminal_input_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        let Some(term_id) = self.term.manager.active_term_id else {
            return Ok(());
        };
        if !self.term.manager.is_active_connected() {
            return Ok(());
        }
        match self.term.input_queue.enqueue_bytes(term_id, bytes) {
            EnqueueOutcome::Queued => self.drain_terminal_input_queue(),
            EnqueueOutcome::AbortedPaste => {
                let _ = self.show_terminal_toast("已中止剩余粘贴并发送 Ctrl+C");
                self.drain_terminal_input_queue()
            }
            EnqueueOutcome::TooLarge => {
                self.show_terminal_toast("待发送输入超过 16 MiB 上限，请分段输入")
            }
        }
    }

    /// 将剪贴板大段文本入队（支持括号粘贴分块与 UTF-8 安全切片）。
    pub(crate) fn enqueue_terminal_paste_text(&mut self, text: &str) -> Result<()> {
        let Some(term_id) = self.term.manager.active_term_id else {
            return Ok(());
        };
        if !self.term.manager.is_active_connected() {
            return Ok(());
        }
        let bracketed = self.terminal.screen().bracketed_paste();
        match self
            .term
            .input_queue
            .enqueue_paste(term_id, text, bracketed)
        {
            EnqueueOutcome::Queued | EnqueueOutcome::AbortedPaste => {
                self.drain_terminal_input_queue()
            }
            EnqueueOutcome::TooLarge => {
                self.show_terminal_toast("粘贴内容超过 16 MiB 上限，已拒绝发送")
            }
        }
    }

    fn drain_terminal_input_queue(&mut self) -> Result<()> {
        if !self.term.input_queue.has_pending() {
            return Ok(());
        }
        let active_id = self.term.manager.active_term_id;
        let connected = self.term.manager.is_active_connected();
        let allowed = self.terminal_allowed && !self.term.lock.is_blocking();
        let session = self.session.as_ref().filter(|s| s.handle.is_running());
        let outcome = self.term.input_queue.drain_tick(
            self.tick,
            |tid| session.is_some() && allowed && connected && active_id == Some(tid),
            |tid, chunk| {
                let Some(active) = session else {
                    return SendResult::Fatal("连接已断开".to_string());
                };
                match active.handle.tools().terminal_input_typed(tid, chunk) {
                    Ok(()) => SendResult::Ok,
                    Err(ToolClientError::QueueFull { .. }) => SendResult::QueueFull,
                    Err(err) => SendResult::Fatal(err.to_string()),
                }
            },
        );
        for (_, err) in outcome.errors {
            let _ = self.show_terminal_toast(&format!("发送失败：{err}"));
        }
        Ok(())
    }

    pub(crate) fn current_terminal_u16_dims(&self) -> (u16, u16) {
        let (cols, rows) = self.terminal.size();
        (
            u16::try_from(cols.max(1)).unwrap_or(u16::MAX),
            u16::try_from(rows.max(1)).unwrap_or(u16::MAX),
        )
    }

    pub(crate) fn is_terminal_session_ready(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.handle.is_running())
            && self.terminal_allowed
            && !self.term.lock.is_blocking()
    }
}
