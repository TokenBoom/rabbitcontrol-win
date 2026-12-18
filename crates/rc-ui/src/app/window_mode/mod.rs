//! 控制端单应用无缝窗口模式协调器。

mod held_tracker;
mod picker;
mod pipeline;
mod remote_window;
pub(crate) mod state;

use rc_client_core::display_ctrl::{DisplayControlMsg, RemoteAppInfo, WindowDisplaySchemeMode};
use rc_client_core::session_bridge::{SessionHandle, SessionUpdate};
use rc_input::InputEvent;

use held_tracker::WindowHeldTracker;
use pipeline::{PipelineFeedback, WindowStreamHub};
use remote_window::{RemoteWindowAction, RemoteWindowManager};
use state::{should_allow_window_ctrl, WindowModeState};

pub(crate) use remote_window::set_main_hwnd_for_remote_windows;

/// 控制端单应用无缝窗口模式运行时控制器（挂载于 `App`）。
pub(crate) struct WindowModeController {
    state: WindowModeState,
    hub: WindowStreamHub,
    windows: RemoteWindowManager,
    held: WindowHeldTracker,
}

impl WindowModeController {
    pub(crate) fn new() -> Self {
        Self {
            state: WindowModeState::default(),
            hub: WindowStreamHub::new(),
            windows: RemoteWindowManager::new(),
            held: WindowHeldTracker::default(),
        }
    }

    pub(crate) fn on_session_attached(&mut self, handle: &SessionHandle, watch_only: bool) {
        self.reset();
        self.state.watch_only = watch_only;
        handle.set_window_frame_sink(Some(self.hub.frame_sink()));
    }

    /// 切换只读观看状态：进入 `watch_only = true` 前先清空镜像窗捕获并向远端释放所有单应用窗口的在按键鼠。
    pub(crate) fn set_watch_only(&mut self, watch_only: bool, handle: Option<&SessionHandle>) {
        if !self.state.watch_only && watch_only {
            self.windows.reset_all_captures();
            if let Some(h) = handle {
                self.release_all_held(h);
            } else {
                self.held.clear();
            }
        }
        self.state.watch_only = watch_only;
    }

    /// 立即清空镜像窗捕获并向远端释放全部单应用窗口当前在按的鼠标键与键盘键（先鼠标 LIFO，再普通键/修饰键 LIFO）。
    pub(crate) fn release_all_held(&mut self, handle: &SessionHandle) {
        self.windows.reset_all_captures();
        for (window_id, events) in self.held.drain_all() {
            for ev in events {
                handle.send_window_input_fast(window_id, ev);
            }
        }
    }

    /// 立即向远端释放单扇远端镜像窗口的在按键鼠。
    pub(crate) fn release_window_held(&mut self, handle: &SessionHandle, window_id: u32) {
        for ev in self.held.drain_window_all(window_id) {
            handle.send_window_input_fast(window_id, ev);
        }
    }

    /// 无会话时直接清空本地单应用按压账本。
    pub(crate) fn clear_held(&mut self) {
        self.held.clear();
    }

    /// 本机锁屏（`WM_WTSSESSION_CHANGE(WTS_SESSION_LOCK)`）：清空所有镜像窗捕获并向远端释放按压态。
    pub(crate) fn on_os_screen_lock(&mut self, handle: Option<&SessionHandle>) {
        self.windows.reset_all_captures();
        if let Some(h) = handle {
            self.release_all_held(h);
        } else {
            self.held.clear();
        }
    }

    /// 当前前台窗口是否为任意一扇托管中的单应用镜像窗（供 `on_tick` 锁屏自愈使用）。
    pub(crate) fn is_any_window_foreground(&self) -> bool {
        self.windows.is_any_window_foreground()
    }

    /// 是否存在至少一扇活跃的单应用镜像窗口（不含仅打开的应用选择器弹窗）。
    pub(crate) fn has_active_windows(&self) -> bool {
        self.windows.has_active_windows()
    }

    pub(crate) fn reset(&mut self) {
        self.held.clear();
        self.windows.close_all();
        // 排空旧会话窗口在销毁期间可能投递的残留动作，避免泄漏到下一次会话。
        let _ = self.windows.drain_actions();
        self.hub.clear();
        self.state.reset();
    }

