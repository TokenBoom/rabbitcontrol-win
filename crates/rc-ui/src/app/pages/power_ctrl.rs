//! 远程电源指令（重启 / 关机）控制端流程、WoL 可达性判定与独立模式被控协调器（零 `unsafe`）。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rc_appcore::signal_runtime::POWER_ACTION_TIMEOUT;
use rc_client_core::auth_client::MyDeviceInfo;
use rc_client_core::platform::{PowerActionCapability, PowerActionKind};
use rc_client_core::power_coordinator::{
    CoordinatorEffect, HostPowerCoordinator, HostPowerPhase, HostPowerPolicyContext,
    IncomingPowerRequest,
};
use rc_client_core::signal_client::{
    PowerActionAckResult, PowerActionCancelEvent, PowerActionEvent, PowerActionStatusEvent,
};
use rc_client_core::ui_error::UiError;
use rc_session::proto::ByeReason;
use windows::core::{Result, HSTRING};
use windows::UI::Xaml::Controls::ContentControl;

use super::super::{actions::*, App};
use super::chrome::Modal;
use crate::biz::agent_proxy;

/// 远程电源指令操作名中文文案。
pub(crate) fn power_action_label(action: PowerActionKind) -> &'static str {
    match action {
        PowerActionKind::Reboot => "重启",
        PowerActionKind::Shutdown => "关机",
    }
}

/// 服务端 `wol_reachability_reason` 映射面向用户的可读中文说明（覆盖正向路径与拒判原因）。
pub(crate) fn wol_reason_text(reason: &str) -> &'static str {
    match reason.trim() {
        "self_lan" => "将由本机在同局域网直接发送魔术包唤醒",
        "lan_peer" => "将通过同局域网在线设备转发魔术包唤醒",
        "server" => "将通过服务器发送魔术包唤醒",
        "wol_disabled" => "对方未开启远程唤醒或未上报网卡地址",
        "device_disabled" => "该设备已被禁用，无法远程唤醒",
        "no_relay_peer" | "no_same_lan_peer" => "同一局域网内暂无可协助唤醒的在线设备",
        "online" | "already_online" => "设备当前在线，无需远程开机",
        _ => "当前网络环境下无法远程唤醒此设备",
    }
}

/// 判定目标设备当前是否可发起远程唤醒（WoL）及对应悬停提示。
///
/// 规则严格遵循 Plan R1.3 / R4.2：
/// - 在线设备禁用远程开机；
/// - 服务端权威 `wol_reachable == Some(bool)` 优先级最高，绝不用本地 `/24` 覆盖 `Some(false)`；
/// - 仅当旧版服务端未下发 `wol_reachable`（即 `None`）时，才按 `last_lan_addrs` 与本机私有 IPv4 做本地 `/24` 回退提示。
pub(crate) fn wol_reachability_for_device(
    device: &MyDeviceInfo,
    online: bool,
    active_on_device: bool,
    local_addrs: &[String],
) -> (bool, Option<&'static str>) {
    if online || active_on_device {
        return (false, Some("设备当前在线，无需远程开机"));
    }
    if !device.wol_capable {
        return (false, Some("对方未开启远程唤醒或未上报网卡地址"));
    }
    match device.wol_reachable {
        Some(true) => {
            let hint = match device.wol_reachability_reason.trim() {
                "self_lan" | "lan_peer" | "server" => {
                    wol_reason_text(&device.wol_reachability_reason)
                }
                _ => "可远程开机（同局域网唤醒可用）",
            };
            (true, Some(hint))
        }
        Some(false) => (
            false,
            Some(wol_reason_text(&device.wol_reachability_reason)),
        ),
        None => {
            if !device.last_lan_addrs.is_empty() && !local_addrs.is_empty() {
                // 先确认对端上报了有效私网 IPv4（区分“未上报私网地址”与“跨 `/24` 不相交”）。
                if !rc_client_core::wol::extract_private_ipv4_ips(&device.last_lan_addrs).is_empty()
                    && !rc_client_core::wol::is_same_lan_subnet(local_addrs, &device.last_lan_addrs)
                {
                    return (
                        false,
                        Some("目标设备与本机不在同一局域网段，且未发现中继设备"),
                    );
                }
            }
            (true, Some("可尝试远程开机"))
        }
    }
}

