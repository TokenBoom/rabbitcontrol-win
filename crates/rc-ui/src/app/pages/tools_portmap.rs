//! W4 TCP 端口映射表单校验（走 core `model::validate_*`）、`AppPrefs.saved_portmaps` 持久化与会话重连自动恢复。

use rc_client_core::app_prefs::SavedPortMapRule;
use rc_client_core::model;
use rc_tools::portmap::{PortMapRuleSnapshot, PortMapStatus};
use windows::core::{Interface, Result as WinResult, HSTRING};
use windows::UI::Xaml::Controls::{StackPanel, TextBox};
use windows::UI::Xaml::RoutedEventHandler;

use super::super::actions::*;
use super::super::App;
use crate::app::{as_ui_element, panel_children};
use crate::biz::session::SessionView;
use crate::ui::widgets;

/// 严格按 core 契约校验端口映射表单（拒绝端口 0、非法名称与非法目标地址）。
pub(crate) fn validate_portmap_form(
    name: &str,
    local_port: &str,
    target_addr: &str,
    target_port: &str,
) -> Result<(String, u16, String, u16), String> {
    let local = model::validate_port(local_port).map_err(|e| format!("本地端口无效：{e}"))?;
    let target = model::validate_port(target_port).map_err(|e| format!("目标端口无效：{e}"))?;
    let addr = if target_addr.trim().is_empty() {
        "127.0.0.1".to_string()
    } else {
        target_addr.trim().to_string()
    };
    model::validate_target_addr(&addr)?;
    let rule_name = if name.trim().is_empty() {
        format!("rule-{local}")
    } else {
        name.trim().to_string()
    };
    model::validate_map_name(&rule_name)?;
    Ok((rule_name, local, addr, target))
}

/// 将运行时快照列表转换为可落盘的 `SavedPortMapRule` 列表。
pub(crate) fn snapshots_to_saved_rules(rules: &[PortMapRuleSnapshot]) -> Vec<SavedPortMapRule> {
    rules
        .iter()
        .map(|r| SavedPortMapRule {
            name: r.name.clone(),
            local_port: r.local_port,
            target_addr: r.target_addr.clone(),
            target_port: r.target_port,
            enabled: r.enabled,
        })
        .collect()
}

/// 端口映射恢复操作抽象（生产期对接 `ToolClientHandle`，离线单测可直接注入内存桩）。
pub(crate) trait PortMapRestoreOps {
    fn list_rules(&self) -> Vec<PortMapRuleSnapshot>;
    fn add_rule_with_enabled(
        &self,
        name: String,
        local_port: u16,
        target_addr: String,
        target_port: u16,
        enabled: bool,
    ) -> Result<(PortMapRuleSnapshot, Vec<PortMapRuleSnapshot>), String>;
    fn toggle_rule(
        &self,
        id: u64,
        enabled: bool,
    ) -> Result<(PortMapRuleSnapshot, Vec<PortMapRuleSnapshot>), String>;
}

impl PortMapRestoreOps for rc_client_core::session_bridge::ToolClientHandle {
    fn list_rules(&self) -> Vec<PortMapRuleSnapshot> {
        self.portmap_list()
    }

    fn add_rule_with_enabled(
        &self,
        name: String,
        local_port: u16,
        target_addr: String,
        target_port: u16,
        enabled: bool,
    ) -> Result<(PortMapRuleSnapshot, Vec<PortMapRuleSnapshot>), String> {
        self.portmap_add_with_enabled(name, local_port, target_addr, target_port, enabled)
    }

    fn toggle_rule(
        &self,
        id: u64,
        enabled: bool,
    ) -> Result<(PortMapRuleSnapshot, Vec<PortMapRuleSnapshot>), String> {
        self.portmap_toggle(id, enabled)
    }
}

/// 将已保存的端口映射规则恢复到当前会话工具句柄：
/// - 跳过已存在的完全相同规则（幂等）；
/// - 遇本地端口占用（`status == Fail`）时自动暂停该条规则（不覆写磁盘偏好）并返回冲突明细 `(local_port, name, err)`。
pub(crate) fn restore_saved_portmaps_into_tools<T: PortMapRestoreOps>(
    tools: &T,
    saved: &[SavedPortMapRule],
) -> Vec<(u16, String, String)> {
    let mut seen: Vec<(String, u16, String, u16)> = tools
        .list_rules()
        .into_iter()
        .map(|cur| (cur.name, cur.local_port, cur.target_addr, cur.target_port))
        .collect();
    let mut conflicts = Vec::new();
    for rule in saved {
        let key = (
            rule.name.clone(),
            rule.local_port,
            rule.target_addr.clone(),
            rule.target_port,
        );
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let res = tools.add_rule_with_enabled(
            rule.name.clone(),
            rule.local_port,
            rule.target_addr.clone(),
            rule.target_port,
            rule.enabled,
        );
        if let Ok((added, _)) = res {
            if rule.enabled && added.status == PortMapStatus::Fail {
                let err = added
                    .error
                    .unwrap_or_else(|| format!("本地端口 {} 绑定失败", rule.local_port));
                let _ = tools.toggle_rule(added.id, false);
                conflicts.push((rule.local_port, rule.name.clone(), err));
            }
        }
    }
    conflicts
}

