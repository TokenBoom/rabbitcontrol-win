//! `rc-ui` 用户态代理模式 IPC 客户端、后台 500ms 同步线程与增量事件缓冲（GUI-free，零 `unsafe`）。
//!
//! 设计不变量：
//! - 所有阻塞命名管道调用均在后台工作线程执行，绝不阻塞 XAML 50ms UI 线程；
//! - `rc-ui-agent-sync` 仅以 [`AgentIpcError::NotFound`] 判定代理离线，绝不因 `Io`/`TimedOut` 误判；
//! - `RequestConnect` 完整透传 `ConnectGrantReply` 并还原 `local_udp_outbound_interface`（保留 TUN 物理旁路）；
//! - 取消建连时若已拿到 `ConnectGrant`，立即经 `SendConnectCancel` 通知对端释放句柄。

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rc_appcore::agent_ipc::{
    self, AgentIpcError, AgentSnapshot, ConnectGrantReply, ControlStateDelta, DeviceStatusDelta,
    PowerCapabilityDelta, PowerStatusDelta, Request, SignalEventsDrain,
};
use rc_appcore::daemon_ipc;
use rc_client_core::app_prefs::ConnectionMode;
use rc_client_core::platform::PowerActionKind;
use rc_client_core::signal_client::{ConnectGrant, PowerActionAckResult};
use rc_client_core::ui_error::UiError;

use crate::biz::daemon_auth;

/// 后台状态同步周期（500ms，对齐方案 §4.5.2）。
const SYNC_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// 短控制/快照查询超时。
const SHORT_IPC_TIMEOUT_MS: u32 = 1_500;
/// `RequestConnect` 客户端上限（对齐服务端 10s 上限 + 2s IPC 余量）。
const REQUEST_CONNECT_IPC_TIMEOUT_MS: u32 = 12_000;
/// 代理侧单次 `RequestConnect` 封顶超时（毫秒）。
const REQUEST_CONNECT_SERVER_MAX_MS: u64 = 10_000;
/// 本地增量事件缓存上限（供 `install_devices(base_events_seq)` 叠加最新信令变化）。
const MAX_CACHED_DELTAS: usize = 256;

/// `rc-ui` 持有的后台代理状态镜像（代理模式下唯一状态源）。
#[derive(Debug, Default)]
pub struct AgentProxyView {
    /// 最近一次从后台代理拉取的精简快照。
    pub snapshot: AgentSnapshot,
    /// 是否已完成 `open_main()` 首帧同步快照。
    pub initial_synced: bool,
    /// 基线 `kick_seq`（高于此值触发本机被踢登出）。
    pub baseline_kick_seq: u64,
    /// 基线 `auth_relogin_seq`（高于此值触发便携态重登）。
    pub baseline_auth_relogin_seq: u64,
    /// 上一次观测到的被控会话活跃态（初值 `false`，确保首帧即触发 `on_host_assist_active`）。
    pub prev_session_active: bool,
    /// 当前信令连接代际（断连/重连递增，触发清空增量缓存）。
    pub signal_epoch: u64,
    /// 同信令代际内已应用的最大 `signal_revision`（防止滞留旧快照倒退信令状态）。
    pub last_signal_revision: Option<u64>,
    /// 已消费的最新增量事件序号。
    pub events_seq: u64,
    /// 近期设备在线态增量（用于 REST 返回后只叠加 `seq > base_events_seq`）。
    pub recent_device_deltas: VecDeque<DeviceStatusDelta>,
    /// 近期同账号设备被控名单增量。
    pub recent_control_deltas: VecDeque<ControlStateDelta>,
    /// 近期同账号设备 WoL 能力增量。
    pub recent_wol_deltas: VecDeque<agent_ipc::WolStatusDelta>,
    /// 后台信令最新全量 WoL 能力快照。
    pub wol_capable_snapshot: std::collections::HashMap<String, bool>,
    /// 近期同账号设备远程电源能力增量。
    pub recent_power_deltas: VecDeque<PowerCapabilityDelta>,
    /// 后台信令最新全量远程电源能力快照。
    pub power_capable_snapshot: std::collections::HashMap<String, bool>,
    /// 近期远程电源指令后续状态增量。
    pub recent_power_status_deltas: VecDeque<PowerStatusDelta>,
    /// 连续 `AgentIpcError::NotFound` 拍数（`ProxyQuitWatchdog` 用）。
    pub consecutive_not_found: u32,
    /// 当前在途的代理出站建连请求 ID（供 `CancelConnect` 定向打断）。
    pub active_connect_request_id: Option<u64>,
    /// 单调递增建连请求 ID 分配器。
    pub next_connect_request_id: u64,
}