/// 判定目标设备当前是否可发送远程重启 / 关机指令及对应悬停提示。
pub(crate) fn power_ready_for_device(
    device: &MyDeviceInfo,
    online: bool,
    is_local: bool,
) -> (bool, Option<&'static str>) {
    if is_local {
        return (false, Some("不支持向当前本机发送远程重启或关机指令"));
    }
    if !online {
        return (false, Some("设备当前离线，无法发送远程重启或关机指令"));
    }
    if !device.allow_remote_control {
        return (false, Some("对方已关闭允许远程控制"));
    }
    if !device.power_control_capable {
        return (false, Some("对方未启用远程重启/关机或系统权限未就绪"));
    }
    (true, Some("向该设备发送远程重启或关机指令"))
}

/// 采集本机所有私有 RFC 1918 IPv4 地址字符串（供旧版服务端 `wol_reachable == None` 兜底判定）。
pub(crate) fn local_private_ipv4_addrs() -> Vec<String> {
    rc_client_core::net_iface::discover_interfaces()
        .interfaces
        .into_iter()
        .flat_map(|iface| iface.ipv4s)
        .filter(|ip| ip.is_private())
        .map(|ip| ip.to_string())
        .collect()
}

/// 二次确认弹窗草稿。
#[derive(Debug, Clone)]
pub(crate) struct PowerConfirmDraft {
    pub target_id: String,
    pub device_name: String,
    pub action: PowerActionKind,
}

/// 控制端顶部倒计时横幅跟踪态。
#[derive(Debug, Clone)]
pub(crate) struct ActivePowerCountdown {
    pub request_id: String,
    pub target_id: String,
    pub device_name: String,
    pub action: PowerActionKind,
    pub deadline: Instant,
    pub last_shown_secs: u16,
    pub cancelling: bool,
}

pub(crate) type StandalonePowerOutcomeQueue =
    Arc<Mutex<VecDeque<(String, std::result::Result<(), String>)>>>;

/// `App` 持有的远程电源控制与独立模式被控协调状态。
#[derive(Default)]
pub(crate) struct PowerCtrlState {
    pub confirm_draft: Option<PowerConfirmDraft>,
    pub inflight: bool,
    pub countdown: Option<ActivePowerCountdown>,
    pub standalone_coordinator: HostPowerCoordinator,
    pub standalone_exec_outcomes: StandalonePowerOutcomeQueue,
    pub standalone_prompt_request_id: Option<String>,
}