impl App {
    /// 获取当前会话用于 `AppPrefs.saved_portmaps` 的设备键。
    fn current_portmap_device_key(&self) -> Option<String> {
        let active = self.session.as_ref()?;
        let key = active.target_id.trim();
        if !key.is_empty() {
            return Some(key.to_string());
        }
        let fallback = active.target_name.trim();
        (!fallback.is_empty()).then(|| fallback.to_string())
    }

    /// 将当前会话端口映射规则持久化到 `AppPrefs.saved_portmaps`（在跨进程文件锁内重载最新磁盘配置再落盘，防止覆盖 `rc-host-agent` 并发写入）。
    fn persist_current_portmaps(&self, rules: &[PortMapRuleSnapshot]) {
        let Some(device_key) = self.current_portmap_device_key() else {
            return;
        };
        let saved = snapshots_to_saved_rules(rules);
        let fallback = self.prefs.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match super::settings_page::update_default_prefs_locked(&fallback, |disk| {
            disk.set_device_portmaps(&device_key, saved);
        }) {
            Ok(merged) => {
                *self.prefs.lock().unwrap_or_else(|e| e.into_inner()) = merged;
            }
            Err(err) => {
                tracing::warn!("[portmap] 持久化端口映射规则失败：{err}");
            }
        }
    }

    /// 检查当前会话是否已协商就绪且允许端口映射增删改（连接中/重连中/已结束/仅观看/被拒均禁止，
    /// 防止在 `Negotiated` 自动恢复已保存规则前误写入空表覆盖 `prefs.json`）。
    pub(crate) fn can_operate_portmaps(&self) -> bool {
        if !self.session_seen_connected
            || !matches!(self.session_view, SessionView::Negotiated { .. })
        {
            return false;
        }
        let Some(active) = self.session.as_ref() else {
            return false;
        };
        active.handle.is_running() && !active.watch_only && self.tool_perms.allow_port_map
    }

    /// 会话首次协商完成或重连后，按 `session_gen` 单次自动恢复该设备的已保存端口映射规则。
    pub(crate) fn try_restore_saved_portmaps(&mut self) {
        let sgen = self.stage_sync.session_gen();
        if sgen == 0 || self.portmaps_restored_session_gen == Some(sgen) {
            return;
        }
        if !self.can_operate_portmaps() {
            return;
        }
        let Some(active) = self.session.as_ref() else {
            return;
        };
        let Some(device_key) = self.current_portmap_device_key() else {
            self.portmaps_restored_session_gen = Some(sgen);
            return;
        };
        let saved = {
            let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
            prefs.saved_portmaps.get(&device_key).cloned()
        };
        self.portmaps_restored_session_gen = Some(sgen);
        let Some(saved) = saved.filter(|list| !list.is_empty()) else {
            return;
        };
        let tools = active.handle.tools();
        let conflicts = restore_saved_portmaps_into_tools(&tools, &saved);
        self.portmaps = tools.portmap_list();
        if self.session_host.is_some() && self.tool_tab == 2 {
            let _ = self.render_portmaps();
        }
        if let Some((port, name, err)) = conflicts.first() {
            let _ = self.show_session_toast(&format!(
                "端口映射「{name}」本地端口 {port} 冲突，已自动暂停：{err}"
            ));
        }
    }