impl AgentProxyView {
    /// 分配下一个非零建连请求 ID 并登记为当前在途请求。
    pub fn allocate_connect_request_id(&mut self) -> u64 {
        self.next_connect_request_id = self.next_connect_request_id.wrapping_add(1).max(1);
        let id = self.next_connect_request_id;
        self.active_connect_request_id = Some(id);
        id
    }

    /// 记录一批增量事件（信令代际变化或序号回绕时先清空旧缓冲，防代理重启残留旧 seq）。
    pub fn record_drain(&mut self, drain: &SignalEventsDrain) {
        if drain.signal_epoch != self.signal_epoch || drain.latest_seq < self.events_seq {
            self.signal_epoch = drain.signal_epoch;
            self.recent_device_deltas.clear();
            self.recent_control_deltas.clear();
            self.recent_wol_deltas.clear();
            self.wol_capable_snapshot.clear();
            self.recent_power_deltas.clear();
            self.power_capable_snapshot.clear();
            self.recent_power_status_deltas.clear();
        }
        self.events_seq = drain.latest_seq;
        for item in &drain.device_deltas {
            if self.recent_device_deltas.len() >= MAX_CACHED_DELTAS {
                self.recent_device_deltas.pop_front();
            }
            self.recent_device_deltas.push_back(item.clone());
        }
        for item in &drain.control_state_deltas {
            if self.recent_control_deltas.len() >= MAX_CACHED_DELTAS {
                self.recent_control_deltas.pop_front();
            }
            self.recent_control_deltas.push_back(item.clone());
        }
        for item in &drain.wol_deltas {
            if self.recent_wol_deltas.len() >= MAX_CACHED_DELTAS {
                self.recent_wol_deltas.pop_front();
            }
            self.recent_wol_deltas.push_back(item.clone());
        }
        if !drain.wol_capable_snapshot.is_empty() {
            self.wol_capable_snapshot = drain.wol_capable_snapshot.clone();
        } else {
            for item in &drain.wol_deltas {
                self.wol_capable_snapshot
                    .insert(item.device_id.clone(), item.wol_capable);
            }
        }
        for item in &drain.power_deltas {
            if self.recent_power_deltas.len() >= MAX_CACHED_DELTAS {
                self.recent_power_deltas.pop_front();
            }
            self.recent_power_deltas.push_back(item.clone());
        }
        if !drain.power_capable_snapshot.is_empty() {
            self.power_capable_snapshot = drain.power_capable_snapshot.clone();
        } else {
            for item in &drain.power_deltas {
                self.power_capable_snapshot
                    .insert(item.device_id.clone(), item.power_control_capable);
            }
        }
        for item in &drain.power_status_deltas {
            if self.recent_power_status_deltas.len() >= MAX_CACHED_DELTAS {
                self.recent_power_status_deltas.pop_front();
            }
            self.recent_power_status_deltas.push_back(item.clone());
        }
    }

    /// 取出 `seq > base_events_seq` 的设备在线态与被控名单增量（用于 REST 回包后增量叠加）。
    pub fn deltas_after(
        &self,
        base_events_seq: u64,
    ) -> (Vec<DeviceStatusDelta>, Vec<ControlStateDelta>) {
        let dev = self
            .recent_device_deltas
            .iter()
            .filter(|d| d.seq > base_events_seq)
            .cloned()
            .collect();
        let ctrl = self
            .recent_control_deltas
            .iter()
            .filter(|c| c.seq > base_events_seq)
            .cloned()
            .collect();
        (dev, ctrl)
    }

