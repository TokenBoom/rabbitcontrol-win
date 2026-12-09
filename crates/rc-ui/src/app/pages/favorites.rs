//! 收藏设备页。

use super::{super::actions::*, super::App, devices};
use windows::core::Result;

use rc_client_core::server_config;
use windows::core::{Interface, HSTRING};
use windows::UI::Xaml::Controls::Primitives::ButtonBase;
use windows::UI::Xaml::Controls::ToolTipService;
use windows::UI::Xaml::{
    Controls::{StackPanel, TextBlock},
    RoutedEventHandler, Visibility,
};

use crate::app::{as_ui_element, panel_children};
use crate::ui::widgets;

impl App {
    pub(crate) fn render_favorites(&mut self) -> Result<()> {
        let host: StackPanel = self.find("FavoritesListHost")?;
        let children = panel_children(&host)?;
        children.Clear()?;
        let snapshot = self.history.lock().unwrap().clone();
        let favorites = snapshot.favorites().to_vec();
        self.set_visible("FavoritesEmpty", favorites.is_empty())?;
        let local_id = self.auth.server_config().cached_device_id;
        for device_id in favorites {
            let row = widgets::load_device_row()?;
            // 与设备页（build_p3_row）同一套状态语义，别显示写死的「离线」。
            match self.devices.iter().find(|d| d.device_id == device_id) {
                Some(d) => {
                    let name = self.device_name_of(d);
                    let name_text: TextBlock = row.FindName("RowName")?.cast()?;
                    name_text.SetText(HSTRING::from(&name))?;
                    let code_text: TextBlock = row.FindName("RowCode")?.cast()?;
                    code_text.SetText(HSTRING::from(&server_config::format_device_id(
                        &d.device_id,
                    )))?;
                    let online = self
                        .online_override
                        .get(&d.device_id)
                        .copied()
                        .unwrap_or(d.online);
                    let lan = self.lan_codes.contains(&d.device_id);
                    let is_local = local_id.as_deref() == Some(d.device_id.as_str());
                    widgets::set_device_online(&row, online, lan, is_local)?;
                    // 收藏页保留常显的「连接」按钮（离线设备走远程唤醒 / 失败提示）；
                    // 进入详情的箭头是设备页的语义，这里不显示。本机行纯展示：
                    // 没有连接按钮、没有「更多」菜单（对齐 UU，设备页同规则）。
                    let disabled_desktop =
                        !is_local && !devices::is_mobile_os(&d.os) && !d.allow_remote_control;
                    widgets::set_device_row_p3_meta(
                        &row,
                        devices::os_icon_for(&d.os),
                        disabled_desktop,
                        false,
                        !is_local,
                    )?;
                    let more: windows::UI::Xaml::UIElement = row.FindName("RowMore")?.cast()?;
                    more.SetVisibility(if is_local {
                        windows::UI::Xaml::Visibility::Collapsed
                    } else {
                        windows::UI::Xaml::Visibility::Visible
                    })?;
                    // 本机行纯展示：不接悬停（设备页同规则）
                    if !is_local {
                        widgets::bind_row_hover(&row)?;
                    }
                    let controllers = self.controllers_of(d);
                    let controlled = online && !controllers.is_empty();
                    let badge: windows::UI::Xaml::Controls::Border =
                        row.FindName("RowControlled")?.cast()?;
                    let badge: windows::UI::Xaml::UIElement = badge.cast()?;
                    badge.SetVisibility(if controlled {
                        windows::UI::Xaml::Visibility::Visible
                    } else {
                        windows::UI::Xaml::Visibility::Collapsed
                    })?;
                    if controlled {
                        let who = crate::biz::session::controller_list_text(controllers);
                        ToolTipService::SetToolTip(
                            &badge,
                            windows::Foundation::PropertyValue::CreateString(HSTRING::from(
                                format!("正在被 {who} 控制"),
                            ))?,
                        )?;
                    }
                }
                None => {
                    // 设备已不在账号列表（换号 / 被移除）：未知名称 + 离线。
                    let name_text: TextBlock = row.FindName("RowName")?.cast()?;
                    name_text.SetText(HSTRING::from("未知设备"))?;
                    let code_text: TextBlock = row.FindName("RowCode")?.cast()?;
                    code_text
                        .SetText(HSTRING::from(&server_config::format_device_id(&device_id)))?;
                    widgets::set_device_online(&row, false, false, false)?;
                }
            }
            {
                let sender = self.sender();
                let button: ButtonBase = row.FindName("RowConnect")?.cast()?;
                let id = device_id.clone();
                button.Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::DeviceConnect(id.clone())));
                    Ok(())
                }))?;
            }
            {
                let sender = self.sender();
                let item = widgets::find_menu_item(&row, "RowFavItem")?;
                let id = device_id.clone();
                item.Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::DeviceToggleFav(id.clone())));
                    Ok(())
                }))?;
            }
            if let Ok(rename_item) = widgets::find_menu_item(&row, "RowRenameItem") {
                as_ui_element(&rename_item)?.SetVisibility(Visibility::Collapsed)?;
            }
            if let Ok(unbind_item) = widgets::find_menu_item(&row, "RowUnbindItem") {
                as_ui_element(&unbind_item)?.SetVisibility(Visibility::Collapsed)?;
            }
            children.Append(&as_ui_element(&row)?)?;
        }
        Ok(())
    }
}
