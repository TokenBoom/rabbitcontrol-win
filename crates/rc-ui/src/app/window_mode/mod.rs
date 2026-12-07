//! 控制端单应用无缝窗口模式协调器。

mod picker;
mod pipeline;
mod remote_window;
pub(crate) mod state;

use rc_client_core::display_ctrl::{DisplayControlMsg, RemoteAppInfo, WindowDisplaySchemeMode};
use rc_client_core::session_bridge::{SessionHandle, SessionUpdate};

use pipeline::{PipelineFeedback, WindowStreamHub};
use remote_window::{RemoteWindowAction, RemoteWindowManager};
use state::{should_allow_window_ctrl, WindowModeState};

pub(crate) use remote_window::set_main_hwnd_for_remote_windows;

/// 控制端单应用无缝窗口模式运行时控制器（挂载于 `App`）。
pub(crate) struct WindowModeController {
    state: WindowModeState,
    hub: WindowStreamHub,
    windows: RemoteWindowManager,
}

impl WindowModeController {
    pub(crate) fn new() -> Self {
        Self {
            state: WindowModeState::default(),
            hub: WindowStreamHub::new(),
            windows: RemoteWindowManager::new(),
        }
    }

    pub(crate) fn on_session_attached(&mut self, handle: &SessionHandle, watch_only: bool) {
        self.reset();
        self.state.watch_only = watch_only;
        handle.set_window_frame_sink(Some(self.hub.frame_sink()));
    }

    pub(crate) fn set_watch_only(&mut self, watch_only: bool) {
        self.state.watch_only = watch_only;
    }

    pub(crate) fn reset(&mut self) {
        self.windows.close_all();
        self.hub.clear();
        self.state.reset();
    }

    pub(crate) fn supports_window_mode(&self) -> bool {
        self.state.capabilities_received && self.state.capabilities.supports_window_mode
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
        format!(
            "最多 {} 路窗口流 · 输入法透传：{} · 单应用音频：{} · 窗口拖放：{}",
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

    /// 更新本次会话的显示方案（选择器下拉变更时持久化，虚拟屏失败时当次回退）。
    pub(crate) fn set_display_scheme(&mut self, scheme: WindowDisplaySchemeMode) {
        self.state.display_scheme = scheme;
    }

    /// 记录被控端 DisplayConfig 的 HiDPI 标记（1× 时选择器前置清晰度引导横幅）。
    pub(crate) fn set_display_hidpi(&mut self, hidpi: bool) {
        self.state.display_hidpi = hidpi;
    }

    pub(crate) fn open_app(&self, handle: &SessionHandle, app_id: String) {
        self.send_ctrl(
            handle,
            DisplayControlMsg::WindowOpenAppReq {
                app_id,
                display_scheme: self.state.display_scheme,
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

    /// 排空后台解码反馈与原生窗口输入/拖放事件，按 `watch_only` 规则转发至会话句柄。
    pub(crate) fn poll_actions(&mut self, handle: &SessionHandle) {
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

        for action in self.windows.drain_actions() {
            match action {
                RemoteWindowAction::Input { window_id, event } => {
                    if !self.state.watch_only {
                        handle.send_window_input_fast(window_id, event);
                    }
                }
                RemoteWindowAction::UnicodeText { window_id, text } => {
                    if !self.state.watch_only && self.state.capabilities.supports_unicode_text_input
                    {
                        handle.send_window_unicode_text(window_id, text);
                    }
                }
                RemoteWindowAction::Focus(window_id) => {
                    self.send_ctrl(handle, DisplayControlMsg::WindowFocusReq { window_id });
                }
                RemoteWindowAction::Resize {
                    window_id,
                    width,
                    height,
                    x,
                    y,
                } => {
                    self.send_ctrl(
                        handle,
                        DisplayControlMsg::WindowResizeReq {
                            window_id,
                            width,
                            height,
                            x: Some(x),
                            y: Some(y),
                        },
                    );
                }
                RemoteWindowAction::ClientResize {
                    stream_id,
                    width,
                    height,
                } => {
                    self.hub.resize_window(stream_id, width, height);
                }
                // 本地关闭 = 仅脱离镜像（本地解绑渲染流），远端窗口保持运行；
                // 显式关闭远端窗口走选择器的「关闭应用」（AppPickerCloseApp）
                RemoteWindowAction::Detach(window_id) => {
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
                    if !self.state.watch_only && self.state.capabilities.supports_window_file_drop {
                        let _ = handle.start_window_file_drop(window_id, x, y, path, None);
                    }
                }
            }
        }
    }
}
