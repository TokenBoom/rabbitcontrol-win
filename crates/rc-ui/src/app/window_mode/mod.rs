//! 控制端单应用无缝窗口模式协调器。

mod held_tracker;
mod picker;
mod pipeline;
mod remote_window;
pub(crate) mod state;

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::OnceLock;
use std::thread;

use rc_client_core::display_ctrl::{
    DisplayControlMsg, RemoteAppInfo, WindowAudioMode, WindowDisplaySchemeMode,
};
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
    /// 当前或正在自动重连中的目标设备 ID（用于区分同目标重连自动恢复 vs 切换目标彻底清空）。
    session_target_id: Option<String>,
}

impl WindowModeController {
    pub(crate) fn new() -> Self {
        Self {
            state: WindowModeState::default(),
            hub: WindowStreamHub::new(),
            windows: RemoteWindowManager::new(),
            held: WindowHeldTracker::default(),
            session_target_id: None,
        }
    }

    pub(crate) fn on_session_attached(
        &mut self,
        handle: &SessionHandle,
        watch_only: bool,
        target_id: &str,
    ) {
        let preserve_restore = self.session_target_id.as_deref() == Some(target_id)
            && self.state.pending_restore_apps
            && !self.state.desired_open_apps.is_empty();
        let saved_apps = if preserve_restore {
            std::mem::take(&mut self.state.desired_open_apps)
        } else {
            Vec::new()
        };
        self.reset();
        self.session_target_id = Some(target_id.to_string());
        if preserve_restore {
            self.state.desired_open_apps = saved_apps;
            self.state.pending_restore_apps = true;
        }
        self.state.watch_only = watch_only;
        handle.set_window_frame_sink(Some(self.hub.frame_sink()));
    }

    /// 发起新拨号前的窗口模式清理：若属于同目标自动重连则保留 `desired_open_apps`，否则彻底复位。
    pub(crate) fn on_begin_connect(&mut self, target_id: &str) {
        if self.session_target_id.as_deref() == Some(target_id)
            && self.state.pending_restore_apps
            && !self.state.desired_open_apps.is_empty()
        {
            self.on_reconnecting();
        } else {
            self.reset();
        }
    }