    /// 端口映射添加（严格走 core `model::validate_*` 校验并持久化到 `AppPrefs.saved_portmaps`）。
    pub(crate) fn on_portmap_add(&mut self) -> WinResult<()> {
        if !self.can_operate_portmaps() {
            return Ok(());
        }
        let Some(active) = self.session.as_ref() else {
            return Ok(());
        };
        let text = |name: &str| -> String {
            self.find_opt::<TextBox>(name)
                .and_then(|b| b.Text().ok())
                .map(|t| t.to_string())
                .unwrap_or_default()
        };
        let name = text("PortmapName");
        let local = text("PortmapLocalPort");
        let addr = text("PortmapTargetAddr");
        let target = text("PortmapTargetPort");
        let parsed = validate_portmap_form(&name, &local, &addr, &target);
        match parsed.and_then(|(rule_name, local_port, target_addr, target_port)| {
            active
                .handle
                .tools()
                .portmap_add_with_enabled(rule_name, local_port, target_addr, target_port, true)
                .map(|(_, all)| all)
        }) {
            Ok(all) => {
                self.persist_current_portmaps(&all);
                self.portmaps = all;
                self.label("PortmapError", "")?;
                for box_name in ["PortmapName", "PortmapLocalPort", "PortmapTargetPort"] {
                    if let Some(tb) = self.find_opt::<TextBox>(box_name) {
                        let _ = tb.SetText(HSTRING::new());
                    }
                }
                self.render_portmaps()?;
            }
            Err(err) => {
                self.label("PortmapError", &err)?;
            }
        }
        Ok(())
    }

    /// 端口映射单条规则操作（`0` 删除 / `1` 启用 / `2` 暂停）。
    pub(crate) fn on_portmap_rule(&mut self, id: u64, op: u8) -> WinResult<()> {
        if !self.can_operate_portmaps() {
            return Ok(());
        }
        let Some(active) = self.session.as_ref() else {
            return Ok(());
        };
        let tools = active.handle.tools();
        let outcome = match op {
            0 => tools.portmap_delete(id),
            1 => tools.portmap_toggle(id, true).map(|(_, all)| all),
            2 => tools.portmap_toggle(id, false).map(|(_, all)| all),
            _ => return Ok(()),
        };
        match outcome {
            Ok(all) => {
                self.persist_current_portmaps(&all);
                self.portmaps = all;
                self.render_portmaps()?;
            }
            Err(err) => {
                self.label("PortmapError", &err)?;
            }
        }
        Ok(())
    }

    /// 端口映射列表：每条一张卡片（名称 / 目标 / 收发量 / 状态），可暂停 / 启用、删除。
    pub(crate) fn render_portmaps(&mut self) -> WinResult<()> {
        let Some(panel) = self.find_opt::<StackPanel>("PortmapList") else {
            return Ok(());
        };
        let children = panel_children(&panel)?;
        children.Clear()?;
        let rules = if let Some(active) = self.session.as_ref() {
            active.handle.tools().portmap_list()
        } else {
            Vec::new()
        };
        if rules.is_empty() {
            children.Append(&as_ui_element(&widgets::empty_hint(
                "还没有映射规则",
                "填好上面的表单，点「添加映射」",
            )?)?)?;
            return Ok(());
        }
        let can_operate = self.can_operate_portmaps();
        for rule in &rules {
            let name = if rule.name.trim().is_empty() {
                format!("本地端口 {}", rule.local_port)
            } else {
                rule.name.clone()
            };
            let endpoint = rc_client_core::server_config::format_host_port(
                &rule.target_addr,
                rule.target_port,
            );
            let detail = format!(
                "{} · 收 {} · 发 {}",
                endpoint,
                super::tools::fmt_bytes(rule.bytes_rx),
                super::tools::fmt_bytes(rule.bytes_tx)
            );
            let state = if !rule.enabled {
                widgets::PortRowState::Paused
            } else {
                match rule.status {
                    PortMapStatus::Fail => widgets::PortRowState::Failed,
                    PortMapStatus::Ok | PortMapStatus::Pending => widgets::PortRowState::Running,
                }
            };
            let (row, toggle, delete) = widgets::portmap_row(&name, &detail, state)?;
            let _ = toggle
                .clone()
                .cast::<windows::UI::Xaml::Controls::Control>()
                .and_then(|c| c.SetIsEnabled(can_operate));
            let _ = delete
                .clone()
                .cast::<windows::UI::Xaml::Controls::Control>()
                .and_then(|c| c.SetIsEnabled(can_operate));
            {
                let sender = self.sender();
                let (id, enable) = (rule.id, !rule.enabled);
                toggle.Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::PortmapRule(
                        id,
                        if enable { 1 } else { 2 },
                    )));
                    Ok(())
                }))?;
            }
            {
                let sender = self.sender();
                let id = rule.id;
                delete.Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::PortmapRule(id, 0)));
                    Ok(())
                }))?;
            }
            children.Append(&as_ui_element(&row)?)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tools_portmap_tests.rs"]
mod tests;
