//! 控制端单应用无缝窗口模式状态机、图标分批拉取与只读写操作守卫。

use std::collections::{HashMap, VecDeque};

use rc_client_core::display_ctrl::{
    DisplayControlMsg, RemoteAppInfo, WindowDisplaySchemeMode, WindowModeCapabilities,
    WindowTopologyItem, MAX_APP_ICONS_PER_REQUEST,
};
use rc_client_core::session_bridge::{SessionUpdate, WindowDropUpdateEvent};

/// 最大允许断线重连自动恢复的共享应用数（防异常膨胀风暴）。
const MAX_DESIRED_OPEN_APPS: usize = 8;

/// 判定窗口控制消息是否属于写/状态变更操作（`watch_only` 观看模式下禁止下发）。
pub fn is_window_ctrl_write_op(msg: &DisplayControlMsg) -> bool {
    !matches!(
        msg,
        DisplayControlMsg::WindowRequestIdr { .. }
            | DisplayControlMsg::WindowListAppsReq
            | DisplayControlMsg::WindowGetAppIconsReq { .. }
    )
}

/// 在给定 `watch_only` 状态下是否允许发送该窗口控制消息。
pub fn should_allow_window_ctrl(watch_only: bool, msg: &DisplayControlMsg) -> bool {
    !watch_only || !is_window_ctrl_write_op(msg)
}

/// 单应用无缝窗口模式控制端状态缓存。
#[derive(Debug, Default)]
pub(crate) struct WindowModeState {
    pub(crate) capabilities_received: bool,
    pub(crate) capabilities: WindowModeCapabilities,
    pub(crate) apps: Vec<RemoteAppInfo>,
    pub(crate) icons: HashMap<String, String>,
    pub(crate) icon_queue: VecDeque<String>,
    pub(crate) icon_inflight: bool,
    pub(crate) topology: Vec<WindowTopologyItem>,
    /// 已应用的最大窗口拓扑修订号（严格单调防重复与乱序倒退，`None` 表示尚未收到首帧）。
    pub(crate) last_topology_revision: Option<u64>,
    /// 用户当前期望保持共享的应用列表（断线重连后单次自动恢复）。
    pub(crate) desired_open_apps: Vec<String>,
    /// 断线重连后是否待自动恢复 `desired_open_apps`（仅触发一次，防风暴）。
    pub(crate) pending_restore_apps: bool,
    /// 单应用远程音频推送开关态。
    pub(crate) app_audio_enabled: bool,
    /// 当前在途的窗口文件拖放传输 `blob_id` 列表（支持一键取消）。
    pub(crate) active_drop_blobs: Vec<u64>,
    pub(crate) picker_open: bool,
    pub(crate) search_query: String,
    pub(crate) watch_only: bool,
    /// 本次会话的窗口采集显示方案（会话挂接时从按设备偏好或全局偏好加载；虚拟屏失败时当次回退物理屏）。
    pub(crate) display_scheme: WindowDisplaySchemeMode,
    /// 当前目标设备是否存在显式持久化的按设备显示方案（存在时尊重用户选择，不做 1×→2× 自动覆写）。
    pub(crate) has_explicit_device_scheme: bool,
    /// 本次会话是否已尝试过 1×→2× 自动升级（单次门控，虚拟屏报错回退后绝不循环）。
    pub(crate) hidpi_auto_upgraded: bool,
    /// 被控端 `DisplayConfig.display_hidpi`（未收到前按 true 处理，不弹 1× 引导横幅）。
    pub(crate) display_hidpi: bool,
}

pub(crate) struct UpdateEffect {
    pub(crate) capabilities_changed: bool,
    pub(crate) apps_changed: bool,
    pub(crate) topology_changed: bool,
    pub(crate) next_icon_batch: Option<Vec<String>>,
    pub(crate) inbound_drop_completed: Option<(String, String)>,
    pub(crate) drop_state_changed: bool,
    pub(crate) toast: Option<String>,
}