    /// 取出 `seq > base_events_seq` 的设备 WoL 能力增量。
    pub fn wol_deltas_after(&self, base_events_seq: u64) -> Vec<agent_ipc::WolStatusDelta> {
        self.recent_wol_deltas
            .iter()
            .filter(|w| w.seq > base_events_seq)
            .cloned()
            .collect()
    }

    /// 取出 `seq > base_events_seq` 的设备远程电源能力增量。
    pub fn power_deltas_after(&self, base_events_seq: u64) -> Vec<PowerCapabilityDelta> {
        self.recent_power_deltas
            .iter()
            .filter(|p| p.seq > base_events_seq)
            .cloned()
            .collect()
    }

    /// 登录页重置代理状态镜像（保留单调 ID 分配器）。
    pub fn reset_for_logout(&mut self) {
        self.initial_synced = false;
        self.prev_session_active = false;
        self.last_signal_revision = None;
        self.consecutive_not_found = 0;
        self.active_connect_request_id = None;
        self.recent_device_deltas.clear();
        self.recent_control_deltas.clear();
        self.recent_wol_deltas.clear();
        self.wol_capable_snapshot.clear();
        self.recent_power_deltas.clear();
        self.power_capable_snapshot.clear();
        self.recent_power_status_deltas.clear();
    }
}

/// 后台 `rc-ui-agent-sync` 线程投递给 UI 线程的同步消息。
#[derive(Debug, Clone)]
pub enum AgentSyncUpdate {
    /// 成功拉取到最新精简快照（及可选增量事件）。
    Synced {
        snapshot: Box<AgentSnapshot>,
        drain: Option<Box<SignalEventsDrain>>,
    },
    /// 管道明确返回 [`AgentIpcError::NotFound`]（仅此分支触发离线/退出看门狗）。
    AgentNotFound {
        /// 守护服务是否处于 `standdown`（用户主动整体退出态）。
        daemon_standdown: bool,
    },
}

/// `rc-ui-agent-sync` 后台同步线程句柄（500ms 可瞬时中断，非阻塞停机）。
pub struct AgentSyncHandle {
    stopped: Arc<AtomicBool>,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    join: Option<JoinHandle<()>>,
}

