//! 用户态代理模式状态同步、`AgentProxyView` 统一读取口、12 项关窗守卫与服务就绪文案。
//!
//! 将 `rc-ui` 代理模式的全部同步逻辑收敛于本模块，保持 `app/mod.rs` 精简且零重复耦合。

use std::sync::atomic::Ordering;

use rc_appcore::agent_ipc::{AgentSnapshot, SignalEventsDrain};
use rc_appcore::daemon_ipc::{self, BindingState};
use rc_client_core::auth_client::MyDeviceInfo;
use rc_client_core::host_bridge::ActiveControllerSession;
use rc_client_core::server_config;
use windows::core::{Interface, Result};
use windows::UI::Xaml::Shapes::{Ellipse, Shape};

use super::super::{actions::*, App, WithContext};
use crate::biz::agent_proxy::{self, AgentSyncHandle, AgentSyncUpdate};
use crate::biz::autostart::AutoStartResult;
use crate::ui::widgets;

/// 代理模式下连续 `NotFound` 且守护服务处于 `standdown` 达到该拍数即优雅退出前台 `rc-ui`。
const PROXY_QUIT_WATCHDOG_THRESHOLD: u32 = 2;

impl App {
    /// `open_main()` 完成前消费后台工作线程预取的首帧 `AgentSnapshot` 并启动后台 500ms `rc-ui-agent-sync` 线程。
    ///
    /// 关键不变量：
    /// - 全程零 UI 线程阻塞 Named Pipe IPC（首帧快照已在认证工作线程中预取）；
    /// - 立即记录基线 `kick_seq` / `auth_relogin_seq`；
    /// - 按 `prev_session_active = false` 立即触发 `on_host_assist_active(snap.session_active)`，消除 500ms 解锁逃逸窗；
    /// - **绝不因首帧 `logged_in == false` 踢回登录页**（后台可能尚未消化本次新登录的 `ReloadAuthAndCerts`）。
    pub(crate) fn sync_initial_agent_snapshot_on_open_main(
        &mut self,
        prefetched: Option<(AgentSnapshot, Option<SignalEventsDrain>)>,
    ) -> Result<()> {
        if !self.proxy_mode {
            return Ok(());
        }
        self.stop_agent_sync();
        self.proxy_view.reset_for_logout();

        let (init_seq, init_epoch) = if let Some((snapshot, drain)) = prefetched {
            self.proxy_view.baseline_kick_seq = snapshot.kick_seq;
            self.proxy_view.baseline_auth_relogin_seq = snapshot.auth_relogin_seq;
            self.proxy_view.initial_synced = true;
            self.proxy_view.prev_session_active = false;
            let seq = drain
                .as_ref()
                .map(|d| d.latest_seq)
                .unwrap_or(snapshot.events_seq);
            let epoch = drain.as_ref().map(|d| d.signal_epoch).unwrap_or(0);
            self.apply_agent_snapshot(snapshot, drain, true)?;
            (seq, epoch)
        } else {
            // 首帧未预取到不阻塞开窗，后台同步线程将在 500ms 后补齐
            (0, 0)
        };

        let sync_gen = self.agent_sync_gen;
        let events = self.sender();
        self.agent_sync = Some(AgentSyncHandle::spawn(
            init_seq,
            init_epoch,
            std::sync::Arc::clone(&self.handoff_paused),
            move |update| {
                events.send(Event::AgentSync(sync_gen, update));
            },
        ));
        Ok(())
    }

    /// 停止并回收后台 500ms 代理同步线程（递增 `agent_sync_gen` 丢弃已入队滞留快照）。
    pub(crate) fn stop_agent_sync(&mut self) {
        self.agent_sync_gen = self.agent_sync_gen.wrapping_add(1);
        if let Some(mut handle) = self.agent_sync.take() {
            handle.stop();
        }
    }