    /// 断线重连中：关闭旧镜像窗与解码管线、清空修订号，但保留 `desired_open_apps` 以便重连后自动恢复。
    pub(crate) fn on_reconnecting(&mut self) {
        self.held.clear();
        self.windows.close_all();
        let _ = self.windows.drain_actions();
        self.hub.clear();
        self.state.prepare_for_reconnect();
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
        self.session_target_id = None;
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

    /// 会话挂接 / 新会话准备：优先按设备偏好加载窗口采集显示方案，未单独设置时回退全局
    /// `AppPrefs.window_display_scheme`（core v0.2.66；device_key 用目标设备的 9 位码）。
    pub(crate) fn load_display_scheme_for_device(
        &mut self,
        prefs: &rc_client_core::app_prefs::AppPrefs,
        device_key: &str,
    ) {
        let per_device = prefs.window_display_scheme_for_device(device_key);
        self.state.has_explicit_device_scheme = per_device.is_some();
        let raw = per_device.unwrap_or(prefs.window_display_scheme.as_str());
        self.state.display_scheme = match raw {
            "virtual_display" => WindowDisplaySchemeMode::VirtualDisplay,
            _ => WindowDisplaySchemeMode::PhysicalScreen,
        };
        self.state.hidpi_auto_upgraded = false;
        // 新会话先按 HiDPI 处理，等 DisplayConfig 到达后校正（1× 时自动尝试升级或弹引导横幅）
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

    /// 标记本次会话已完成/放弃 1×→2× 自动虚拟屏升级，避免虚拟屏失败后重复触发。
    pub(crate) fn mark_hidpi_auto_upgrade_done(&mut self) {
        self.state.hidpi_auto_upgraded = true;
    }

    /// 读取当前会话单应用远程音频推送开关态。
    pub(crate) fn app_audio_enabled(&self) -> bool {
        self.state.app_audio_enabled
    }

    /// 向被控端实时下发窗口采集显示方案切换（可选 `rescue_to_main = true` 立即救回主屏）。
    pub(crate) fn send_display_scheme(
        &mut self,
        handle: &SessionHandle,
        scheme: WindowDisplaySchemeMode,
        rescue_to_main: bool,
    ) {
        self.state.display_scheme = scheme;
        if rescue_to_main {
            self.state.hidpi_auto_upgraded = true;
        }
        self.send_ctrl(
            handle,
            DisplayControlMsg::WindowDisplayScheme {
                scheme,
                rescue_to_main,
            },
        );
    }

    /// 动态开关单应用远程音频推送（`DisplayControlMsg::WindowAudioControl`）。
    pub(crate) fn set_app_audio_enabled(&mut self, handle: &SessionHandle, enabled: bool) {
        self.state.app_audio_enabled = enabled;
        self.send_ctrl(
            handle,
            DisplayControlMsg::WindowAudioControl {
                enabled,
                mute_host: false,
                mode: if enabled {
                    WindowAudioMode::SharedAppsOnly
                } else {
                    WindowAudioMode::Muted
                },
            },
        );
    }

    /// 记录被控端 DisplayConfig 的 HiDPI 标记，并在 1× 非 HiDPI 且未显式覆盖按设备偏好时
    /// 单次自动将本会话升级为 2× 虚拟屏（返回 `true` 表示触发了自动升级）。
    pub(crate) fn set_display_hidpi(
        &mut self,
        hidpi: bool,
        handle: Option<&SessionHandle>,
    ) -> bool {
        self.state.display_hidpi = hidpi;
        self.maybe_auto_upgrade_hidpi_scheme(handle)
    }

    fn maybe_auto_upgrade_hidpi_scheme(&mut self, handle: Option<&SessionHandle>) -> bool {
        if self.state.display_hidpi
            || self.state.hidpi_auto_upgraded
            || self.state.has_explicit_device_scheme
            || self.state.watch_only
            || !self.supports_window_mode()
            || self.state.capabilities.supports_window_virtual_display != Some(true)
            || self.state.display_scheme == WindowDisplaySchemeMode::VirtualDisplay
        {
            return false;
        }
        self.state.hidpi_auto_upgraded = true;
        // 仅当已有活跃共享窗口时才实时下发 `WindowDisplayScheme`；普通桌面会话或尚未打开应用时
        // 仅在本地内存预设为 `VirtualDisplay`，待用户实际打开应用时随 `WindowOpenAppReq` 按需建屏，
        // 绝不在普通全桌面远控时强行在被控端创建虚拟显示器。
        if self.has_active_windows() {
            if let Some(handle) = handle {
                self.send_display_scheme(handle, WindowDisplaySchemeMode::VirtualDisplay, false);
                return true;
            }
        }
        self.state.display_scheme = WindowDisplaySchemeMode::VirtualDisplay;
        false
    }

    pub(crate) fn open_app(&mut self, handle: &SessionHandle, app_id: String) {
        self.state.record_desired_open_app(&app_id);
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

    pub(crate) fn close_app(&mut self, handle: &SessionHandle, app_id: String, quit_app: bool) {
        self.state.remove_desired_open_app(&app_id);
        self.send_ctrl(
            handle,
            DisplayControlMsg::WindowCloseAppReq { app_id, quit_app },
        );
    }

    /// 显式关闭远端单扇窗口（发送 `DisplayControlMsg::WindowCloseReq`）。
    pub(crate) fn close_remote_window(&mut self, handle: &SessionHandle, window_id: u32) {
        self.release_window_held(handle, window_id);
        self.send_ctrl(handle, DisplayControlMsg::WindowCloseReq { window_id });
    }

    /// 取消全部在途窗口文件拖放传输（`SessionHandle::cancel_window_file_drop`）。
    pub(crate) fn cancel_active_drops(&mut self, handle: &SessionHandle) -> usize {
        let blobs: Vec<u64> = std::mem::take(&mut self.state.active_drop_blobs);
        let mut cancelled = 0usize;
        for blob_id in blobs {
            if handle.cancel_window_file_drop(blob_id) {
                cancelled += 1;
            }
        }
        cancelled
    }

    /// 当前是否有在途窗口文件拖放传输。
    pub(crate) fn has_active_drops(&self) -> bool {
        !self.state.active_drop_blobs.is_empty()
    }

    fn send_ctrl(&self, handle: &SessionHandle, msg: DisplayControlMsg) {
        if should_allow_window_ctrl(self.state.watch_only, &msg) {
            handle.send_window_ctrl(msg);
        }
    }

    /// 处理一条来自 `SessionHandle` 的 `SessionUpdate`，返回
    /// `(是否影响弹窗/能力 UI, 可选 Toast, 可选待后台落盘消费的拖出临时文件 (temp_path, filename))`。
    pub(crate) fn on_update(
        &mut self,
        update: &SessionUpdate,
        handle: &SessionHandle,
    ) -> (bool, Option<String>, Option<(String, String)>) {
        let Some(effect) = self.state.apply_update(update) else {
            return (false, None, None);
        };
        let mut toast = effect.toast;
        if let Some(app_ids) = effect.next_icon_batch {
            self.send_ctrl(handle, DisplayControlMsg::WindowGetAppIconsReq { app_ids });
        }
        if effect.capabilities_changed {
            // 1) 1× 非 HiDPI 自动升级虚拟屏（若 DisplayConfig 先于 Capabilities 到达）
            if self.maybe_auto_upgrade_hidpi_scheme(Some(handle)) && toast.is_none() {
                toast = Some(
                    "检测到远端为 1× 屏幕，窗口模式已自动切至 2× 虚拟屏以获得更清晰画面"
                        .to_string(),
                );
            }
            // 2) 断线重连后自动恢复上次已打开的共享应用（单次消费；watch_only 时亦清空防后续意外重开）
            if self.state.pending_restore_apps {
                self.state.pending_restore_apps = false;
                if self.supports_window_mode() && !self.state.watch_only {
                    let effective_scheme = if self.supports_virtual_display() {
                        self.state.display_scheme
                    } else {
                        WindowDisplaySchemeMode::PhysicalScreen
                    };
                    let apps_to_restore = self.state.desired_open_apps.clone();
                    for app_id in apps_to_restore {
                        self.send_ctrl(
                            handle,
                            DisplayControlMsg::WindowOpenAppReq {
                                app_id,
                                display_scheme: effective_scheme,
                            },
                        );
                    }
                }
            }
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
        let ui_dirty =
            effect.capabilities_changed || effect.apps_changed || effect.drop_state_changed;
        (ui_dirty, toast, effect.inbound_drop_completed)
    }

    /// 排空后台解码反馈与原生窗口输入/拖放事件，按 `watch_only` 与 `os_screen_locked` 门控转发至会话句柄；
    /// 收到托管窗口 `Focus` 时立即就地自愈滞留锁屏门控，避免吞掉首次 `WindowFocusReq` 与同批首击；
    /// 返回 `(focus_gained, lock_healed)` 供 `App` 同步指针上下文与锁定键态。
    pub(crate) fn poll_actions(
        &mut self,
        handle: &SessionHandle,
        os_screen_locked: &mut bool,
        allow_lock_heal: bool,
        clipboard_wake_allowed: bool,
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
                        let already_held = self.held.contains_key(window_id, scancode);
                        if let Some(ev) = self.held.record_key_down(window_id, scancode) {
                            if clipboard_wake_allowed && !already_held {
                                if let InputEvent::Key {
                                    scancode: sc,
                                    pressed: true,
                                    modifiers,
                                } = ev
                                {
                                    if crate::app::held_input::is_paste_key_chord(sc, modifiers) {
                                        handle.sync_clipboard_now();
                                    }
                                }
                            }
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
                        if controlling && clipboard_wake_allowed {
                            handle.sync_clipboard_now();
                        }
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
                RemoteWindowAction::CloseRemote(window_id) => {
                    if controlling && self.windows.contains_window(window_id) {
                        self.close_remote_window(handle, window_id);
                    } else {
                        self.release_window_held(handle, window_id);
                    }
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
                        if let Ok(blob_id) =
                            handle.start_window_file_drop(window_id, x, y, path, None)
                        {
                            if !self.state.active_drop_blobs.contains(&blob_id) {
                                self.state.active_drop_blobs.push(blob_id);
                            }
                        }
                    }
                }
            }
        }

        (focus_gained, lock_healed)
    }
}

/// 将 core `InboundCompleted` 移交的临时文件安全移入目标接收目录并清理原临时文件（防临时文件泄漏）。
///
struct DropSaveJob {
    temp_path: PathBuf,
    filename: String,
    dest_dir: PathBuf,
    on_done: Box<dyn FnOnce(String, std::result::Result<PathBuf, String>) + Send>,
}

/// 全局单线程有界窗口拖出文件落盘队列（消除每文件 spawn 线程风暴与并发同名竞争）。
fn drop_save_sender() -> Option<&'static mpsc::SyncSender<DropSaveJob>> {
    static WORKER: OnceLock<Option<mpsc::SyncSender<DropSaveJob>>> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<DropSaveJob>(64);
            match thread::Builder::new()
                .name("rc-ui-drop-save".to_string())
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        let res =
                            consume_inbound_drop_file(&job.temp_path, &job.filename, &job.dest_dir);
                        (job.on_done)(job.filename, res);
                    }
                }) {
                Ok(_) => Some(tx),
                Err(_) => None,
            }
        })
        .as_ref()
}