    pub(crate) fn supports_window_mode(&self) -> bool {
        self.state.capabilities_received && self.state.capabilities.supports_window_mode
    }

    /// 远端是否支持窗口模式 2× 隔离虚拟显示器（三态兼容：`Some(false)` 明确不支持；`Some(true)` 或旧端 `None` 视为支持）。
    pub(crate) fn supports_virtual_display(&self) -> bool {
        self.state.capabilities.supports_window_virtual_display != Some(false)
    }

    pub(crate) fn is_picker_open(&self) -> bool {
        self.state.picker_open
    }

    pub(crate) fn set_picker_open(&mut self, open: bool) {
        self.state.picker_open = open;
    }

    pub(crate) fn set_search_query(&mut self, query: String) {
        self.state.search_query = query.trim().to_lowercase();
    }

    pub(crate) fn filtered_apps(&self) -> Vec<RemoteAppInfo> {
        if self.state.search_query.is_empty() {
            return self.state.apps.clone();
        }
        self.state
            .apps
            .iter()
            .filter(|app| {
                app.name.to_lowercase().contains(&self.state.search_query)
                    || app.app_id.to_lowercase().contains(&self.state.search_query)
            })
            .cloned()
            .collect()
    }

    pub(crate) fn capabilities_summary(&self) -> String {
        if !self.state.capabilities_received {
            return "正在协商对端单应用窗口能力…".to_string();
        }
        let c = &self.state.capabilities;
        if !c.supports_window_mode {
            return "当前被控端不支持单应用无缝窗口模式".to_string();
        }
        let vd_label = match c.supports_window_virtual_display {
            Some(true) => "2× 虚拟屏就绪",
            Some(false) => "仅物理屏（未装虚拟屏驱动）",
            None => "支持",
        };
        format!(
            "最多 {} 路窗口流 · 输入法透传：{} · 单应用音频：{} · 窗口拖放：{} · 虚拟屏隔离：{}",
            c.max_window_streams,
            if c.supports_unicode_text_input {
                "支持"
            } else {
                "否"
            },
            if c.supports_app_audio {
                "支持"
            } else {
                "否"
            },
            if c.supports_window_file_drop {
                "支持"
            } else {
                "否"
            },
            vd_label,
        )
    }

    pub(crate) fn request_apps(&self, handle: &SessionHandle) {
        self.send_ctrl(handle, DisplayControlMsg::WindowListAppsReq);
    }

    /// 会话挂接 / 新会话准备：按设备偏好加载本次会话的窗口采集显示方案
    /// （core v0.2.66 `AppPrefs` 按设备隔离；device_key 用目标设备的 9 位码）。
    pub(crate) fn load_display_scheme_for_device(
        &mut self,
        prefs: &rc_client_core::app_prefs::AppPrefs,
        device_key: &str,
    ) {
        self.state.display_scheme = prefs
            .window_display_scheme_for_device(device_key)
            .map(|scheme| match scheme {
                "virtual_display" => WindowDisplaySchemeMode::VirtualDisplay,
                _ => WindowDisplaySchemeMode::PhysicalScreen,
            })
            .unwrap_or(WindowDisplaySchemeMode::PhysicalScreen);
        // 新会话先按 HiDPI 处理，等 DisplayConfig 到达后校正（1× 时选择器会弹引导横幅）
        self.state.display_hidpi = true;
    }

    /// 读取当前会话生效的窗口模式显示方案。
    pub(crate) fn display_scheme(&self) -> WindowDisplaySchemeMode {
        self.state.display_scheme
    }

    /// 更新本次会话的显示方案（选择器下拉变更时持久化，虚拟屏失败时当次回退）。
    pub(crate) fn set_display_scheme(&mut self, scheme: WindowDisplaySchemeMode) {
        self.state.display_scheme = scheme;
    }

    /// 记录被控端 DisplayConfig 的 HiDPI 标记（1× 时选择器前置清晰度引导横幅）。
    pub(crate) fn set_display_hidpi(&mut self, hidpi: bool) {
        self.state.display_hidpi = hidpi;
    }