impl App {
    /// 打开控制端远程重启 / 关机二次确认弹窗。
    pub(crate) fn open_power_confirm(
        &mut self,
        target_id: &str,
        action: PowerActionKind,
    ) -> Result<()> {
        if self.power_ctrl.inflight {
            return self.show_toast("已有远程电源指令正在发送，请稍候");
        }
        let Some(device) = self
            .devices
            .iter()
            .find(|d| d.device_id == target_id)
            .cloned()
        else {
            return Ok(());
        };
        let is_local = self.auth.server_config().cached_device_id.as_deref() == Some(target_id);
        let online = self
            .online_override
            .get(target_id)
            .copied()
            .unwrap_or(device.online);
        let (ready, hint) = power_ready_for_device(&device, online, is_local);
        if !ready {
            return self.show_toast(hint.unwrap_or("当前设备不支持远程电源操作"));
        }
        let device_name = self.device_name_of(&device);
        let action_zh = power_action_label(action);
        self.power_ctrl.confirm_draft = Some(PowerConfirmDraft {
            target_id: target_id.to_string(),
            device_name: device_name.clone(),
            action,
        });
        self.label(
            "PowerConfirmMessage",
            &format!("确定要远程{action_zh}「{device_name}」吗？"),
        )?;
        self.label(
            "PowerConfirmHint",
            if action == PowerActionKind::Shutdown {
                "关机后如目标设备开启了同局域网远程唤醒（WoL），可尝试重新开机；若目标桌面处于活跃状态，将按对方设置弹出可取消倒计时。"
            } else {
                "重启期间当前远程连接将暂时中断，若目标已启用后台服务，重启完成后将自动恢复在线；若目标桌面处于活跃状态，将按对方设置弹出可取消倒计时。"
            },
        )?;
        if let Some(btn) = self.find_opt::<ContentControl>("PowerConfirmSubmitBtn") {
            let _ = btn.SetContent(&windows::Foundation::PropertyValue::CreateString(
                HSTRING::from(format!("确认{action_zh}")),
            )?);
        }
        self.open_modal(Modal::PowerConfirm, &format!("远程{action_zh}"))
    }

    /// 二次确认弹窗点击「确认」后在后台线程发送 `power_action_request`。
    pub(crate) fn on_power_confirm_submit(&mut self) -> Result<()> {
        let Some(draft) = self.power_ctrl.confirm_draft.take() else {
            return self.close_modal();
        };
        self.close_modal()?;
        if self.power_ctrl.inflight {
            return self.show_toast("已有远程电源指令正在发送，请稍候");
        }
        self.power_ctrl.inflight = true;
        let action_zh = power_action_label(draft.action);
        self.show_toast(&format!(
            "正在向「{}」发送远程{action_zh}指令…",
            draft.device_name
        ))?;

        let proxy_mode = self.proxy_mode;
        let runtime = Arc::clone(&self.runtime);
        let events = self.sender();
        let target_id = draft.target_id;
        let device_name = draft.device_name;
        let action = draft.action;
        thread::spawn(move || {
            let result = if proxy_mode {
                agent_proxy::proxy_request_power_action(
                    &target_id,
                    action,
                    0,
                    false,
                    POWER_ACTION_TIMEOUT,
                )
            } else {
                runtime.request_power_action(&target_id, action, 0, false, POWER_ACTION_TIMEOUT)
            };
            events.send(Event::PowerActionFinished {
                target_id,
                device_name,
                action,
                result: result.map_err(Box::new),
            });
        });
        Ok(())
    }

    /// 消费 `power_action_request` 异步回执。
    pub(crate) fn on_power_action_finished(
        &mut self,
        target_id: String,
        device_name: String,
        action: PowerActionKind,
        result: std::result::Result<PowerActionAckResult, Box<UiError>>,
    ) -> Result<()> {
        self.power_ctrl.inflight = false;
        let action_zh = power_action_label(action);
        match result {
            Ok(ack) if ack.ok => {
                if ack.status == "scheduled" && ack.effective_delay_secs > 0 {
                    let delay = ack.effective_delay_secs;
                    self.power_ctrl.countdown = Some(ActivePowerCountdown {
                        request_id: ack.request_id,
                        target_id,
                        device_name: device_name.clone(),
                        action,
                        deadline: Instant::now() + Duration::from_secs(u64::from(delay)),
                        last_shown_secs: delay,
                        cancelling: false,
                    });
                    self.render_power_countdown_banner()?;
                    self.show_toast(&format!(
                        "「{device_name}」将在 {delay} 秒后执行{action_zh}（可随时取消）"
                    ))
                } else {
                    self.clear_power_countdown_banner()?;
                    let msg = if !ack.message.trim().is_empty() {
                        format!("{device_name}：{}", ack.message.trim())
                    } else {
                        format!("「{device_name}」正在执行远程{action_zh}")
                    };
                    self.show_toast(&msg)
                }
            }
            Ok(ack) => {
                if let Some(ref ui_err) = ack.ui_error {
                    self.show_ui_error(ui_err, "DevicesStatus")
                } else {
                    let msg = if !ack.message.trim().is_empty() {
                        ack.message
                    } else {
                        format!("远程{action_zh}被目标设备拒绝")
                    };
                    self.show_toast(&format!("{device_name}：{msg}"))
                }
            }
            Err(ui_err) => self.show_ui_error(&ui_err, "DevicesStatus"),
        }
    }