/// 将 `InboundCompleted` 任务投递到单线程有界后台落盘工作器；入队/启动失败时安全清理临时文件并回报错误。
pub(crate) fn enqueue_inbound_drop_save(
    temp_path: PathBuf,
    filename: String,
    dest_dir: PathBuf,
    on_done: impl FnOnce(String, std::result::Result<PathBuf, String>) + Send + 'static,
) {
    let Some(tx) = drop_save_sender() else {
        cleanup_verified_temp_file(&temp_path);
        on_done(filename, Err("无法启动拖出文件保存后台线程".to_string()));
        return;
    };
    let job = DropSaveJob {
        temp_path,
        filename,
        dest_dir,
        on_done: Box::new(on_done),
    };
    if let Err(err) = tx.try_send(job) {
        let returned = match err {
            mpsc::TrySendError::Full(j) | mpsc::TrySendError::Disconnected(j) => j,
        };
        cleanup_verified_temp_file(&returned.temp_path);
        (returned.on_done)(
            returned.filename,
            Err("拖出文件保存队列已满，已清理临时文件".to_string()),
        );
    }
}

fn is_path_under_system_temp_dir(path: &Path) -> bool {
    let temp_root = std::env::temp_dir();
    let Ok(canon_root) = fs::canonicalize(&temp_root) else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    let Ok(canon_parent) = fs::canonicalize(parent) else {
        return false;
    };
    canon_parent.starts_with(&canon_root)
}