    pub(crate) fn open_app(&self, handle: &SessionHandle, app_id: String) {
        let effective_scheme = if self.supports_virtual_display() {
            self.state.display_scheme
        } else {
            WindowDisplaySchemeMode::PhysicalScreen
        };
        self.send_ctrl(
            handle,
            DisplayControlMsg::WindowOpenAppReq {
                app_id,
                display_scheme: effective_scheme,
            },
        );
    }

    pub(crate) fn close_app(&self, handle: &SessionHandle, app_id: String) {
        self.send_ctrl(
            handle,
            DisplayControlMsg::WindowCloseAppReq {
                app_id,
                quit_app: false,
            },
        );
    }

    fn send_ctrl(&self, handle: &SessionHandle, msg: DisplayControlMsg) {
        if should_allow_window_ctrl(self.state.watch_only, &msg) {
            handle.send_window_ctrl(msg);
        }
    }

    /// 处理一条来自 `SessionHandle` 的 `SessionUpdate`，返回 `(是否影响弹窗/能力 UI, 可选 Toast)`。
    pub(crate) fn on_update(
        &mut self,
        update: &SessionUpdate,
        handle: &SessionHandle,
    ) -> (bool, Option<String>) {
        let Some(effect) = self.state.apply_update(update) else {
            return (false, None);
        };
        if let Some(app_ids) = effect.next_icon_batch {
            self.send_ctrl(handle, DisplayControlMsg::WindowGetAppIconsReq { app_ids });
        }
        if effect.topology_changed {
            // 拓扑移除窗口前先按窗口粒度 LIFO 释放其在按输入，杜绝远端残留卡键。
            for removed_wid in self.windows.removed_window_ids(&self.state.topology) {
                self.release_window_held(handle, removed_wid);
            }
            let (bound, unbound) = self.windows.sync_topology(&self.state.topology);
            for stream_id in unbound {
                self.hub.unbind_stream(stream_id);
            }
            for b in bound {
                self.hub.bind_window(b.stream_id, b.hwnd, b.width, b.height);
            }
        }
        let ui_dirty = effect.capabilities_changed || effect.apps_changed;
        (ui_dirty, effect.toast)
    }