    /// 消费后台 `rc-ui-agent-sync` 线程投递的快照或离线事件（按 `sync_gen` 过滤已停旧线程滞留事件）。
    pub(crate) fn on_agent_sync_update(
        &mut self,
        sync_gen: u64,
        update: AgentSyncUpdate,
    ) -> Result<()> {
        if !self.proxy_mode || sync_gen != self.agent_sync_gen {
            return Ok(());
        }
        match update {
            AgentSyncUpdate::Synced { snapshot, drain } => {
                self.proxy_view.consecutive_not_found = 0;
                if !self.logged_in {
                    return Ok(());
                }
                let drain = drain.map(|d| *d);
                if !self.proxy_view.initial_synced {
                    self.proxy_view.baseline_kick_seq = snapshot.kick_seq;
                    self.proxy_view.baseline_auth_relogin_seq = snapshot.auth_relogin_seq;
                    self.proxy_view.initial_synced = true;
                    self.proxy_view.prev_session_active = false;
                    return self.apply_agent_snapshot(*snapshot, drain, true);
                }
                self.apply_agent_snapshot(*snapshot, drain, false)
            }
            AgentSyncUpdate::AgentNotFound { daemon_standdown } => {
                // 后台代理离线/重启期间立即复位信令修订号基线，避免新进程同 signal_epoch 低 revision 被误判倒退
                self.proxy_view.last_signal_revision = None;
                if self.handoff_in_flight || self.handoff_paused.load(Ordering::Acquire) {
                    return Ok(());
                }
                self.proxy_view.consecutive_not_found =
                    self.proxy_view.consecutive_not_found.saturating_add(1);
                // 客户端安全锁定期间（含 auto_lock_on_start）严禁借看门狗绕过 CLOSE_GUARD 退前台
                if self.proxy_view.consecutive_not_found >= PROXY_QUIT_WATCHDOG_THRESHOLD
                    && daemon_standdown
                    && !self.client_lock.locked
                {
                    tracing::info!(
                        "[proxy-watchdog] 连续 {} 拍未见后台代理且守护服务处于 standdown，优雅退出前台",
                        self.proxy_view.consecutive_not_found
                    );
                    crate::ui::shell::request_close_ui_only(self.hwnd);
                }
                Ok(())
            }
        }
    }