fn cleanup_verified_temp_file(temp_path: &Path) {
    if is_path_under_system_temp_dir(temp_path)
        && rc_win32core::session_probe::verify_no_reparse_points(temp_path).is_ok()
        && fs::symlink_metadata(temp_path)
            .map(|m| m.file_type().is_file())
            .unwrap_or(false)
    {
        let _ = fs::remove_file(temp_path);
    }
}

/// 将 core `InboundCompleted` 移交的临时文件安全移入目标接收目录并清理原临时文件（防临时文件泄漏）。
///
/// 安全不变量：
/// 1. 先校验 `temp_path` 位于系统临时目录、无重解析点且为普通文件，通过后才武装 RAII 删除守卫；
/// 2. 先校验 `dest_dir` 无重解析点再 `create_dir_all`，建后再复核；
/// 3. 目标文件使用 `OpenOptions::create_new(true)` 原子占位并拷贝，绝不发生 TOCTOU 静默覆盖已有文件，
///    拷贝失败时清理半截目标文件。
pub(crate) fn consume_inbound_drop_file(
    temp_path: &Path,
    filename: &str,
    dest_dir: &Path,
) -> std::result::Result<PathBuf, String> {
    if !is_path_under_system_temp_dir(temp_path) {
        return Err("拖出临时文件不在系统临时目录内，已拒绝处理".to_string());
    }
    rc_win32core::session_probe::verify_no_reparse_points(temp_path)?;
    let meta = fs::symlink_metadata(temp_path).map_err(|e| format!("读取拖出临时文件失败：{e}"))?;
    if !meta.file_type().is_file() {
        return Err("拖出临时路径非普通文件，已拒绝处理".to_string());
    }

    struct TempCleanup<'a>(&'a Path);
    impl Drop for TempCleanup<'_> {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.0);
        }
    }
    let _cleanup = TempCleanup(temp_path);

    rc_win32core::session_probe::verify_no_reparse_points(dest_dir)?;
    fs::create_dir_all(dest_dir).map_err(|e| format!("创建接收目录失败：{e}"))?;
    rc_win32core::session_probe::verify_no_reparse_points(dest_dir)?;

    let safe_name = sanitize_drop_basename(filename);
    let mut src_file = File::open(temp_path).map_err(|e| format!("打开拖出临时文件失败：{e}"))?;
    let (target, mut dst_file) = create_unique_dest_file(dest_dir, &safe_name)?;
    if let Err(err) = io::copy(&mut src_file, &mut dst_file) {
        drop(dst_file);
        let _ = fs::remove_file(&target);
        return Err(format!("保存拖出文件失败：{err}"));
    }
    Ok(target)
}

fn is_windows_reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn sanitize_drop_basename(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("dropped-file");
    let cleaned: String = base
        .chars()
        .filter(|&c| {
            !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "dropped-file".to_string()
    } else if is_windows_reserved_device_name(trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    }
}

/// 原子占位不冲突的目标文件（`create_new(true)` 彻底消除 TOCTOU 覆盖已有文件风险）。
fn create_unique_dest_file(
    dir: &Path,
    filename: &str,
) -> std::result::Result<(PathBuf, File), String> {
    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("dropped-file");
    let ext = path.extension().and_then(|e| e.to_str());

    for idx in 1..=9999u32 {
        let candidate = if idx == 1 {
            dir.join(filename)
        } else {
            match ext {
                Some(ext) if !ext.is_empty() => dir.join(format!("{stem}-{idx}.{ext}")),
                _ => dir.join(format!("{stem}-{idx}")),
            }
        };
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("创建目标文件失败：{err}")),
        }
    }
    Err("接收目录同名文件数量过多，无法生成唯一文件名".to_string())
}