    /// 控制端点击顶部倒计时横幅「取消执行」。
    pub(crate) fn on_power_countdown_cancel(&mut self) -> Result<()> {
        let Some(active) = self.power_ctrl.countdown.as_mut() else {
            return Ok(());
        };
        if active.cancelling {
            return Ok(());
        }
        active.cancelling = true;
        let request_id = active.request_id.clone();
        let target_id = active.target_id.clone();
        self.set_enabled("PowerCountdownCancelBtn", false)?;
        let proxy_mode = self.proxy_mode;
        let runtime = Arc::clone(&self.runtime);
        let events = self.sender();
        thread::spawn(move || {
            let result = if proxy_mode {
                agent_proxy::proxy_cancel_power_action(&target_id, &request_id)
            } else {
                runtime.cancel_power_action(&target_id, &request_id)
            };
            events.send(Event::PowerCancelFinished { request_id, result });
        });
        Ok(())
    }

    /// 消费控制端取消请求的发送结果。
    pub(crate) fn on_power_cancel_finished(
        &mut self,
        request_id: String,
        result: std::result::Result<(), String>,
    ) -> Result<()> {
        match result {
            Ok(()) => self.show_toast("已向目标设备发送取消指令，等待确认…"),
            Err(err) => {
                if let Some(active) = self.power_ctrl.countdown.as_mut() {
                    if active.request_id == request_id {
                        active.cancelling = false;
                        let _ = self.set_enabled("PowerCountdownCancelBtn", true);
                    }
                }
                self.show_toast(&format!("发送取消指令失败：{err}"))
            }
        }
    }

    /// 消费服务端转发的 `power_action_status` 终态事件（代理与独立模式共用）。
    pub(crate) fn on_power_status_event(&mut self, ev: PowerActionStatusEvent) -> Result<()> {
        let matched = self
            .power_ctrl
            .countdown
            .as_ref()
            .is_some_and(|c| c.request_id == ev.request_id);
        let device_name = self
            .power_ctrl
            .countdown
            .as_ref()
            .filter(|c| c.request_id == ev.request_id)
            .map(|c| c.device_name.clone())
            .or_else(|| {
                self.devices
                    .iter()
                    .find(|d| d.device_id == ev.target_device_id)
                    .map(|d| self.device_name_of(d))
            })
            .unwrap_or_else(|| ev.target_device_id.clone());

        if matched {
            self.clear_power_countdown_banner()?;
        }

        match ev.status.as_str() {
            "executing" => {
                let msg = if !ev.message.trim().is_empty() {
                    format!("{device_name}：{}", ev.message.trim())
                } else {
                    format!("「{device_name}」正在执行远程电源指令")
                };
                self.show_toast(&msg)
            }
            "cancelled_by_controller" => {
                self.show_toast(&format!("已取消「{device_name}」的远程电源指令"))
            }
            "cancelled_by_host" => {
                self.show_toast(&format!("「{device_name}」本地用户已取消远程电源指令"))
            }
            "failed" => {
                if let Some(ref ui_err) = ev.ui_error {
                    self.show_ui_error(ui_err, "DevicesStatus")
                } else {
                    let msg = if !ev.message.trim().is_empty() {
                        ev.message
                    } else {
                        "目标设备执行远程电源指令失败".to_string()
                    };
                    self.show_toast(&format!("{device_name}：{msg}"))
                }
            }
            _ => Ok(()),
        }
    }