impl WindowModeState {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
        // 显示方案回到默认物理屏；HiDPI 先按 true 处理，等 DisplayConfig 到达再校正
        //（避免会话刚挂接、DisplayConfig 未到时就误弹 1× 清晰度引导横幅）
        self.display_hidpi = true;
    }

    /// 断线重连准备：保留 `desired_open_apps` 与当前 `display_scheme` 偏好，清空旧连接拓扑/修订号/音频态/在途拖放。
    pub(crate) fn prepare_for_reconnect(&mut self) {
        self.capabilities_received = false;
        self.capabilities = WindowModeCapabilities::default();
        self.topology.clear();
        self.last_topology_revision = None;
        self.app_audio_enabled = false;
        self.icon_inflight = false;
        self.icon_queue.clear();
        self.active_drop_blobs.clear();
        self.pending_restore_apps = !self.desired_open_apps.is_empty();
    }

    /// 记录用户主动打开的共享应用（去重且受上限保护）。
    pub(crate) fn record_desired_open_app(&mut self, app_id: &str) {
        let trimmed = app_id.trim();
        if trimmed.is_empty() {
            return;
        }
        if !self
            .desired_open_apps
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(trimmed))
            && self.desired_open_apps.len() < MAX_DESIRED_OPEN_APPS
        {
            self.desired_open_apps.push(trimmed.to_string());
        }
    }

    /// 移除用户主动停止共享或退出的应用。
    pub(crate) fn remove_desired_open_app(&mut self, app_id: &str) {
        let trimmed = app_id.trim();
        self.desired_open_apps
            .retain(|existing| !existing.eq_ignore_ascii_case(trimmed));
    }

    pub(crate) fn enqueue_missing_icons(&mut self) -> Option<Vec<String>> {
        for app in &self.apps {
            if !self.icons.contains_key(&app.app_id)
                && !self.icon_queue.iter().any(|id| id == &app.app_id)
            {
                self.icon_queue.push_back(app.app_id.clone());
            }
        }
        self.take_next_icon_batch()
    }

    pub(crate) fn take_next_icon_batch(&mut self) -> Option<Vec<String>> {
        if self.icon_inflight || self.icon_queue.is_empty() {
            return None;
        }
        let mut batch = Vec::with_capacity(MAX_APP_ICONS_PER_REQUEST);
        while batch.len() < MAX_APP_ICONS_PER_REQUEST {
            let Some(id) = self.icon_queue.pop_front() else {
                break;
            };
            if !self.icons.contains_key(&id) {
                batch.push(id);
            }
        }
        if batch.is_empty() {
            None
        } else {
            self.icon_inflight = true;
            Some(batch)
        }
    }

    pub(crate) fn apply_update(&mut self, update: &SessionUpdate) -> Option<UpdateEffect> {
        match update {
            SessionUpdate::WindowModeCapabilities(caps) => {
                self.capabilities_received = true;
                self.capabilities = *caps;
                Some(UpdateEffect {
                    capabilities_changed: true,
                    apps_changed: false,
                    topology_changed: false,
                    next_icon_batch: None,
                    inbound_drop_completed: None,
                    drop_state_changed: false,
                    toast: None,
                })
            }
            SessionUpdate::WindowAppsList { apps } => {
                self.apps = apps.clone();
                let next_icon_batch = self.enqueue_missing_icons();
                Some(UpdateEffect {
                    capabilities_changed: false,
                    apps_changed: true,
                    topology_changed: false,
                    next_icon_batch,
                    inbound_drop_completed: None,
                    drop_state_changed: false,
                    toast: None,
                })
            }
            SessionUpdate::WindowAppIcons { icons } => {
                self.icon_inflight = false;
                for icon in icons {
                    self.icons
                        .insert(icon.app_id.clone(), icon.png_base64.clone());
                }
                let next_icon_batch = self.take_next_icon_batch();
                Some(UpdateEffect {
                    capabilities_changed: false,
                    apps_changed: true,
                    topology_changed: false,
                    next_icon_batch,
                    inbound_drop_completed: None,
                    drop_state_changed: false,
                    toast: None,
                })
            }
            SessionUpdate::WindowLiveIcon {
                app_id, png_base64, ..
            } => {
                if !png_base64.is_empty() {
                    self.icons.insert(app_id.clone(), png_base64.clone());
                }
                Some(UpdateEffect {
                    capabilities_changed: false,
                    apps_changed: true,
                    topology_changed: false,
                    next_icon_batch: None,
                    inbound_drop_completed: None,
                    drop_state_changed: false,
                    toast: None,
                })
            }
            SessionUpdate::WindowOpenResult {
                app_id,
                ok,
                error,
                windows,
            } => {
                let mut topology_changed = false;
                if *ok && !windows.is_empty() {
                    for win in windows {
                        if let Some(slot) = self
                            .topology
                            .iter_mut()
                            .find(|w| w.window_id == win.window_id)
                        {
                            *slot = win.clone();
                        } else {
                            self.topology.push(win.clone());
                        }
                    }
                    topology_changed = true;
                }
                let toast = if !*ok {
                    self.remove_desired_open_app(app_id);
                    Some(format!(
                        "打开应用失败（{app_id}）：{}",
                        error.as_deref().unwrap_or("未知错误")
                    ))
                } else {
                    None
                };
                Some(UpdateEffect {
                    capabilities_changed: false,
                    apps_changed: false,
                    topology_changed,
                    next_icon_batch: None,
                    inbound_drop_completed: None,
                    drop_state_changed: false,
                    toast,
                })
            }
            SessionUpdate::WindowTopology { revision, windows } => {
                // 严格单调 revision 保护：拒绝重复或更低修订号（含 revision == 0 防水位复位攻击）
                if self
                    .last_topology_revision
                    .is_some_and(|last| *revision <= last)
                {
                    return None;
                }
                self.last_topology_revision = Some(*revision);
                self.topology = windows.clone();
                Some(UpdateEffect {
                    capabilities_changed: false,
                    apps_changed: false,
                    topology_changed: true,
                    next_icon_batch: None,
                    inbound_drop_completed: None,
                    drop_state_changed: false,
                    toast: None,
                })
            }
            SessionUpdate::WindowBadge {
                app_id,
                badge_label,
                ..
            } => {
                for app in &mut self.apps {
                    if &app.app_id == app_id {
                        app.badge_label = badge_label.clone();
                    }
                }
                Some(UpdateEffect {
                    capabilities_changed: false,
                    apps_changed: true,
                    topology_changed: false,
                    next_icon_batch: None,
                    inbound_drop_completed: None,
                    drop_state_changed: false,
                    toast: None,
                })
            }
            SessionUpdate::WindowNotification { title, body, .. } => Some(UpdateEffect {
                capabilities_changed: false,
                apps_changed: false,
                topology_changed: false,
                next_icon_batch: None,
                inbound_drop_completed: None,
                drop_state_changed: false,
                toast: Some(format!("远端通知：{title} {body}").trim().to_string()),
            }),
            SessionUpdate::WindowDropEvent(ev) => {
                let mut inbound_drop_completed = None;
                let mut drop_state_changed = false;
                let toast = match ev {
                    WindowDropUpdateEvent::InboundStarted { blob_id, .. } => {
                        if !self.active_drop_blobs.contains(blob_id) {
                            self.active_drop_blobs.push(*blob_id);
                            drop_state_changed = true;
                        }
                        None
                    }
                    WindowDropUpdateEvent::Progress { blob_id, .. } => {
                        if !self.active_drop_blobs.contains(blob_id) {
                            self.active_drop_blobs.push(*blob_id);
                            drop_state_changed = true;
                        }
                        None
                    }
                    WindowDropUpdateEvent::InboundCompleted {
                        blob_id,
                        filename,
                        temp_path,
                        ..
                    } => {
                        let prev_len = self.active_drop_blobs.len();
                        self.active_drop_blobs.retain(|&id| id != *blob_id);
                        drop_state_changed = self.active_drop_blobs.len() != prev_len;
                        inbound_drop_completed = Some((temp_path.clone(), filename.clone()));
                        None
                    }
                    WindowDropUpdateEvent::OutboundCompleted {
                        blob_id, filename, ..
                    } => {
                        let prev_len = self.active_drop_blobs.len();
                        self.active_drop_blobs.retain(|&id| id != *blob_id);
                        drop_state_changed = self.active_drop_blobs.len() != prev_len;
                        Some(format!("文件已拖放到远端窗口：{filename}"))
                    }
                    WindowDropUpdateEvent::TransferFailed { blob_id, error, .. } => {
                        let prev_len = self.active_drop_blobs.len();
                        self.active_drop_blobs.retain(|&id| id != *blob_id);
                        drop_state_changed = self.active_drop_blobs.len() != prev_len;
                        Some(format!("窗口文件拖放失败：{error}"))
                    }
                    WindowDropUpdateEvent::TransferRejected {
                        blob_id, reason, ..
                    } => {
                        let prev_len = self.active_drop_blobs.len();
                        self.active_drop_blobs.retain(|&id| id != *blob_id);
                        drop_state_changed = self.active_drop_blobs.len() != prev_len;
                        Some(format!("窗口文件拖放被拒：{reason}"))
                    }
                    WindowDropUpdateEvent::TransferCancelled {
                        blob_id, reason, ..
                    } => {
                        let prev_len = self.active_drop_blobs.len();
                        self.active_drop_blobs.retain(|&id| id != *blob_id);
                        drop_state_changed = self.active_drop_blobs.len() != prev_len;
                        Some(format!("窗口文件拖放已取消：{reason}"))
                    }
                };
                Some(UpdateEffect {
                    capabilities_changed: false,
                    apps_changed: false,
                    topology_changed: false,
                    next_icon_batch: None,
                    inbound_drop_completed,
                    drop_state_changed,
                    toast,
                })
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rc_client_core::display_ctrl::RemoteAppIcon;

    #[test]
    fn watch_only_blocks_window_write_ops_and_allows_reads() {
        let req_idr = DisplayControlMsg::WindowRequestIdr {
            stream_id: 1,
            reason: 1,
        };
        let list_apps = DisplayControlMsg::WindowListAppsReq;
        let get_icons = DisplayControlMsg::WindowGetAppIconsReq {
            app_ids: vec!["a".into()],
        };
        let open_app = DisplayControlMsg::WindowOpenAppReq {
            app_id: "a".into(),
            display_scheme: Default::default(),
        };
        let close_win = DisplayControlMsg::WindowCloseReq { window_id: 1 };

        assert!(should_allow_window_ctrl(true, &req_idr));
        assert!(should_allow_window_ctrl(true, &list_apps));
        assert!(should_allow_window_ctrl(true, &get_icons));
        assert!(!should_allow_window_ctrl(true, &open_app));
        assert!(!should_allow_window_ctrl(true, &close_win));
        assert!(should_allow_window_ctrl(false, &open_app));
    }

    #[test]
    fn icon_queue_batches_at_most_eight_per_request() {
        let mut st = WindowModeState::default();
        let apps: Vec<RemoteAppInfo> = (0..11)
            .map(|i| RemoteAppInfo {
                app_id: format!("app-{i}"),
                name: format!("App {i}"),
                pid: None,
                is_running: true,
                window_count: 1,
                icon_hash: format!("h-{i}"),
                badge_label: None,
                bundle_path: None,
            })
            .collect();
        let eff = st
            .apply_update(&SessionUpdate::WindowAppsList { apps })
            .expect("apps update");
        let batch1 = eff.next_icon_batch.expect("first batch");
        assert_eq!(batch1.len(), MAX_APP_ICONS_PER_REQUEST);

        // 在途期间不发第二批
        assert!(st.take_next_icon_batch().is_none());

        let icons: Vec<RemoteAppIcon> = batch1
            .iter()
            .map(|id| RemoteAppIcon {
                app_id: id.clone(),
                icon_hash: "h".into(),
                mime: "image/png".into(),
                png_base64: "abc".into(),
            })
            .collect();
        let eff2 = st
            .apply_update(&SessionUpdate::WindowAppIcons { icons })
            .expect("icons update");
        let batch2 = eff2.next_icon_batch.expect("second batch");
        assert_eq!(batch2.len(), 3);
    }

    #[test]
    fn topology_revision_rejects_regressed_updates_and_resets_on_reconnect() {
        let mut st = WindowModeState::default();
        assert!(st
            .apply_update(&SessionUpdate::WindowTopology {
                revision: 5,
                windows: Vec::new(),
            })
            .is_some());
        assert_eq!(st.last_topology_revision, Some(5));
        // 重复 revision 5、过期 revision 3、乱序 revision 0 均被拒绝
        for bad in [5u64, 3, 0] {
            assert!(st
                .apply_update(&SessionUpdate::WindowTopology {
                    revision: bad,
                    windows: Vec::new(),
                })
                .is_none());
        }
        assert_eq!(st.last_topology_revision, Some(5));
        // 重连后 revision 与音频开关复位且保留 desired_open_apps 待恢复
        st.app_audio_enabled = true;
        st.record_desired_open_app("c:\\app\\note.exe");
        st.prepare_for_reconnect();
        assert_eq!(st.last_topology_revision, None);
        assert!(!st.app_audio_enabled);
        assert!(st.pending_restore_apps);
        assert_eq!(st.desired_open_apps, vec!["c:\\app\\note.exe"]);
    }
}