    /// 排空后台解码反馈与原生窗口输入/拖放事件，按 `watch_only` 与 `os_screen_locked` 门控转发至会话句柄；
    /// 收到托管窗口 `Focus` 时立即就地自愈滞留锁屏门控，避免吞掉首次 `WindowFocusReq` 与同批首击；
    /// 返回 `(focus_gained, lock_healed)` 供 `App` 同步指针上下文与锁定键态。
    pub(crate) fn poll_actions(
        &mut self,
        handle: &SessionHandle,
        os_screen_locked: &mut bool,
        allow_lock_heal: bool,
    ) -> (bool, bool) {
        for fb in self.hub.drain_feedback() {
            match fb {
                PipelineFeedback::RequestIdr { stream_id, reason } => {
                    self.send_ctrl(
                        handle,
                        DisplayControlMsg::WindowRequestIdr { stream_id, reason },
                    );
                }
                PipelineFeedback::IdrDecoded {
                    stream_id,
                    frame_seq,
                } => {
                    handle.notify_window_idr_decoded(stream_id, frame_seq);
                }
            }
        }

        let mut controlling = !self.state.watch_only && !*os_screen_locked;
        let (send_sys, exc_mask) = crate::app::held_input::shortcut_policy_snapshot();
        let mut focus_gained = false;
        let mut lock_healed = false;

        for action in self.windows.drain_actions() {
            match action {
                RemoteWindowAction::Input { window_id, event } => {
                    if controlling && self.windows.contains_window(window_id) {
                        handle.send_window_input_fast(window_id, event);
                    }
                }
                RemoteWindowAction::MouseButton {
                    window_id,
                    x,
                    y,
                    button,
                    pressed,
                } => {
                    if pressed {
                        if !controlling || !self.windows.contains_window(window_id) {
                            continue;
                        }
                        handle.send_window_input_fast(window_id, InputEvent::MouseMove { x, y });
                        let ev = self.held.record_button_down(window_id, button);
                        handle.send_window_input_fast(window_id, ev);
                    } else if let Some(ev) = self.held.record_button_up(window_id, button) {
                        if controlling && self.windows.contains_window(window_id) {
                            handle
                                .send_window_input_fast(window_id, InputEvent::MouseMove { x, y });
                        }
                        handle.send_window_input_fast(window_id, ev);
                    }
                }
                RemoteWindowAction::Key {
                    window_id,
                    scancode,
                    pressed,
                } => {
                    if pressed {
                        if !controlling || !self.windows.contains_window(window_id) {
                            continue;
                        }
                        let is_win = matches!(scancode, 0xE05B | 0xE05C);
                        if is_win
                            && (!send_sys
                                || (exc_mask & crate::app::held_input::EXC_WIN_ANY_MASK) != 0)
                        {
                            continue;
                        }
                        if let Some(ev) = self.held.record_key_down(window_id, scancode) {
                            handle.send_window_input_fast(window_id, ev);
                        }
                    } else if let Some(ev) = self.held.record_key_up(
                        window_id,
                        scancode,
                        controlling && self.windows.contains_window(window_id),
                    ) {
                        handle.send_window_input_fast(window_id, ev);
                    }
                }
                RemoteWindowAction::UnicodeText { window_id, text } => {
                    if controlling
                        && self.state.capabilities.supports_unicode_text_input
                        && self.windows.contains_window(window_id)
                    {
                        handle.send_window_unicode_text(window_id, text);
                    }
                }
                RemoteWindowAction::Focus(window_id) => {
                    if !self.windows.contains_window(window_id) {
                        continue;
                    }
                    if allow_lock_heal
                        && *os_screen_locked
                        && !rc_win32core::is_secure_desktop_or_locked()
                    {
                        tracing::info!(
                            "[window_mode] 单应用镜像窗重新获焦且本机已解锁，就地自愈清除 os_screen_locked"
                        );
                        *os_screen_locked = false;
                        lock_healed = true;
                        controlling = !self.state.watch_only;
                    }
                    if !*os_screen_locked {
                        focus_gained = true;
                        self.send_ctrl(handle, DisplayControlMsg::WindowFocusReq { window_id });
                    }
                }
                RemoteWindowAction::ReleaseHeld(window_id) => {
                    self.release_window_held(handle, window_id);
                }
                RemoteWindowAction::ReleaseButtons(window_id) => {
                    for ev in self.held.drain_window_buttons(window_id) {
                        handle.send_window_input_fast(window_id, ev);
                    }
                }
                RemoteWindowAction::Resize {
                    window_id,
                    width,
                    height,
                } => {
                    if !*os_screen_locked && self.windows.contains_window(window_id) {
                        // P0-1：仅同步逻辑宽高，绝不透传控制端本地屏幕坐标，避免将虚拟屏窗口拖回物理屏
                        self.send_ctrl(
                            handle,
                            DisplayControlMsg::WindowResizeReq {
                                window_id,
                                width,
                                height,
                                x: None,
                                y: None,
                            },
                        );
                    }
                }
                RemoteWindowAction::ClientResize {
                    stream_id,
                    width,
                    height,
                } => {
                    self.hub.resize_window(stream_id, width, height);
                }
                // 本地关闭 = 仅脱离镜像（先释放该窗在按输入再本地解绑渲染流），远端窗口保持运行；
                // 显式关闭远端窗口走选择器的「关闭应用」（AppPickerCloseApp）
                RemoteWindowAction::Detach(window_id) => {
                    self.release_window_held(handle, window_id);
                    if let Some(stream_id) = self.windows.remove_window(window_id) {
                        self.hub.unbind_stream(stream_id);
                    }
                }
                RemoteWindowAction::FileDrop {
                    window_id,
                    x,
                    y,
                    path,
                } => {
                    if controlling
                        && self.state.capabilities.supports_window_file_drop
                        && self.windows.contains_window(window_id)
                    {
                        let _ = handle.start_window_file_drop(window_id, x, y, path, None);
                    }
                }
            }
        }

        (focus_gained, lock_healed)
    }
}