    /// 定时步进控制端顶部倒计时横幅（在 50ms UI tick 中调用）。
    pub(crate) fn tick_power_countdown_banner(&mut self) -> Result<()> {
        let Some(active) = self.power_ctrl.countdown.as_mut() else {
            return Ok(());
        };
        let now = Instant::now();
        if now >= active.deadline + Duration::from_secs(5) {
            // 超过倒计时 5 秒仍未收到终态帧（目标可能已断网重启），自动收起横幅
            return self.clear_power_countdown_banner();
        }
        let rem = active
            .deadline
            .saturating_duration_since(now)
            .as_secs()
            .min(u64::from(u16::MAX)) as u16;
        if rem != active.last_shown_secs {
            active.last_shown_secs = rem;
            self.render_power_countdown_banner()?;
        }
        Ok(())
    }

    fn render_power_countdown_banner(&mut self) -> Result<()> {
        let Some(ref active) = self.power_ctrl.countdown else {
            return self.set_visible("PowerCountdownBanner", false);
        };
        let action_zh = power_action_label(active.action);
        let text = if active.last_shown_secs == 0 {
            format!("正在等待「{}」执行远程{action_zh}…", active.device_name)
        } else {
            format!(
                "「{}」将在 {} 秒后执行远程{action_zh}",
                active.device_name, active.last_shown_secs
            )
        };
        self.label("PowerCountdownText", &text)?;
        self.set_enabled("PowerCountdownCancelBtn", !active.cancelling)?;
        self.set_visible("PowerCountdownBanner", true)
    }

    /// 清空并收起控制端远程电源倒计时横幅。
    pub(crate) fn clear_power_countdown_banner(&mut self) -> Result<()> {
        self.power_ctrl.countdown = None;
        self.set_visible("PowerCountdownBanner", false)
    }

    /// 独立模式：计算本机当前是否应向服务端上报 `power_control_capable = true`。
    pub(crate) fn standalone_power_control_capable(&self) -> bool {
        let allow_power = self.prefs.lock().unwrap().allow_remote_power;
        let host_enabled = rc_appcore::agent_state::AgentState::load().host_enabled;
        allow_power
            && host_enabled
            && matches!(
                rc_client_core::platform::power_action_capability(),
                PowerActionCapability::Supported
            )
    }

    /// 独立模式：同步上报 `power_control_capable` 至信令服务端。
    pub(crate) fn sync_standalone_power_capability(&self) {
        if !self.proxy_mode {
            let _ = self
                .runtime
                .set_power_control_capable(self.standalone_power_control_capable());
        }
    }