    fn apply_agent_snapshot(
        &mut self,
        mut snapshot: AgentSnapshot,
        drain: Option<SignalEventsDrain>,
        is_initial: bool,
    ) -> Result<()> {
        // 仅在守护纳管态同步已知最新守护代次；并在代理重启序号回零时向下钳位基线，避免吞掉新代理的后续踢线/重登
        if self.daemon_managed_cached && snapshot.auth_epoch > self.known_auth_epoch {
            self.known_auth_epoch = snapshot.auth_epoch;
        }
        if snapshot.kick_seq < self.proxy_view.baseline_kick_seq {
            self.proxy_view.baseline_kick_seq = snapshot.kick_seq;
        }
        if snapshot.auth_relogin_seq < self.proxy_view.baseline_auth_relogin_seq {
            self.proxy_view.baseline_auth_relogin_seq = snapshot.auth_relogin_seq;
        }

        // 1. 服务端终态踢线检测（屏蔽本机改密在途/宽限窗内或旧 epoch 的自踢线，彻底防改密误登出）
        if !is_initial && snapshot.kick_seq > self.proxy_view.baseline_kick_seq {
            self.proxy_view.baseline_kick_seq = snapshot.kick_seq;
            if self.is_stale_password_kick(
                snapshot.kicked_reason.as_deref(),
                Some(snapshot.auth_epoch),
            ) {
                tracing::info!(
                    "[proxy-sync] 忽略改密过渡期旧会话踢线（snap_epoch={}, known_epoch={}）",
                    snapshot.auth_epoch,
                    self.known_auth_epoch,
                );
            } else {
                let reason = snapshot
                    .kicked_reason
                    .clone()
                    .unwrap_or_else(|| "账号登录态已失效".to_string());
                let expected_epoch = snapshot.auth_epoch;
                // 同步清理当前进程的本地凭据，杜绝后台线程晚到误删用户重新登录的新会话
                self.auth.manager().wipe_local_credentials();
                self.spawn_revoke_daemon_on_kick(expected_epoch);
                self.set_busy(false)?;
                self.return_to_login(format!("已退出登录：{reason}"))?;
                return Ok(());
            }
        }

        // 2. 便携态后台单点 AuthMaintainer 401/吊销通知
        if !is_initial && snapshot.auth_relogin_seq > self.proxy_view.baseline_auth_relogin_seq {
            self.proxy_view.baseline_auth_relogin_seq = snapshot.auth_relogin_seq;
            if !self.is_in_password_change_grace() {
                let reason = snapshot
                    .auth_relogin_reason
                    .clone()
                    .unwrap_or_else(|| "登录已失效，请重新登录".to_string());
                self.set_busy(false)?;
                self.return_to_login(format!("登录已失效：{reason}"))?;
                return Ok(());
            }
        }

        let prev_temp_code = self.proxy_view.snapshot.temp_code.clone();
        let prev_display_addr = self.proxy_view.snapshot.display_addr.clone();
        let prev_listen_port = self.proxy_view.snapshot.listen_port;
        let prev_controllers = self.proxy_view.snapshot.active_controllers.clone();
        let prev_upnp_status = self.proxy_view.snapshot.upnp_status.clone();
        let prev_session_active = self.proxy_view.prev_session_active;

        // 校验同信令代际内的 `signal_revision` 单调性，防止滞留旧快照倒退信令状态；
        // 代理重启（`signal_revision == 0` 或 `events_seq` 回绕）或新信令代际（`signal_epoch` 变更）允许复位。
        let epoch_changed = drain
            .as_ref()
            .is_some_and(|d| d.signal_epoch != self.proxy_view.signal_epoch);
        let seq_rewound = snapshot.events_seq < self.proxy_view.events_seq;
        if is_initial || epoch_changed || seq_rewound || snapshot.signal_revision == 0 {
            self.proxy_view.last_signal_revision =
                (snapshot.signal_revision > 0).then_some(snapshot.signal_revision);
        } else if self
            .proxy_view
            .last_signal_revision
            .is_some_and(|prev| snapshot.signal_revision < prev)
        {
            snapshot.signal_online = self.proxy_view.snapshot.signal_online;
            snapshot.signal_state = self.proxy_view.snapshot.signal_state.clone();
            snapshot.signal_revision = self.proxy_view.snapshot.signal_revision;
            snapshot.signal_error = self.proxy_view.snapshot.signal_error.clone();
            snapshot.signal_ui_error = self.proxy_view.snapshot.signal_ui_error.clone();
            snapshot.device_id = self.proxy_view.snapshot.device_id.clone();
        } else {
            self.proxy_view.last_signal_revision = Some(snapshot.signal_revision);
        }

        let error_msg = snapshot
            .signal_ui_error
            .as_ref()
            .map(rc_appcore::auth_text::ui_error_text)
            .or_else(|| snapshot.signal_error.clone());
        let online = snapshot.signal_online && error_msg.is_none() && snapshot.device_id.is_some();
        let device_id = snapshot.device_id.clone();
        let session_active = snapshot.session_active;
        let controllers_changed = snapshot.active_controllers != prev_controllers
            || session_active != prev_session_active;
        let temp_code_changed = snapshot.temp_code != prev_temp_code;
        let lan_addr_changed =
            snapshot.display_addr != prev_display_addr || snapshot.listen_port != prev_listen_port;
        let upnp_status_changed = snapshot.upnp_status != prev_upnp_status;

        self.proxy_view.snapshot = snapshot;
        self.proxy_view.prev_session_active = session_active;

        // 2.5 先消费本批增量事件流更新 `proxy_view.(signal_epoch, events_seq)`，再触发后续
        // `refresh_devices_on_signal`，避免新发起的 REST 刷新捕获到旧游标导致重放过期增量。
        if let Some(d) = drain {
            self.apply_signal_events_drain(d)?;
        }

        // 3. 更新侧栏信令状态圆点与文案 + 设备码缓存 + 重连触发静默刷列表
        let (dot_hex, state_text) = match error_msg.as_deref() {
            Some(msg) => ("#C2403A", format!("信令：{msg}")),
            None if online => ("#22B573", "信令在线".to_string()),
            None => ("#C2CBD9", "信令连接中…".to_string()),
        };
        self.label("StatusText", &state_text)?;
        self.tooltip("StatusText", &state_text)?;
        if let Some(dot) = self.find_opt::<Ellipse>("StatusDot") {
            let shape: Shape = dot.cast()?;
            shape
                .SetFill(&widgets::solid_brush(dot_hex)?)
                .ctx(|| "设置状态圆点颜色".to_string())?;
        }
        self.refresh_devices_on_signal(online, device_id.as_deref())?;
        if let Some(id) = device_id.as_deref() {
            self.label("LocalIdText", &server_config::format_device_id(id))?;
            if online && self.online_override.get(id) != Some(&true) {
                self.online_override.insert(id.to_string(), true);
                self.render_devices()?;
            }
            if self.auth.server_config().cached_device_id.as_deref() != Some(id) {
                let mut cfg = self.auth.server_config();
                cfg.cached_device_id = Some(id.to_string());
                if let Err(err) = server_config::save_to_path(&self.auth.server_path(), &cfg) {
                    self.label("AssistError", &format!("保存设备码失败：{err}"))?;
                }
                self.auth.manager().update_server_config(cfg);
            }
        }

        // 4. 被控会话状态跃迁 → 触发「远程协助期间自动锁定」与横幅/抽屉更新
        if session_active != prev_session_active {
            if session_active {
                self.host_session_start_tick = self.tick;
            }
            self.on_host_assist_active(session_active)?;
        }
        if is_initial || controllers_changed {
            self.finish_disconnect_ui()?;
        }
        if is_initial || temp_code_changed {
            self.refresh_host_code()?;
        }
        if is_initial || lan_addr_changed {
            self.render_p2_lan_sub()?;
        }
        if is_initial || upnp_status_changed {
            self.render_upnp_status()?;
        }
        Ok(())
    }

