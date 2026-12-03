//! 开始协助页：最近/收藏、临时验证码区、连接入口。

use super::{super::actions::*, super::App};
use windows::core::Result;

use rc_client_core::server_config;
use windows::core::{Interface, HSTRING};
use windows::UI::Xaml::Controls::Primitives::ButtonBase;
use windows::UI::Xaml::Controls::Primitives::ToggleButton;
use windows::UI::Xaml::Controls::{Control, StackPanel, TextBlock, TextBox};
use windows::UI::Xaml::RoutedEventHandler;
use windows::UI::Xaml::{FrameworkElement, VisualStateManager};

use crate::app::{as_ui_element, panel_children, set_checked};
use crate::biz::history;
use crate::ui::widgets;

impl App {
    /// 「连接」按钮能不能点：接受 9 位设备码或 `ip:port` 直连目标。
    ///
    /// `force` = 把视觉状态重新推一遍，防止自定义模板首屏禁用态未进入 `Disabled`。
    pub(crate) fn sync_connect_enabled(&self, force: bool) -> Result<()> {
        let text = self
            .find_opt::<TextBox>("PeerCodeBox")
            .and_then(|box_| box_.Text().ok())
            .map(|t| t.to_string())
            .unwrap_or_default();
        let enabled = rc_client_core::model::parse_connect_input(&text).is_ok();
        let connect: Control = self.find("ConnectPeerButton")?;
        connect.SetIsEnabled(enabled)?;
        if force {
            let state = if enabled { "Normal" } else { "Disabled" };
            VisualStateManager::GoToState(&connect, HSTRING::from(state), false)?;
        }
        Ok(())
    }

    /// 刷新 P2 顶部活跃远程会话快捷控制条（存在进行中远控会话时展示）。
    pub(crate) fn render_p2_session_bar(&self) -> Result<()> {
        let Some(active) = self
            .session
            .as_ref()
            .filter(|s| s.handle.is_running() && self.session_host.is_some())
        else {
            return self.set_visible("P2SessionBar", false);
        };
        let label = format!("正在远控 {}（{}）", active.target_name, active.target_id);
        self.label("P2SessionPeerText", &label)?;
        self.set_visible("P2SessionBar", true)
    }

    /// 计算本机可用于局域网直连的地址展示串；被控未开启或无活跃私网 IPv4 时返回 `None`。
    pub(crate) fn local_lan_listen_addr(&self) -> Option<String> {
        self.host_rt.handle.as_ref()?;
        let adapters = rc_win32core::net::discover_active_adapters();
        let ip = adapters
            .iter()
            .filter(|a| !a.is_tunnel && a.is_physical_candidate)
            .flat_map(|a| a.ipv4s.iter())
            .chain(
                adapters
                    .iter()
                    .filter(|a| !a.is_tunnel)
                    .flat_map(|a| a.ipv4s.iter()),
            )
            .next()?;
        Some(format!(
            "{ip}:{}",
            rc_appcore::host::DEFAULT_HOST_LISTEN.port()
        ))
    }

    /// 刷新 P2 本设备卡片的局域网直连地址提示行。
    pub(crate) fn render_p2_lan_sub(&self) -> Result<()> {
        if let Some(addr) = self.local_lan_listen_addr() {
            self.label("P2LanSub", &format!("局域网：{addr}"))?;
            self.set_visible("P2LanSub", true)
        } else {
            self.label("P2LanSub", "")?;
            self.set_visible("P2LanSub", false)
        }
    }

    pub(crate) fn render_history(&mut self) -> Result<()> {
        if let Some(recent_tab) = self.find_opt::<ToggleButton>("HistoryTabRecent") {
            set_checked(&recent_tab, !self.history_tab_fav)?;
        }
        if let Some(fav_tab) = self.find_opt::<ToggleButton>("HistoryTabFav") {
            set_checked(&fav_tab, self.history_tab_fav)?;
        }
        let host: StackPanel = self.find("HistoryListHost")?;
        let children = panel_children(&host)?;
        children.Clear()?;
        let snapshot = self.history.lock().unwrap().clone();
        if self.history_tab_fav {
            let favorites = snapshot.favorites().to_vec();
            self.set_visible("HistoryEmpty", favorites.is_empty())?;
            for device_id in favorites {
                let name = self
                    .devices
                    .iter()
                    .find(|d| d.device_id == device_id)
                    .map(|d| self.device_name_of(d))
                    .unwrap_or_else(|| "未知设备".to_string());
                let row = self.recent_row(&device_id, &name, "")?;
                children.Append(&as_ui_element(&row)?)?;
            }
        } else {
            let recents = snapshot.recents().to_vec();
            self.set_visible("HistoryEmpty", recents.is_empty())?;
            for record in recents {
                let row = self.recent_row(
                    &record.device_id,
                    &record.name,
                    &relative_time(record.last_connected_at_sec),
                )?;
                children.Append(&as_ui_element(&row)?)?;
            }
        }
        Ok(())
    }

    pub(crate) fn recent_row(
        &self,
        device_id: &str,
        name: &str,
        when: &str,
    ) -> Result<FrameworkElement> {
        let row = widgets::load_recent_row()?;
        let name_text: TextBlock = row.FindName("RowName")?.cast()?;
        name_text.SetText(HSTRING::from(name))?;
        let code_text: TextBlock = row.FindName("RowCode")?.cast()?;
        code_text.SetText(HSTRING::from(&server_config::format_device_id(device_id)))?;
        let when_text: TextBlock = row.FindName("RowWhen")?.cast()?;
        when_text.SetText(HSTRING::from(when))?;
        {
            let sender = self.sender();
            let button: ButtonBase = row.FindName("RowConnect")?.cast()?;
            let id = device_id.to_string();
            button.Click(RoutedEventHandler::new(move |_, _| {
                sender.send(Event::Click(Action::RecentConnect(id.clone())));
                Ok(())
            }))?;
        }
        {
            let sender = self.sender();
            let button: ButtonBase = row.FindName("RowDelete")?.cast()?;
            let id = device_id.to_string();
            button.Click(RoutedEventHandler::new(move |_, _| {
                sender.send(Event::Click(Action::RecentDelete(id.clone())));
                Ok(())
            }))?;
        }
        Ok(row)
    }

    pub(crate) fn prefill_connect(&mut self, code: &str) -> Result<()> {
        // 语义对齐 iOS TargetHistory：发起连接即记录最近目标。
        let at_sec = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let name = self
            .devices
            .iter()
            .find(|d| d.device_id == code)
            .map(|d| self.device_name_of(d))
            .unwrap_or_else(|| code.to_string());
        self.history
            .lock()
            .unwrap()
            .record_connect(code, &name, at_sec);
        self.persist_history()?;
        self.start_session(code)
    }

    pub(crate) fn persist_history(&self) -> Result<()> {
        let path = history::default_history_path();
        let result = self.history.lock().unwrap().save_to(&path);
        if let Err(err) = result {
            self.label("AssistError", &err)?;
        }
        Ok(())
    }
}

pub(super) fn relative_time(at_sec: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(at_sec);
    let delta = now.saturating_sub(at_sec);
    match delta {
        0..=59 => "刚刚".to_string(),
        60..=3599 => format!("{} 分钟前", delta / 60),
        3600..=86399 => format!("{} 小时前", delta / 3600),
        _ => format!("{} 天前", delta / 86400),
    }
}