    /// 独立模式：驱动本机被控端 `HostPowerCoordinator`（处理入站请求、取消、倒计时步进与执行回报）。
    pub(crate) fn pump_standalone_power(
        &mut self,
        incoming_actions: Vec<PowerActionEvent>,
        incoming_cancels: Vec<PowerActionCancelEvent>,
    ) -> Result<()> {
        if self.proxy_mode {
            return Ok(());
        }
        let finished: Vec<(String, std::result::Result<(), String>)> = {
            let mut q = self
                .power_ctrl
                .standalone_exec_outcomes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            q.drain(..).collect()
        };
        for (req_id, res) in finished {
            match res {
                Ok(()) => {
                    tracing::info!("[power-standalone] 系统电源操作已提交（request_id={req_id}）");
                    self.power_ctrl
                        .standalone_coordinator
                        .mark_execution_dispatched(&req_id);
                }
                Err(err) => {
                    tracing::warn!(
                        "[power-standalone] 系统电源操作执行失败（request_id={req_id}）：{err}"
                    );
                    let effects = self
                        .power_ctrl
                        .standalone_coordinator
                        .mark_execution_failed(&req_id, &err);
                    self.apply_standalone_power_effects(effects)?;
                }
            }
        }

        let now = Instant::now();
        // 空闲且无新入站帧时直接早退，避免 20 Hz UI tick 重复读取 `agent.json` 磁盘。
        if incoming_actions.is_empty()
            && incoming_cancels.is_empty()
            && matches!(
                self.power_ctrl.standalone_coordinator.phase(now),
                HostPowerPhase::Idle
            )
        {
            return Ok(());
        }
        let (allow_power_pref, confirm_active) = {
            let p = self.prefs.lock().unwrap();
            (p.allow_remote_power, p.confirm_remote_power_when_active)
        };
        let host_enabled = rc_appcore::agent_state::AgentState::load().host_enabled;
        let allow_now = allow_power_pref && host_enabled;

        if !incoming_actions.is_empty() {
            let policy = HostPowerPolicyContext {
                allow_remote_power: allow_now,
                confirm_remote_power_when_active: confirm_active,
                is_locked_or_prelogin: rc_win32core::screen_is_locked(),
                capability: rc_client_core::platform::power_action_capability(),
            };
            for req in incoming_actions {
                let Some(action) = PowerActionKind::parse(&req.action) else {
                    if let Some(sig) = self.runtime.signal_client() {
                        let target_id = self.standalone_local_device_id();
                        let _ = sig.send_power_action_ack(
                            &req.request_id,
                            &target_id,
                            false,
                            "rejected",
                            0,
                            Some("invalid_input"),
                            "不支持的电源动作类型",
                        );
                    }
                    continue;
                };
                let effects = self.power_ctrl.standalone_coordinator.on_incoming_request(
                    IncomingPowerRequest {
                        request_id: req.request_id,
                        requester_device_id: req.requester_device_id,
                        requester_hostname: req.requester_hostname,
                        action,
                        delay_secs: req.delay_secs,
                        force: req.force,
                    },
                    &policy,
                    now,
                );
                self.apply_standalone_power_effects(effects)?;
            }
        }
        for cancel in incoming_cancels {
            let effects = self
                .power_ctrl
                .standalone_coordinator
                .cancel_by_controller(&cancel.request_id);
            self.apply_standalone_power_effects(effects)?;
        }
        let tick_effects = self.power_ctrl.standalone_coordinator.tick(now, allow_now);
        self.apply_standalone_power_effects(tick_effects)
    }

    /// 独立模式被控确认弹窗点击「立即执行」或「取消」。
    pub(crate) fn on_host_power_confirm_decision(&mut self, confirm_now: bool) -> Result<()> {
        let Some(request_id) = self.power_ctrl.standalone_prompt_request_id.clone() else {
            return self.close_modal();
        };
        let allow_now = self.prefs.lock().unwrap().allow_remote_power
            && rc_appcore::agent_state::AgentState::load().host_enabled;
        let effects = if confirm_now {
            self.power_ctrl
                .standalone_coordinator
                .confirm_now_by_host(&request_id, allow_now)
        } else {
            self.power_ctrl
                .standalone_coordinator
                .cancel_by_host(&request_id)
        };
        self.apply_standalone_power_effects(effects)
    }

    /// 登出 / 被踢时重置控制端倒计时与独立模式协调器。
    pub(crate) fn reset_power_ctrl_on_logout(&mut self) {
        self.power_ctrl.confirm_draft = None;
        self.power_ctrl.inflight = false;
        self.power_ctrl.countdown = None;
        self.power_ctrl.standalone_coordinator = HostPowerCoordinator::new();
        self.power_ctrl
            .standalone_exec_outcomes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.power_ctrl.standalone_prompt_request_id = None;
        let _ = self.set_visible("PowerCountdownBanner", false);
    }

    fn standalone_local_device_id(&self) -> String {
        self.effective_signal_device_id()
            .or_else(|| self.auth.server_config().cached_device_id)
            .unwrap_or_default()
    }