    fn apply_signal_events_drain(&mut self, drain: SignalEventsDrain) -> Result<()> {
        self.proxy_view.record_drain(&drain);
        let mut list_dirty = false;
        let mut control_changed = false;
        let mut went_offline = false;

        enum LiveProxyDelta<'a> {
            Device(&'a rc_appcore::agent_ipc::DeviceStatusDelta),
            Control(&'a rc_appcore::agent_ipc::ControlStateDelta),
            Wol(&'a rc_appcore::agent_ipc::WolStatusDelta),
            Power(&'a rc_appcore::agent_ipc::PowerCapabilityDelta),
        }
        let mut ordered: Vec<(u64, LiveProxyDelta<'_>)> = Vec::with_capacity(
            drain.device_deltas.len()
                + drain.control_state_deltas.len()
                + drain.wol_deltas.len()
                + drain.power_deltas.len(),
        );
        for ev in &drain.device_deltas {
            ordered.push((ev.seq, LiveProxyDelta::Device(ev)));
        }
        for cs in &drain.control_state_deltas {
            ordered.push((cs.seq, LiveProxyDelta::Control(cs)));
        }
        for wol in &drain.wol_deltas {
            ordered.push((wol.seq, LiveProxyDelta::Wol(wol)));
        }
        for pwr in &drain.power_deltas {
            ordered.push((pwr.seq, LiveProxyDelta::Power(pwr)));
        }
        ordered.sort_by_key(|(seq, _)| *seq);

        if !ordered.is_empty() {
            for (_seq, item) in ordered {
                match item {
                    LiveProxyDelta::Device(ev) => {
                        let prev_online = self
                            .online_override
                            .insert(ev.device_id.clone(), ev.online)
                            .or_else(|| {
                                self.devices
                                    .iter()
                                    .find(|d| d.device_id == ev.device_id)
                                    .map(|d| d.online)
                            })
                            .unwrap_or(false);
                        if !ev.online {
                            self.controlled.remove(&ev.device_id);
                            control_changed = true;
                            if prev_online {
                                went_offline = true;
                            }
                        }
                        if let Some(dev) = self
                            .devices
                            .iter_mut()
                            .find(|d| d.device_id == ev.device_id)
                        {
                            dev.online = ev.online;
                            if !ev.online {
                                dev.active_controllers.clear();
                                dev.power_control_capable = false;
                                if matches!(
                                    dev.wol_reachability_reason.as_str(),
                                    "online" | "already_online"
                                ) {
                                    dev.wol_reachable = None;
                                    dev.wol_reachability_reason.clear();
                                }
                            }
                            if let Some(allow) = ev.allow_remote_control {
                                dev.allow_remote_control = allow;
                            }
                        }
                    }
                    LiveProxyDelta::Control(cs) => {
                        if let Some(dev) = self
                            .devices
                            .iter_mut()
                            .find(|d| d.device_id == cs.device_id)
                        {
                            dev.active_controllers = cs.controllers.clone();
                        }
                        self.remember_controllers(&cs.device_id, cs.controllers.clone());
                        control_changed = true;
                    }
                    LiveProxyDelta::Wol(wol) => {
                        if let Some(dev) = self
                            .devices
                            .iter_mut()
                            .find(|d| d.device_id == wol.device_id)
                        {
                            dev.wol_capable = wol.wol_capable;
                        }
                    }
                    LiveProxyDelta::Power(pwr) => {
                        if let Some(dev) = self
                            .devices
                            .iter_mut()
                            .find(|d| d.device_id == pwr.device_id)
                        {
                            dev.power_control_capable = pwr.power_control_capable;
                        }
                    }
                }
            }
            list_dirty = true;
        }
        for st in drain.power_status_deltas {
            self.on_power_status_event(st.event)?;
        }
        if control_changed
            && self
                .takeover_target
                .as_ref()
                .is_some_and(|target| !self.controlled.contains_key(target))
        {
            self.close_modal()?;
        }
        if drain.lan_codes != self.lan_codes {
            self.lan_codes = drain.lan_codes;
            list_dirty = true;
        }

        if list_dirty {
            self.render_sidebar_devices()?;
            self.render_devices()?;
            if self.page == Page::DeviceDetail {
                self.render_p1()?;
            }
            if self.page == Page::Favorites {
                self.render_favorites()?;
            }
            if self.chrome.modal == Some(super::chrome::Modal::MoreTools) {
                if let Some(target_id) = self.more_tools_target.clone() {
                    if let Some(dev) = self
                        .devices
                        .iter()
                        .find(|d| d.device_id == target_id)
                        .cloned()
                    {
                        self.chrome.more_tools_ctx = Some(self.more_tools_ctx_for(&dev));
                        let _ = self.sync_more_tools_reorder_mode();
                    }
                }
            }
        }
        if went_offline {
            let _ = self.refresh_devices_silently();
        }
        Ok(())
    }

    /// 装入 REST 返回的设备列表，并按严格递增 `seq` 统一叠加在 REST 发起之后到达的全部实时增量
    ///（在线态、`allow_remote_control`、活跃控制端、WoL 能力）后再安装与校验路由，
    /// 彻底消除 `dev_deltas` 与 `ctrl_deltas` 乱序覆盖及未叠加快照误踢 P1 详情页的问题。
    pub(crate) fn install_devices_with_base_seq(
        &mut self,
        mut devices: Vec<MyDeviceInfo>,
        base_signal_epoch: u64,
        base_events_seq: u64,
    ) -> Result<()> {
        if !self.proxy_mode {
            let cur_epoch = self.runtime.generation();
            let effective_base =
                if base_signal_epoch != cur_epoch || self.standalone_events_seq < base_events_seq {
                    0
                } else {
                    base_events_seq
                };
            for (seq, delta) in &self.standalone_deltas {
                if *seq <= effective_base {
                    continue;
                }
                match delta {
                    crate::app::StandaloneSignalDelta::DeviceStatus {
                        device_id,
                        online,
                        allow_remote_control,
                    } => {
                        self.online_override.insert(device_id.clone(), *online);
                        if let Some(dev) = devices.iter_mut().find(|d| d.device_id == *device_id) {
                            dev.online = *online;
                            if !*online {
                                dev.active_controllers.clear();
                                dev.power_control_capable = false;
                                if matches!(
                                    dev.wol_reachability_reason.as_str(),
                                    "online" | "already_online"
                                ) {
                                    dev.wol_reachable = None;
                                    dev.wol_reachability_reason.clear();
                                }
                            }
                            dev.allow_remote_control = *allow_remote_control;
                        }
                    }
                    crate::app::StandaloneSignalDelta::ControlState {
                        device_id,
                        controllers,
                    } => {
                        if let Some(dev) = devices.iter_mut().find(|d| d.device_id == *device_id) {
                            dev.active_controllers = controllers.clone();
                        }
                    }
                    crate::app::StandaloneSignalDelta::WolCapability {
                        device_id,
                        wol_capable,
                    } => {
                        if let Some(dev) = devices.iter_mut().find(|d| d.device_id == *device_id) {
                            dev.wol_capable = *wol_capable;
                        }
                    }
                    crate::app::StandaloneSignalDelta::PowerCapability {
                        device_id,
                        power_control_capable,
                    } => {
                        if let Some(dev) = devices.iter_mut().find(|d| d.device_id == *device_id) {
                            dev.power_control_capable = *power_control_capable;
                        }
                    }
                }
            }
            return self.install_devices(devices);
        }
        // 若 REST 期间发生信令重连或代理重启（signal_epoch 变化或 events_seq 回绕），叠加新代际全部增量
        let effective_base = if base_signal_epoch != self.proxy_view.signal_epoch
            || self.proxy_view.events_seq < base_events_seq
        {
            0
        } else {
            base_events_seq
        };
        let (dev_deltas, ctrl_deltas) = self.proxy_view.deltas_after(effective_base);
        let wol_deltas = self.proxy_view.wol_deltas_after(effective_base);
        let power_deltas = self.proxy_view.power_deltas_after(effective_base);
        enum UnifiedProxyDelta {
            Device(rc_appcore::agent_ipc::DeviceStatusDelta),
            Control(rc_appcore::agent_ipc::ControlStateDelta),
            Wol(rc_appcore::agent_ipc::WolStatusDelta),
            Power(rc_appcore::agent_ipc::PowerCapabilityDelta),
        }
        let mut ordered: Vec<(u64, UnifiedProxyDelta)> = Vec::with_capacity(
            dev_deltas.len() + ctrl_deltas.len() + wol_deltas.len() + power_deltas.len(),
        );
        for ev in dev_deltas {
            ordered.push((ev.seq, UnifiedProxyDelta::Device(ev)));
        }
        for cs in ctrl_deltas {
            ordered.push((cs.seq, UnifiedProxyDelta::Control(cs)));
        }
        for wol in wol_deltas {
            ordered.push((wol.seq, UnifiedProxyDelta::Wol(wol)));
        }
        for pwr in power_deltas {
            ordered.push((pwr.seq, UnifiedProxyDelta::Power(pwr)));
        }
        ordered.sort_by_key(|(seq, _)| *seq);
        for (_seq, item) in ordered {
            match item {
                UnifiedProxyDelta::Device(ev) => {
                    self.online_override.insert(ev.device_id.clone(), ev.online);
                    if let Some(dev) = devices.iter_mut().find(|d| d.device_id == ev.device_id) {
                        dev.online = ev.online;
                        if !ev.online {
                            dev.active_controllers.clear();
                            dev.power_control_capable = false;
                            if matches!(
                                dev.wol_reachability_reason.as_str(),
                                "online" | "already_online"
                            ) {
                                dev.wol_reachable = None;
                                dev.wol_reachability_reason.clear();
                            }
                        }
                        if let Some(allow) = ev.allow_remote_control {
                            dev.allow_remote_control = allow;
                        }
                    }
                }
                UnifiedProxyDelta::Control(cs) => {
                    if let Some(dev) = devices.iter_mut().find(|d| d.device_id == cs.device_id) {
                        dev.active_controllers = cs.controllers;
                    }
                }
                UnifiedProxyDelta::Wol(wol) => {
                    if let Some(dev) = devices.iter_mut().find(|d| d.device_id == wol.device_id) {
                        dev.wol_capable = wol.wol_capable;
                    }
                }
                UnifiedProxyDelta::Power(pwr) => {
                    if let Some(dev) = devices.iter_mut().find(|d| d.device_id == pwr.device_id) {
                        dev.power_control_capable = pwr.power_control_capable;
                    }
                }
            }
        }
        self.install_devices(devices)
    }

    /// 统一取消全部在途出站连接尝试（覆盖全仓库 5 处取消点，并向代理发送 `CancelConnect`）。
    pub(crate) fn cancel_in_flight_connect(&mut self) {
        if let Some(cancel) = self.connect_cancel_flag.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.connect_attempt_id = self.connect_attempt_id.wrapping_add(1).max(1);
        if self.proxy_mode {
            if let Some(req_id) = self.proxy_view.active_connect_request_id.take() {
                agent_proxy::proxy_cancel_connect_async(req_id);
            }
        }
    }

    /// 同步代理模式下的 12 项在途操作守卫至 `shell::HIDE_INSTEAD_OF_CLOSE_UI`。
    ///
    /// 任一守卫为真时，点主窗 `×` 降级为 `SW_HIDE`；全部为假时，点主窗 `×` 真正退出 `rc-ui` 释放内存。
    pub(crate) fn sync_close_ui_only_guard(&self) {
        if !self.proxy_mode {
            return;
        }
        let hide_instead = self.session.is_some()
            || self.session_host.is_some()
            || self.term.host.is_some()
            || self.pending_launch_target.is_some()
            || self.connect_cancel_flag.is_some()
            || self.pending_reconnect_tick.is_some()
            || self.session_switch_reconnect.is_some()
            || self.retiring_immersive.is_some()
            || self.keep_awake_guard.is_some()
            || self.chrome.is_update_busy()
            || self.busy
            || self.handoff_in_flight
            || self.password_change_in_flight
            || self.cert_renew_in_flight
            || self.is_vdd_op_busy()
            || self.power_ctrl.inflight
            || self.power_ctrl.countdown.is_some()
            || self.auto_lock_on_start_unlocked_this_session;
        crate::ui::shell::set_hide_instead_of_close_ui(hide_instead);
    }

    /// 安排 `SessionSwitching` 8 次 25 秒退避表中的下一次重试；已耗尽全部 8 次时返回 `false`。
    pub(crate) fn schedule_next_session_switch_attempt(&mut self) -> bool {
        let Some(sw) = self.session_switch_reconnect.as_mut() else {
            return false;
        };
        let Some((attempt, total, delay_ticks)) = sw.schedule_next() else {
            return false;
        };
        let target_id = sw.target_id.clone();
        let reason = sw.reason.clone();
        self.reconnect_target = Some(target_id);
        self.pending_reconnect_tick = Some(self.tick + delay_ticks);
        let msg = format!("{reason}，自动重连中（第 {attempt}/{total} 次）…");
        self.session_view = crate::biz::session::SessionView::Connecting(msg.clone());
        self.set_session_overlay(&msg, true);
        true
    }

    /// 统一读取当前本机活跃控制端名单（代理模式读 `proxy_view`，独立模式读 `host_rt`）。
    pub(crate) fn effective_host_controllers(&self) -> &[ActiveControllerSession] {
        if self.proxy_mode {
            &self.proxy_view.snapshot.active_controllers
        } else {
            self.host_rt.controllers()
        }
    }

    /// 统一判断本机是否正处于被控会话中。
    pub(crate) fn effective_host_session_active(&self) -> bool {
        if self.proxy_mode {
            self.proxy_view.snapshot.session_active
                || !self.proxy_view.snapshot.active_controllers.is_empty()
        } else {
            self.host_rt.session_active || !self.host_rt.controllers().is_empty()
        }
    }

    /// 统一判断被控服务是否正在运行。
    pub(crate) fn effective_host_running(&self) -> bool {
        if self.proxy_mode {
            self.proxy_view.snapshot.host_enabled
                && (self.proxy_view.snapshot.listen_port.is_some()
                    || self.proxy_view.snapshot.temp_code.is_some()
                    || self.proxy_view.snapshot.signal_online)
        } else {
            self.host_rt.handle.is_some()
        }
    }

    /// 统一读取当前 8 位临时验证码（未开启或非临时码模式返回空串）。
    pub(crate) fn effective_host_temp_code(&self) -> &str {
        if self.proxy_mode {
            self.proxy_view.snapshot.temp_code.as_deref().unwrap_or("")
        } else {
            &self.host_rt.temp_code
        }
    }

    /// 统一读取本机局域网直连可展示地址。
    pub(crate) fn effective_local_lan_addr(&self) -> Option<String> {
        if self.proxy_mode {
            self.proxy_view.snapshot.display_addr.clone()
        } else {
            let handle = self.host_rt.handle.as_ref()?;
            self.host_rt.display_addr.clone().or_else(|| {
                Some(rc_client_core::host_bridge::format_display_addr(
                    handle.listen_addr(),
                ))
            })
        }
    }

    /// 统一读取当前信令已分配的本机 9 位设备码（未在线时返回 `None`）。
    pub(crate) fn effective_signal_device_id(&self) -> Option<String> {
        if self.proxy_mode {
            self.proxy_view
                .snapshot
                .signal_online
                .then(|| self.proxy_view.snapshot.device_id.clone())
                .flatten()
        } else {
            self.runtime.snapshot().and_then(|s| s.device_id)
        }
    }

    /// 独立回退模式下，按后台缓存的守护纳管态动态挂载/卸载 `SignalRuntime` 单点守护令牌钩子（零阻塞 IPC）。
    pub(crate) fn sync_standalone_signal_token_hooks(&self) {
        if self.proxy_mode {
            return;
        }
        if self.daemon_managed_cached {
            let events_relogin = self.sender();
            let hooks = rc_appcore::signal_runtime::SignalRuntime::build_daemon_token_hooks(
                self.auth.manager(),
                std::sync::Arc::new(move |reason| {
                    events_relogin
                        .send(Event::LogoutFinished(Err(format!("登录已失效：{reason}"))));
                }),
                std::sync::Arc::new(|_, _| {}),
            );
            self.runtime.set_token_hooks(Some(hooks));
        } else {
            self.runtime.set_token_hooks(None);
        }
    }

    /// 当前是否正处于本机改密在途或改密后 3 秒宽限窗内。
    pub(crate) fn is_in_password_change_grace(&self) -> bool {
        self.password_change_in_flight
            || self
                .password_change_grace_until_tick
                .is_some_and(|until| self.tick <= until)
    }

    /// 判断一条踢线通知是否属于本机刚改密引发的旧连接自踢线（代理模式与独立回退模式共用）。
    pub(crate) fn is_stale_password_kick(
        &self,
        reason: Option<&str>,
        snap_epoch: Option<u64>,
    ) -> bool {
        let is_password_kick = reason.is_some_and(|r| {
            let lower = r.to_ascii_lowercase();
            lower.contains("password") || r.contains("密码")
        });
        let epoch_stale = self.daemon_managed_cached
            && snap_epoch.is_some_and(|ep| self.known_auth_epoch > 0 && ep < self.known_auth_epoch);
        (self.is_in_password_change_grace() && is_password_kick) || epoch_stale
    }

    /// 在后台线程按 `expected_epoch` 条件撤销守护服务凭据；仅在撤销成功且本地标记未升代时删标记，
    /// 绝不触碰用户重新登录后的新会话或 `AuthSessionManager`。
    pub(crate) fn spawn_revoke_daemon_on_kick(&self, expected_epoch: u64) {
        let _ = std::thread::Builder::new()
            .name("rc-ui-revoke-on-kick".to_string())
            .spawn(move || {
                if !crate::biz::daemon_auth::is_daemon_managed_for_current_user() {
                    return;
                }
                let epoch_arg = (expected_epoch > 0).then_some(expected_epoch);
                if daemon_ipc::revoke_service_auth(false, epoch_arg).is_ok() {
                    let marker_path = daemon_ipc::DaemonManagedMarker::default_path();
                    let still_same_epoch = daemon_ipc::DaemonManagedMarker::load_from(&marker_path)
                        .is_some_and(|m| expected_epoch == 0 || m.auth_epoch <= expected_epoch);
                    if still_same_epoch {
                        crate::biz::daemon_auth::remove_managed_marker();
                    }
                }
            });
    }

    /// 统一从 `AutoStartResult` 刷新 `daemon_managed_cached` 与 `known_auth_epoch`：
    /// - 严格受 `is_standard_user_config_dir()` 门禁约束，绝不污染自定义 `RC_CONFIG_DIR` 隔离会话；
    /// - 仅当 `BoundSelf | ReloginRequired` 时记录 `known_auth_epoch`，其余态（含停服交还、未绑定或绑定他人）一律归零，
    ///   防止便携代理模式下 `snapshot.auth_epoch == 0 < known_auth_epoch` 吞掉真实踢线。
    pub(crate) fn sync_daemon_managed_from_autostart(&mut self, state: &AutoStartResult) {
        if !crate::biz::daemon_auth::is_standard_user_config_dir() || !state.running {
            self.daemon_managed_cached = false;
            self.known_auth_epoch = 0;
            return;
        }
        match state.binding.as_ref() {
            Some(binding)
                if matches!(
                    binding.state,
                    BindingState::BoundSelf | BindingState::ReloginRequired
                ) =>
            {
                self.daemon_managed_cached = true;
                if binding.auth_epoch > self.known_auth_epoch {
                    self.known_auth_epoch = binding.auth_epoch;
                }
            }
            _ => {
                self.daemon_managed_cached = false;
                self.known_auth_epoch = 0;
            }
        }
    }

    /// 发起一次带单调代次的后台守护状态探测（用于启动、登录与登出后实时刷新设置页就绪文案）。
    pub(crate) fn spawn_autostart_probe(&mut self) {
        self.autostart_probe_gen = self.autostart_probe_gen.wrapping_add(1).max(1);
        let probe_gen = self.autostart_probe_gen;
        let events = self.sender();
        std::thread::spawn(move || {
            let state = crate::biz::autostart::probe_service_state();
            events.send(Event::AutoStartProbed(probe_gen, state));
        });
    }

    /// 守护服务状态或认证模式变更后，按三模式重新对齐后台维护/观察线程（零阻塞 UI 线程）。
    pub(crate) fn restart_auth_maintainer(&mut self) {
        self.sync_standalone_signal_token_hooks();
        if !self.logged_in {
            self.auth.stop_maintainer();
            return;
        }
        let events_cert = self.sender();
        let events_relogin = self.sender();
        self.auth.start_maintainer(
            self.daemon_managed_cached,
            move |epoch| {
                events_cert.send(Event::DaemonCertSynced(epoch));
            },
            move |reason| {
                tracing::warn!("[auth] 需要重新登录：{reason}");
                events_relogin.send(Event::LogoutFinished(Err(format!("登录已失效：{reason}"))));
            },
        );
    }
}

/// 生成设置页「系统级后台服务」真实就绪状态说明文案（含登录前自动被控与绑定态）。
pub(crate) fn format_autostart_caption(res: &AutoStartResult) -> String {
    if !res.running {
        return "便携模式（未启用服务）：重启停在登录界面时不会自动上线，锁屏与 UAC 弹窗期间画面会暂停；开启以启用重启免登录被控、锁屏/UAC 与 Ctrl+Alt+Del（需 UAC 授权）".to_string();
    }
    if res.status.as_ref().is_some_and(|s| s.standdown) {
        return "后台服务已暂停托管（用户主动退出态，下次重启或重新打开主界面后自动恢复）"
            .to_string();
    }
    let prelogin_ready = res.status.as_ref().is_some_and(|s| s.prelogin_ready)
        || res.binding.as_ref().is_some_and(|b| b.prelogin_ready);
    match res.binding.as_ref() {
        Some(b) => match b.state {
            BindingState::BoundSelf => {
                if prelogin_ready || b.host_enabled {
                    "后台服务运行中 · 已绑定当前账号（支持重启未登录自动上线、锁屏/UAC 安全桌面与 Ctrl+Alt+Del）".to_string()
                } else {
                    "后台服务运行中 · 已绑定当前账号（本机被控已关闭，重启未登录时不会上线）"
                        .to_string()
                }
            }
            BindingState::Unbound => {
                "后台服务运行中 · 尚未绑定登录账号（登录账号后将自动启用重启未登录被控）"
                    .to_string()
            }
            BindingState::BoundOtherUser => {
                "后台服务运行中 · 已绑定至本机其他 Windows 账号（当前账号以独立会话运行）"
                    .to_string()
            }
            BindingState::ReloginRequired => {
                "后台服务运行中 · 托管登录态已过期，请重新登录以恢复重启未登录自动被控"
                    .to_string()
            }
        },
        None => {
            "后台服务运行中（支持重启未登录自动上线、锁屏、UAC 安全桌面、管理员窗口远控与 Ctrl+Alt+Del）".to_string()
        }
    }
}