impl AgentSyncHandle {
    /// 启动后台同步线程；`initial_events_seq` / `initial_signal_epoch` 来自 `open_main` 同步首帧。
    pub fn spawn(
        initial_events_seq: u64,
        initial_signal_epoch: u64,
        handoff_paused: Arc<AtomicBool>,
        on_update: impl Fn(AgentSyncUpdate) + Send + 'static,
    ) -> Self {
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_bg = Arc::clone(&stopped);
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let signal_bg = Arc::clone(&stop_signal);
        let join = thread::Builder::new()
            .name("rc-ui-agent-sync".to_string())
            .spawn(move || {
                let mut last_events_seq = initial_events_seq;
                let mut last_signal_epoch = initial_signal_epoch;
                let mut need_initial_drain = initial_signal_epoch == 0;
                let mut prev_signal_online = false;
                let mut poll_count: u64 = 0;

                loop {
                    {
                        let (lock, cvar) = &*signal_bg;
                        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        if *guard || stopped_bg.load(Ordering::Acquire) {
                            break;
                        }
                        let (guard, _) = cvar
                            .wait_timeout(guard, SYNC_POLL_INTERVAL)
                            .unwrap_or_else(|e| e.into_inner());
                        if *guard || stopped_bg.load(Ordering::Acquire) {
                            break;
                        }
                    }

                    if handoff_paused.load(Ordering::Acquire) {
                        continue;
                    }
                    poll_count = poll_count.wrapping_add(1);

                    match agent_ipc::call_typed(&Request::Snapshot, SHORT_IPC_TIMEOUT_MS) {
                        Ok(resp) if resp.ok => {
                            if stopped_bg.load(Ordering::Acquire) {
                                break;
                            }
                            let Ok(snapshot) = parse_snapshot_response(resp) else {
                                tracing::debug!("[agent-sync] 快照响应解析失败");
                                continue;
                            };
                            let reconnected = snapshot.signal_online && !prev_signal_online;
                            prev_signal_online = snapshot.signal_online;
                            // 每 2 拍（~1s）同步一次 DrainSignalEvents，确保 LAN 发现变化与 signal_epoch 重置及时送达
                            let should_drain = need_initial_drain
                                || snapshot.events_seq != last_events_seq
                                || reconnected
                                || poll_count.is_multiple_of(2);
                            let drain = if should_drain {
                                let since = if snapshot.events_seq < last_events_seq {
                                    0
                                } else {
                                    last_events_seq
                                };
                                match agent_ipc::call_typed(
                                    &Request::DrainSignalEvents { since_seq: since },
                                    SHORT_IPC_TIMEOUT_MS,
                                ) {
                                    Ok(dresp) if dresp.ok => {
                                        let mut parsed = parse_drain_response(dresp).ok();
                                        // 若信令代际发生变化且本次用了非零游标，补拉一次全量避免漏掉新代际 1..since 事件
                                        if let Some(ref d) = parsed {
                                            if since > 0 && d.signal_epoch != last_signal_epoch {
                                                if let Ok(full_resp) = agent_ipc::call_typed(
                                                    &Request::DrainSignalEvents { since_seq: 0 },
                                                    SHORT_IPC_TIMEOUT_MS,
                                                ) {
                                                    if full_resp.ok {
                                                        if let Ok(full_d) =
                                                            parse_drain_response(full_resp)
                                                        {
                                                            parsed = Some(full_d);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        if let Some(ref d) = parsed {
                                            last_events_seq = d.latest_seq;
                                            last_signal_epoch = d.signal_epoch;
                                            need_initial_drain = false;
                                        }
                                        parsed
                                    }
                                    Ok(_) | Err(_) => None,
                                }
                            } else {
                                None
                            };
                            if stopped_bg.load(Ordering::Acquire) {
                                break;
                            }
                            on_update(AgentSyncUpdate::Synced {
                                snapshot: Box::new(snapshot),
                                drain: drain.map(Box::new),
                            });
                        }
                        Ok(resp) => {
                            tracing::debug!("[agent-sync] 快照返回非 ok：{:?}", resp.error);
                        }
                        Err(AgentIpcError::NotFound) => {
                            if stopped_bg.load(Ordering::Acquire) {
                                break;
                            }
                            let daemon_standdown = if daemon_auth::is_standard_user_config_dir() {
                                daemon_ipc::status_info().ok().is_some_and(|s| s.standdown)
                            } else {
                                false
                            };
                            if stopped_bg.load(Ordering::Acquire) {
                                break;
                            }
                            on_update(AgentSyncUpdate::AgentNotFound { daemon_standdown });
                        }
                        Err(
                            AgentIpcError::TimedOut(msg)
                            | AgentIpcError::Io(msg)
                            | AgentIpcError::Protocol(msg),
                        ) => {
                            // 绝不因瞬态 IO/超时判定离线或回退独立模式
                            tracing::debug!("[agent-sync] 快照瞬态失败（继续保持代理态）：{msg}");
                        }
                    }
                }
            })
            .ok();
        Self {
            stopped,
            stop_signal,
            join,
        }
    }

    /// 立即置位停止标志并唤醒同步线程；绝不在 UI 线程同步 `join()` 阻塞在途管道往返。
    pub fn stop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        let (lock, cvar) = &*self.stop_signal;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cvar.notify_all();
        let _ = self.join.take();
    }
}

impl Drop for AgentSyncHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 解析扁平化在 `Response.data` 中的 [`AgentSnapshot`]（与 `rc-host-win/src/ipc_server.rs` 一致）。
pub(crate) fn parse_snapshot_response(resp: agent_ipc::Response) -> Result<AgentSnapshot, String> {
    serde_json::from_value(serde_json::Value::Object(resp.data))
        .map_err(|e| format!("解析后台快照失败：{e}"))
}

/// 解析扁平化在 `Response.data` 中的 [`SignalEventsDrain`]（与 `rc-host-win/src/ipc_server.rs` 一致）。
pub(crate) fn parse_drain_response(resp: agent_ipc::Response) -> Result<SignalEventsDrain, String> {
    serde_json::from_value(serde_json::Value::Object(resp.data))
        .map_err(|e| format!("解析后台增量事件失败：{e}"))
}

/// `open_main()` 同步首帧拉取：取一次精简快照与初始 `DrainSignalEvents`，消除 500ms 逃逸窗。
pub fn fetch_initial_snapshot() -> Option<(AgentSnapshot, Option<SignalEventsDrain>)> {
    let resp = agent_ipc::call_typed(&Request::Snapshot, SHORT_IPC_TIMEOUT_MS).ok()?;
    if !resp.ok {
        return None;
    }
    let snapshot = parse_snapshot_response(resp).ok()?;
    let drain = agent_ipc::call_typed(
        &Request::DrainSignalEvents { since_seq: 0 },
        SHORT_IPC_TIMEOUT_MS,
    )
    .ok()
    .filter(|r| r.ok)
    .and_then(|r| parse_drain_response(r).ok());
    Some((snapshot, drain))
}

/// 在工作线程中通过代理查询目标设备码的局域网直连候选地址。
pub fn proxy_lookup_lan_addrs(device_id: &str) -> Vec<SocketAddr> {
    let Ok(resp) = agent_ipc::call_typed(
        &Request::LookupLanAddrs {
            device_id: device_id.to_string(),
        },
        SHORT_IPC_TIMEOUT_MS,
    ) else {
        return Vec::new();
    };
    if !resp.ok {
        return Vec::new();
    }
    resp.get::<Vec<String>>("addrs")
        .unwrap_or_default()
        .into_iter()
        .filter_map(|s| s.parse::<SocketAddr>().ok())
        .collect()
}

/// 将 `ConnectionMode` 编码为 `agent_ipc::Request::RequestConnect` 协议串。
pub fn connection_mode_wire(mode: ConnectionMode) -> &'static str {
    match mode {
        ConnectionMode::Auto => "auto",
        ConnectionMode::P2pOnly => "p2p_only",
        ConnectionMode::TcpRelay => "tcp_relay",
    }
}

/// 经后台代理发起出站建连换取 [`ConnectGrant`]（还原 `local_udp_outbound_interface`）。
///
/// 若在等待返回期间 `cancel` 被置位，立即补发 `SendConnectCancel` 并返回取消错误。
pub fn proxy_request_connect(
    request_id: u64,
    target_id: &str,
    timeout: Duration,
    takeover: bool,
    connection_mode: ConnectionMode,
    cancel: &AtomicBool,
) -> Result<ConnectGrant, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("已取消连接".to_string());
    }
    let timeout_ms = (timeout.as_millis() as u64).clamp(1_000, REQUEST_CONNECT_SERVER_MAX_MS);
    let resp = agent_ipc::call_typed(
        &Request::RequestConnect {
            request_id,
            target_id: target_id.to_string(),
            timeout_ms,
            takeover,
            connection_mode: connection_mode_wire(connection_mode).to_string(),
        },
        REQUEST_CONNECT_IPC_TIMEOUT_MS,
    )
    .map_err(|err| format!("向后台代理发起连接请求失败：{err}"))?;

    if !resp.ok {
        return Err(resp
            .error
            .unwrap_or_else(|| "后台代理拒绝连接请求".to_string()));
    }
    let reply = resp
        .get::<ConnectGrantReply>("reply")
        .ok_or_else(|| "后台代理返回的连接授权格式异常".to_string())?;
    let grant = reply.into_grant();

    if cancel.load(Ordering::Relaxed) {
        let session_id = grant.session_id.clone();
        let target = target_id.to_string();
        let _ = agent_ipc::call_typed(
            &Request::SendConnectCancel {
                session_id,
                target_id: target,
            },
            SHORT_IPC_TIMEOUT_MS,
        );
        return Err("已取消连接".to_string());
    }
    Ok(grant)
}

/// 异步通知后台代理取消指定在途建连请求（不阻塞 UI 线程）。
pub fn proxy_cancel_connect_async(request_id: u64) {
    let _ = thread::Builder::new()
        .name("rc-ui-cancel-connect".to_string())
        .spawn(move || {
            let _ = agent_ipc::call_typed(&Request::CancelConnect { request_id }, 1_000);
        });
}

/// 异步通知后台代理从磁盘热重载日志开关、级别与保留天数（绝不阻塞 Win32 UI 线程）。
pub fn proxy_reload_log_config_async() {
    let _ = thread::Builder::new()
        .name("rc-ui-reload-log".to_string())
        .spawn(|| {
            let _ = agent_ipc::call_typed(&Request::ReloadLogConfig, SHORT_IPC_TIMEOUT_MS);
        });
}

/// 经后台代理发送 WoL 远程唤醒请求（阻塞，须在工作线程调用）。
pub fn proxy_request_wol(target_id: &str, timeout: Duration) -> Result<String, String> {
    let timeout_ms = (timeout.as_millis() as u64).clamp(1_000, 15_000);
    let resp = agent_ipc::call_typed(
        &Request::RequestWol {
            target_id: target_id.to_string(),
            timeout_ms,
        },
        (timeout_ms as u32).saturating_add(2_000),
    )
    .map_err(|e| format!("向后台代理发送唤醒请求失败：{e}"))?;
    if !resp.ok {
        return Err(resp.error.unwrap_or_else(|| "发送唤醒请求失败".to_string()));
    }
    let method = resp.get::<String>("method").unwrap_or_default();
    Ok(rc_appcore::signal_runtime::wol_success_text(&method))
}

/// 经后台代理发送远程重启 / 关机指令（阻塞，须在工作线程调用）。
#[allow(clippy::result_large_err)]
pub fn proxy_request_power_action(
    target_id: &str,
    action: PowerActionKind,
    delay_secs: u16,
    force: bool,
    timeout: Duration,
) -> Result<PowerActionAckResult, UiError> {
    let platform = rc_client_core::ui_error::current_platform();
    let timeout_ms = (timeout.as_millis() as u64).clamp(1_000, 20_000);
    let resp = agent_ipc::call_typed(
        &Request::RequestPowerAction {
            target_id: target_id.to_string(),
            action: action.as_str().to_string(),
            delay_secs,
            force,
            timeout_ms,
        },
        (timeout_ms as u32).saturating_add(2_000),
    )
    .map_err(|e| {
        rc_client_core::ui_error::resolve_ui_error(
            rc_client_core::ui_error::codes::NETWORK_UNREACHABLE,
            platform,
            &[],
            None,
            Some(format!("向后台代理发送远程电源指令失败：{e}")),
        )
    })?;
    if !resp.ok {
        return Err(rc_client_core::ui_error::resolve_ui_error(
            rc_client_core::ui_error::codes::POWER_FAILED,
            platform,
            &[],
            None,
            resp.error,
        ));
    }
    if let Some(ui_err) = resp.get::<UiError>("ui_error") {
        return Err(ui_err);
    }
    resp.get::<PowerActionAckResult>("ack").ok_or_else(|| {
        rc_client_core::ui_error::resolve_ui_error(
            rc_client_core::ui_error::codes::POWER_FAILED,
            platform,
            &[],
            None,
            Some("后台代理返回的电源响应格式异常".to_string()),
        )
    })
}

/// 经后台代理取消在途远程重启 / 关机指令（阻塞，须在工作线程调用）。
pub fn proxy_cancel_power_action(target_id: &str, request_id: &str) -> Result<(), String> {
    let resp = agent_ipc::call_typed(
        &Request::CancelPowerAction {
            request_id: request_id.to_string(),
            target_id: target_id.to_string(),
        },
        5_000,
    )
    .map_err(|e| format!("向后台代理发送取消电源指令失败：{e}"))?;
    if resp.ok {
        Ok(())
    } else {
        Err(resp
            .error
            .unwrap_or_else(|| "取消远程电源指令失败".to_string()))
    }
}

/// 经后台代理强制断开同账号其他设备的活跃控制端（阻塞，须在工作线程调用）。
pub fn proxy_force_disconnect_remote(
    target_id: &str,
    controller_device_id: Option<&str>,
    session_id: Option<&str>,
) -> Result<(), String> {
    let resp = agent_ipc::call_typed(
        &Request::ForceDisconnectRemote {
            target_id: target_id.to_string(),
            controller_device_id: controller_device_id.map(str::to_string),
            session_id: session_id.map(str::to_string),
        },
        5_000,
    )
    .map_err(|e| format!("向后台代理发送断开指令失败：{e}"))?;
    if resp.ok {
        Ok(())
    } else {
        Err(resp.error.unwrap_or_else(|| "断开远端控制失败".to_string()))
    }
}

/// 经后台代理断开控制本机的指定或全部控制端（阻塞，须在工作线程调用）。
pub fn proxy_disconnect_local_controllers(session_id: Option<&str>) -> Result<(), String> {
    let resp = agent_ipc::call_typed(
        &Request::DisconnectControllers {
            session_id: session_id.map(str::to_string),
        },
        SHORT_IPC_TIMEOUT_MS,
    )
    .map_err(|e| format!("断开本机被控会话失败：{e}"))?;
    if resp.ok {
        Ok(())
    } else {
        Err(resp
            .error
            .unwrap_or_else(|| "断开本机被控会话失败".to_string()))
    }
}

/// 经后台代理立即刷新 8 位临时验证码（阻塞，须在工作线程调用）。
pub fn proxy_rotate_temp_code() -> Result<String, String> {
    let resp = agent_ipc::call_typed(&Request::RotateTempCode, SHORT_IPC_TIMEOUT_MS)
        .map_err(|e| format!("刷新临时验证码失败：{e}"))?;
    if !resp.ok {
        return Err(resp
            .error
            .unwrap_or_else(|| "刷新临时验证码失败".to_string()));
    }
    Ok(resp.get::<String>("temp_code").unwrap_or_default())
}

/// 通知后台代理同步认证/证书/服务器变化（同步阻塞，供工作线程调用）。
pub fn proxy_reload_auth_and_certs(logout: bool) {
    let _ = agent_ipc::call_typed(
        &Request::ReloadAuthAndCerts { logout },
        SHORT_IPC_TIMEOUT_MS,
    );
}

/// 异步通知后台代理切换 `host_enabled` 开关（供 UI 线程调用）。
pub fn proxy_set_host_enabled_async(enabled: bool) {
    let _ = thread::Builder::new()
        .name("rc-ui-set-host-enabled".to_string())
        .spawn(move || {
            let _ =
                agent_ipc::call_typed(&Request::SetHostEnabled { enabled }, SHORT_IPC_TIMEOUT_MS);
        });
}

/// 通知后台代理在自更新重启前向在途被控会话发送 `ByeReason::SessionSwitching`（阻塞，供工作线程调用）。
pub fn proxy_prepare_update_restart() {
    let _ = agent_ipc::call_typed(&Request::PrepareUpdateRestart, SHORT_IPC_TIMEOUT_MS);
}

#[cfg(test)]
#[path = "agent_proxy_tests.rs"]
mod tests;