    fn apply_standalone_power_effects(&mut self, effects: Vec<CoordinatorEffect>) -> Result<()> {
        if effects.is_empty() {
            return Ok(());
        }
        let target_id = self.standalone_local_device_id();
        let sig = self.runtime.signal_client();
        for effect in effects {
            match effect {
                CoordinatorEffect::SendAck {
                    request_id,
                    ok,
                    status,
                    effective_delay_secs,
                    code,
                    message,
                } => {
                    if let Some(ref client) = sig {
                        let _ = client.send_power_action_ack(
                            &request_id,
                            &target_id,
                            ok,
                            status,
                            effective_delay_secs,
                            code,
                            &message,
                        );
                    }
                }
                CoordinatorEffect::SendStatus {
                    request_id,
                    status,
                    code,
                    message,
                } => {
                    if let Some(ref client) = sig {
                        let _ = client.send_power_action_status(
                            &request_id,
                            &target_id,
                            status,
                            code,
                            &message,
                        );
                    }
                }
                CoordinatorEffect::ShowConfirmDialog {
                    request_id,
                    requester_label,
                    action,
                    countdown_secs,
                } => {
                    let action_zh = power_action_label(action);
                    self.power_ctrl.standalone_prompt_request_id = Some(request_id);
                    self.label(
                        "HostPowerConfirmMessage",
                        &format!("同账号设备「{requester_label}」请求{action_zh}这台电脑。"),
                    )?;
                    self.label(
                        "HostPowerConfirmCountdown",
                        &format!("将在 {countdown_secs} 秒后自动{action_zh}，请及时保存工作。"),
                    )?;
                    if let Some(btn) = self.find_opt::<ContentControl>("HostPowerConfirmNowBtn") {
                        let _ = btn.SetContent(&windows::Foundation::PropertyValue::CreateString(
                            HSTRING::from(format!("立即{action_zh}")),
                        )?);
                    }
                    self.open_modal(Modal::HostPowerConfirm, &format!("收到远程{action_zh}指令"))?;
                }
                CoordinatorEffect::UpdateConfirmCountdown {
                    request_id,
                    remaining_secs,
                } => {
                    if self.power_ctrl.standalone_prompt_request_id.as_deref()
                        == Some(request_id.as_str())
                    {
                        let action_zh =
                            match self.power_ctrl.standalone_coordinator.phase(Instant::now()) {
                                HostPowerPhase::PendingConfirm { action, .. }
                                | HostPowerPhase::PendingGrace { action, .. }
                                | HostPowerPhase::Committing { action, .. } => {
                                    power_action_label(action)
                                }
                                HostPowerPhase::Idle => "执行",
                            };
                        let _ = self.label(
                            "HostPowerConfirmCountdown",
                            &format!("将在 {remaining_secs} 秒后自动{action_zh}，请及时保存工作。"),
                        );
                    }
                }
                CoordinatorEffect::DismissConfirmDialog { request_id } => {
                    if self.power_ctrl.standalone_prompt_request_id.as_deref()
                        == Some(request_id.as_str())
                    {
                        self.power_ctrl.standalone_prompt_request_id = None;
                        if self.chrome.modal == Some(Modal::HostPowerConfirm) {
                            let _ = self.close_modal();
                        }
                    }
                }
                CoordinatorEffect::CommitExecute {
                    request_id,
                    action,
                    force,
                } => {
                    let bye = match action {
                        PowerActionKind::Reboot => ByeReason::SessionSwitching,
                        PowerActionKind::Shutdown => ByeReason::Normal,
                    };
                    self.host_rt.stop_with_reason(bye);
                    let outcomes = Arc::clone(&self.power_ctrl.standalone_exec_outcomes);
                    let req_for_thread = request_id.clone();
                    if thread::Builder::new()
                        .name("rc-ui-power-exec".to_string())
                        .spawn(move || {
                            thread::sleep(Duration::from_millis(120));
                            let res = rc_client_core::platform::execute_power_action(action, force);
                            outcomes
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push_back((req_for_thread, res));
                        })
                        .is_err()
                    {
                        let fail_effects = self
                            .power_ctrl
                            .standalone_coordinator
                            .mark_execution_failed(&request_id, "无法启动电源执行线程");
                        for fe in fail_effects {
                            if let CoordinatorEffect::SendStatus {
                                request_id,
                                status,
                                code,
                                message,
                            } = fe
                            {
                                if let Some(ref client) = sig {
                                    let _ = client.send_power_action_status(
                                        &request_id,
                                        &target_id,
                                        status,
                                        code,
                                        &message,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_device() -> MyDeviceInfo {
        MyDeviceInfo {
            device_id: "123456789".to_string(),
            formatted_id: "123 456 789".to_string(),
            hostname: "office-pc".to_string(),
            os: "windows".to_string(),
            online: false,
            wol_capable: true,
            allow_remote_control: true,
            power_control_capable: true,
            ..Default::default()
        }
    }

    #[test]
    fn wol_reachability_maps_positive_route_tooltips_distinctly() {
        let mut dev = sample_device();
        dev.wol_reachable = Some(true);
        for (reason, expected_substr) in [
            ("self_lan", "本机在同局域网直接发送"),
            ("lan_peer", "同局域网在线设备转发"),
            ("server", "通过服务器发送"),
            ("", "同局域网唤醒可用"),
        ] {
            dev.wol_reachability_reason = reason.to_string();
            let (ready, hint) = wol_reachability_for_device(&dev, false, false, &[]);
            assert!(ready);
            assert!(
                hint.is_some_and(|h| h.contains(expected_substr)),
                "reason={reason} got hint={hint:?}"
            );
        }
    }

    #[test]
    fn wol_reachability_respects_authoritative_server_false_over_local_subnet() {
        let mut dev = sample_device();
        dev.wol_reachable = Some(false);
        dev.wol_reachability_reason = "no_relay_peer".to_string();
        dev.last_lan_addrs = vec!["192.168.1.50".to_string()];
        // 即使本地也在 192.168.1.0/24（如跨站公网 IP 冲突），绝不能覆盖服务端权威 Some(false)
        let local = vec!["192.168.1.10".to_string()];
        let (ready, hint) = wol_reachability_for_device(&dev, false, false, &local);
        assert!(!ready);
        assert_eq!(hint, Some("同一局域网内暂无可协助唤醒的在线设备"));
    }

    #[test]
    fn wol_reachability_falls_back_to_local_subnet_only_when_server_omits_field() {
        let mut dev = sample_device();
        dev.wol_reachable = None;
        dev.last_lan_addrs = vec!["192.168.10.50".to_string()];
        let same_lan = vec!["192.168.10.20".to_string()];
        let diff_lan = vec!["10.0.0.20".to_string()];
        assert!(wol_reachability_for_device(&dev, false, false, &same_lan).0);
        let (ready, hint) = wol_reachability_for_device(&dev, false, false, &diff_lan);
        assert!(!ready);
        assert!(hint.unwrap().contains("不在同一局域网段"));
    }

    #[test]
    fn power_ready_enforces_local_online_allow_and_capability() {
        let mut dev = sample_device();
        dev.online = true;
        assert!(power_ready_for_device(&dev, true, false).0);
        assert!(
            !power_ready_for_device(&dev, true, true).0,
            "本机禁自控电源"
        );
        assert!(!power_ready_for_device(&dev, false, false).0, "离线禁用");
        dev.allow_remote_control = false;
        assert!(
            !power_ready_for_device(&dev, true, false).0,
            "未允许远控禁用"
        );
        dev.allow_remote_control = true;
        dev.power_control_capable = false;
        assert!(
            !power_ready_for_device(&dev, true, false).0,
            "无电源能力禁用"
        );
    }
}
