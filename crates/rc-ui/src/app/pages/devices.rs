//! 我的设备页：列表渲染、行操作，以及设备列表的刷新时机
//! （信令重新连上 / 本机设备码变化 / 窗口回到前台且超过冷却时间——与 macOS 端一致）。

use std::sync::Arc;
use std::thread;

use super::{super::actions::*, super::App};
use windows::core::Result;

use windows::core::{Interface, HSTRING};
use windows::UI::Xaml::Controls::Primitives::ButtonBase;
use windows::UI::Xaml::Controls::ToolTipService;
use windows::UI::Xaml::RoutedEventHandler;
use windows::UI::Xaml::{
    Controls::{StackPanel, TextBlock},
    FrameworkElement,
};

use crate::app::{as_ui_element, panel_children};
use crate::biz::auth;
use crate::ui::widgets;
use rc_client_core::auth_client::MyDeviceInfo;
use rc_client_core::server_config;
use rc_client_core::signal_client::ActiveControllerSummary;

/// 回到前台后多久之内不再重复刷新设备列表（tick × 50ms = 30 秒）。
const DEVICES_FOREGROUND_COOLDOWN_TICKS: u64 = 600;

impl App {
    /// 把服务端返回的设备列表装进界面（按设备码去重：服务端偶发重复条目）。
    pub(crate) fn install_devices(&mut self, mut devices: Vec<MyDeviceInfo>) -> Result<()> {
        devices.sort_by(|a, b| a.device_id.cmp(&b.device_id));
        devices.dedup_by(|a, b| a.device_id == b.device_id);
        // 「正在被谁控制」以这份快照为准（拉取那一刻服务端手里的名单）；之后的变更由信令推送
        self.controlled.clear();
        for device in &devices {
            self.remember_controllers(&device.device_id, device.active_controllers.clone());
        }
        self.devices = devices;
        self.devices_refreshed_tick = Some(self.tick);
        if self.pending_auto_p1_route && self.page == Page::Devices {
            let local_id = self.auth.server_config().cached_device_id;
            if let Some(preferred) = find_preferred_sidebar_device(
                &self.devices,
                local_id.as_deref(),
                &self.online_override,
            ) {
                let target = preferred.device_id.clone();
                self.pending_auto_p1_route = false;
                self.p1_device_id = Some(target.clone());
                self.sidebar_selected_device = Some(target);
                return self.show_page(Page::DeviceDetail);
            }
            self.pending_auto_p1_route = false;
        }
        // 不清 online_override：实时事件可能比 REST 快照更新。
        self.render_sidebar_devices()?;
        self.render_devices()?;
        self.render_favorites()?;
        if self.page == Page::DeviceDetail {
            let local_id = self.auth.server_config().cached_device_id;
            let valid = self.p1_device_id.as_deref().is_some_and(|id| {
                let is_local = local_id.as_deref() == Some(id);
                self.devices
                    .iter()
                    .find(|d| d.device_id == id)
                    .is_some_and(|d| can_enter_device_control_page(d, is_local))
            });
            if !valid {
                self.p1_device_id = None;
                self.sidebar_selected_device = None;
                self.page = Page::Devices;
                let _ = self.show_page(Page::Devices);
            } else {
                self.render_p1()?;
            }
        }
        Ok(())
    }

    /// 记下一台设备此刻的活跃控制端（空名单 = 没人在控制，从表里去掉）。
    pub(crate) fn remember_controllers(
        &mut self,
        device_id: &str,
        controllers: Vec<ActiveControllerSummary>,
    ) {
        if controllers.is_empty() {
            self.controlled.remove(device_id);
        } else {
            self.controlled.insert(device_id.to_string(), controllers);
        }
    }

    /// 一台设备此刻的活跃控制端（空切片 = 没人在控制）。拉过设备列表的退到列表里的快照。
    pub(crate) fn controllers_of<'a>(
        &'a self,
        device: &'a MyDeviceInfo,
    ) -> &'a [ActiveControllerSummary] {
        self.controlled
            .get(&device.device_id)
            .unwrap_or(&device.active_controllers)
    }

    /// 静默刷新设备列表：不置忙碌、失败不打扰。信令重新连上 / 窗口回到前台时用。
    pub(crate) fn refresh_devices_silently(&mut self) -> Result<()> {
        if !self.logged_in || self.devices_refreshing {
            return Ok(());
        }
        self.devices_refreshing = true;
        let req_gen = self.next_devices_refresh_gen();
        let (base_signal_epoch, base_events_seq) = self.current_signal_cursor();
        let manager = self.auth.manager();
        let events = self.sender();
        thread::spawn(move || {
            events.send(Event::DevicesRefreshed(
                auth::list_my_devices(&manager),
                req_gen,
                base_signal_epoch,
                base_events_seq,
            ));
        });
        Ok(())
    }

    /// 回到前台时用：距上次拿到设备列表不足 [`DEVICES_FOREGROUND_COOLDOWN_TICKS`]（30 秒）就不刷。
    pub(crate) fn refresh_devices_if_stale(&mut self) -> Result<()> {
        let stale = self
            .devices_refreshed_tick
            .is_none_or(|tick| self.tick.saturating_sub(tick) >= DEVICES_FOREGROUND_COOLDOWN_TICKS);
        if stale {
            self.refresh_devices_silently()
        } else {
            Ok(())
        }
    }

    /// 信令刚连上（或本机设备码变了）：设备列表以服务端为准重新拉一遍。
    pub(crate) fn refresh_devices_on_signal(
        &mut self,
        online: bool,
        device_id: Option<&str>,
    ) -> Result<()> {
        let reconnecting = online && !self.signal_online;
        let id_changed = device_id != self.signal_device_id.as_deref();
        self.signal_online = online;
        self.signal_device_id = device_id.map(str::to_string);
        if (reconnecting || id_changed) && device_id.is_some() {
            self.refresh_devices_silently()?;
        }
        Ok(())
    }

    /// 本机的 9 位设备码（登录后由服务端分配、缓存在服务器配置里；没有为空串）。
    pub(crate) fn local_device_id(&self) -> String {
        self.auth
            .server_config()
            .cached_device_id
            .unwrap_or_default()
    }

    /// 请求断开设备控制，记录递增 `disconnect_seq` 防晚到回调乱序覆盖状态。
    pub(crate) fn disconnect_device_control(&mut self, device_id: &str) -> Result<()> {
        let seq = self.next_disconnect_seq();
        if device_id == self.local_device_id() {
            if self.proxy_mode {
                let events = self.sender();
                thread::spawn(move || {
                    let result = crate::biz::agent_proxy::proxy_disconnect_local_controllers(None);
                    events.send(Event::LocalHostDisconnectFinished(seq, result));
                });
                return Ok(());
            }
            if self.host_rt.handle.is_some() {
                self.host_rt.disconnect_controller(None);
                return Ok(());
            }
        }
        let proxy_mode = self.proxy_mode;
        let runtime = Arc::clone(&self.runtime);
        let events = self.sender();
        let target = device_id.to_string();
        thread::spawn(move || {
            let result = if proxy_mode {
                crate::biz::agent_proxy::proxy_force_disconnect_remote(&target, None, None)
            } else {
                runtime.force_disconnect(&target, None, None)
            };
            events.send(Event::DeviceDisconnectFinished(target, seq, result));
        });
        Ok(())
    }

    /// 针对指定设备断开单一控制端会话或全部控制端（供 P1 被控折叠面板使用）。
    pub(crate) fn disconnect_p1_controller(
        &mut self,
        target_id: &str,
        controller_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<()> {
        self.p1_disconnect_busy = true;
        let _ = self.next_disconnect_seq();
        let _ = self.render_p1();
        if target_id == self.local_device_id() {
            if self.proxy_mode {
                self.controller_fallback_tick = Some(self.tick + 30);
                let seq = self.host_banner_disconnect_seq;
                let sid = session_id.filter(|s| !s.is_empty()).map(str::to_string);
                let events = self.sender();
                thread::spawn(move || {
                    let result =
                        crate::biz::agent_proxy::proxy_disconnect_local_controllers(sid.as_deref());
                    events.send(Event::LocalHostDisconnectFinished(seq, result));
                });
                return Ok(());
            }
            if self.host_rt.handle.is_some() {
                self.host_rt.disconnect_controller(session_id);
                self.p1_disconnect_busy = false;
                return self.render_p1();
            }
        }
        self.controller_fallback_tick = Some(self.tick + 30);
        let seq = self.host_banner_disconnect_seq;
        let proxy_mode = self.proxy_mode;
        let runtime = Arc::clone(&self.runtime);
        let events = self.sender();
        let target = target_id.to_string();
        let ctrl = controller_id.filter(|s| !s.is_empty()).map(str::to_string);
        let sid = session_id.filter(|s| !s.is_empty()).map(str::to_string);
        thread::spawn(move || {
            let result = if proxy_mode {
                crate::biz::agent_proxy::proxy_force_disconnect_remote(
                    &target,
                    ctrl.as_deref(),
                    sid.as_deref(),
                )
            } else {
                runtime.force_disconnect(&target, ctrl.as_deref(), sid.as_deref())
            };
            events.send(Event::DeviceDisconnectFinished(target, seq, result));
        });
        Ok(())
    }

    /// 选中设备进入 P1 控制页；对本机与禁止远控设备严格禁跳，并弹窗提示详情。
    pub(crate) fn select_p1_device(&mut self, device_id: &str) -> Result<()> {
        let Some(device) = self
            .devices
            .iter()
            .find(|d| d.device_id == device_id)
            .cloned()
        else {
            return Ok(());
        };
        let local_id = self.auth.server_config().cached_device_id;
        let is_local = local_id.as_deref() == Some(device.device_id.as_str());
        if !can_enter_device_control_page(&device, is_local) {
            if !is_local && !is_mobile_os(&device.os) && !device.allow_remote_control {
                self.show_toast("该设备未开启「允许被远程控制」，无法进入控制")?;
            }
            return self.open_device_info(device_id);
        }
        self.pending_auto_p1_route = false;
        self.p1_device_id = Some(device_id.to_string());
        self.sidebar_selected_device = Some(device_id.to_string());
        self.p1_banner_expanded = false;
        self.show_page(Page::DeviceDetail)
    }

    /// 渲染 P3 全设备列表页：按「电脑 / 手机平板」分组折叠呈现。
    pub(crate) fn render_devices(&mut self) -> Result<()> {
        let local_id = self.auth.server_config().cached_device_id.clone();
        let desktop_list: StackPanel = self.find("P3DesktopList")?;
        let mobile_list: StackPanel = self.find("P3MobileList")?;
        panel_children(&desktop_list)?.Clear()?;
        panel_children(&mobile_list)?.Clear()?;

        let mut filtered: Vec<MyDeviceInfo> =
            self.filtered_devices().into_iter().cloned().collect();
        filtered
            .sort_by(|a, b| compare_my_devices(a, b, local_id.as_deref(), &self.online_override));

        let empty = filtered.is_empty();
        self.set_visible("DevicesEmpty", empty)?;
        let (title, hint) = if self.devices.is_empty() {
            ("账号下暂无设备", "在本机或其他设备登录后，设备会出现在这里")
        } else {
            ("没有匹配的设备", "换个关键词，或清空搜索框")
        };
        self.label("DevicesEmptyTitle", title)?;
        self.label("DevicesEmptyHint", hint)?;

        let needs_local_wol_fallback = filtered.iter().any(|d| {
            let is_online = self
                .online_override
                .get(&d.device_id)
                .copied()
                .unwrap_or(d.online);
            !is_online && d.wol_capable && d.wol_reachable.is_none() && !d.last_lan_addrs.is_empty()
        });
        let local_ips = if needs_local_wol_fallback {
            super::power_ctrl::local_private_ipv4_addrs()
        } else {
            Vec::new()
        };

        let (desktops, mobiles): (Vec<MyDeviceInfo>, Vec<MyDeviceInfo>) =
            filtered.into_iter().partition(|d| !is_mobile_os(&d.os));

        self.set_visible("P3DesktopGroup", !desktops.is_empty())?;
        self.label("P3DesktopCount", &desktops.len().to_string())?;
        self.sync_p3_group_visual(false)?;
        let desktop_children = panel_children(&desktop_list)?;
        for device in &desktops {
            let row = self.build_p3_row(device, &local_id, &local_ips)?;
            desktop_children.Append(&as_ui_element(&row)?)?;
        }

        self.set_visible("P3MobileGroup", !mobiles.is_empty())?;
        self.label("P3MobileCount", &mobiles.len().to_string())?;
        self.sync_p3_group_visual(true)?;
        let mobile_children = panel_children(&mobile_list)?;
        for device in &mobiles {
            let row = self.build_p3_row(device, &local_id, &local_ips)?;
            mobile_children.Append(&as_ui_element(&row)?)?;
        }
        Ok(())
    }

    pub(crate) fn toggle_p3_group(&mut self, mobile_group: bool) -> Result<()> {
        if mobile_group {
            self.p3_mobile_expanded = !self.p3_mobile_expanded;
        } else {
            self.p3_desktop_expanded = !self.p3_desktop_expanded;
        }
        self.sync_p3_group_visual(mobile_group)
    }

    fn sync_p3_group_visual(&self, mobile_group: bool) -> Result<()> {
        let (expanded, list_name, chevron_name) = if mobile_group {
            (self.p3_mobile_expanded, "P3MobileList", "P3MobileChevron")
        } else {
            (
                self.p3_desktop_expanded,
                "P3DesktopList",
                "P3DesktopChevron",
            )
        };
        self.set_visible(list_name, expanded)?;
        self.set_icon(
            chevron_name,
            if expanded {
                "chevron-down"
            } else {
                "chevron-right"
            },
        )?;
        Ok(())
    }

    fn build_p3_row(
        &self,
        device: &MyDeviceInfo,
        local_id: &Option<String>,
        local_ips: &[String],
    ) -> Result<FrameworkElement> {
        let is_local = local_id.as_deref() == Some(device.device_id.as_str());
        let name = self.device_name_of(device);
        let online = self
            .online_override
            .get(&device.device_id)
            .copied()
            .unwrap_or(device.online);
        let lan = self.lan_codes.contains(&device.device_id);
        let can_enter = can_enter_device_control_page(device, is_local);
        let disabled_desktop =
            !is_local && !is_mobile_os(&device.os) && !device.allow_remote_control;

        let row = widgets::load_device_row()?;
        let name_text: TextBlock = row.FindName("RowName")?.cast()?;
        name_text.SetText(HSTRING::from(&name))?;
        let code_text: TextBlock = row.FindName("RowCode")?.cast()?;
        code_text.SetText(HSTRING::from(&server_config::format_device_id(
            &device.device_id,
        )))?;
        widgets::set_device_online(&row, online, lan, is_local)?;
        widgets::set_device_row_p3_meta(
            &row,
            os_icon_for(&device.os),
            disabled_desktop,
            can_enter,
            online && can_enter,
        )?;

        let controllers = self.controllers_of(device);
        let controlled = online && !controllers.is_empty();
        let badge: windows::UI::Xaml::Controls::Border = row.FindName("RowControlled")?.cast()?;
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
                windows::Foundation::PropertyValue::CreateString(HSTRING::from(format!(
                    "正在被 {who} 控制"
                )))?,
            )?;
        }

        let bind_btn = |row: &FrameworkElement, name: &str, action: Action| -> Result<()> {
            let sender = self.sender();
            let btn: ButtonBase = row.FindName(name)?.cast()?;
            btn.Click(RoutedEventHandler::new(move |_, _| {
                sender.send(Event::Click(action.clone()));
                Ok(())
            }))?;
            // 行整行可点时，行内按钮要把指针释放事件标记为已处理，
            // 否则点按钮也会冒泡到行上、把人带进控制页。
            let btn_el: windows::UI::Xaml::UIElement = btn.cast()?;
            btn_el.PointerReleased(windows::UI::Xaml::Input::PointerEventHandler::new(
                move |_, args| {
                    if let Some(args) = args {
                        args.SetHandled(true)?;
                    }
                    Ok(())
                },
            ))?;
            Ok(())
        };
        bind_btn(
            &row,
            "RowInfoBtn",
            Action::DeviceInfo(device.device_id.clone()),
        )?;
        // 本机行纯展示（对齐 UU 远程）：「更多」菜单里全是远端设备的操作，本机没有，
        // 只留「设备信息」。它也没有进入控制页的箭头（can_enter 已把 is_local 排除）。
        let more: windows::UI::Xaml::UIElement = row.FindName("RowMore")?.cast()?;
        more.SetVisibility(if is_local {
            windows::UI::Xaml::Visibility::Collapsed
        } else {
            windows::UI::Xaml::Visibility::Visible
        })?;
        bind_btn(
            &row,
            "RowEnter",
            Action::SidebarSelectDevice(device.device_id.clone()),
        )?;
        bind_btn(
            &row,
            "RowConnect",
            Action::DeviceConnect(device.device_id.clone()),
        )?;

        // 可进控制页的设备：整行可点（点空白处也进控制页），并接上悬停效果；
        // 本机行纯展示，不接悬停、整行不可点。
        if can_enter {
            widgets::bind_row_hover(&row)?;
            let sender = self.sender();
            let id = device.device_id.clone();
            let row_el: windows::UI::Xaml::UIElement = row.cast()?;
            row_el.PointerReleased(windows::UI::Xaml::Input::PointerEventHandler::new(
                move |_, args| {
                    if let Some(args) = args {
                        args.SetHandled(true)?;
                        sender.send(Event::Click(Action::SidebarSelectDevice(id.clone())));
                    }
                    Ok(())
                },
            ))?;
            // 「更多」没有走 bind_btn（Flyout 是 XAML 预置的），同样要阻断冒泡
            let more_el: windows::UI::Xaml::UIElement = row.FindName("RowMore")?.cast()?;
            more_el.PointerReleased(windows::UI::Xaml::Input::PointerEventHandler::new(
                move |_, args| {
                    if let Some(args) = args {
                        args.SetHandled(true)?;
                    }
                    Ok(())
                },
            ))?;
        }

        for (item_name, tab) in [
            ("RowFilesItem", 1u8),
            ("RowTerminalItem", 0u8),
            ("RowPortmapItem", 2u8),
        ] {
            if let Ok(item) = widgets::find_menu_item(&row, item_name) {
                as_ui_element(&item)?.SetVisibility(if online && can_enter {
                    windows::UI::Xaml::Visibility::Visible
                } else {
                    windows::UI::Xaml::Visibility::Collapsed
                })?;
                let sender = self.sender();
                let id = device.device_id.clone();
                item.Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::DeviceOpenTool(id.clone(), tab)));
                    Ok(())
                }))?;
            }
        }
        let favorite = self.history.lock().unwrap().is_favorite(&device.device_id);
        let (wol_ready, wol_hint) =
            super::power_ctrl::wol_reachability_for_device(device, online, false, local_ips);
        let wol_visible = !online && device.wol_capable;
        for (name, visible, label, action) in [
            (
                "RowInfoItem",
                true,
                None,
                Action::DeviceInfo(device.device_id.clone()),
            ),
            (
                "RowDisconnectItem",
                controlled,
                None,
                Action::DeviceDisconnect(device.device_id.clone()),
            ),
            (
                "RowFavItem",
                true,
                Some(if favorite { "取消收藏" } else { "收藏" }),
                Action::DeviceToggleFav(device.device_id.clone()),
            ),
            (
                "RowRenameItem",
                true,
                None,
                Action::DeviceRename(device.device_id.clone()),
            ),
            (
                "RowWolItem",
                wol_visible,
                Some("远程唤醒 (WOL)"),
                Action::WolWake(device.device_id.clone()),
            ),
            (
                "RowUnbindItem",
                !is_local,
                None,
                Action::DeviceUnbind(device.device_id.clone()),
            ),
        ] {
            let item = widgets::find_menu_item(&row, name)?;
            let item_el = as_ui_element(&item)?;
            item_el.SetVisibility(if visible {
                windows::UI::Xaml::Visibility::Visible
            } else {
                windows::UI::Xaml::Visibility::Collapsed
            })?;
            if name == "RowWolItem" {
                if let Ok(ctrl) = item.cast::<windows::UI::Xaml::Controls::Control>() {
                    let _ = ctrl.SetIsEnabled(wol_ready);
                }
                if let Some(tip) = wol_hint {
                    if let Ok(val) =
                        windows::Foundation::PropertyValue::CreateString(HSTRING::from(tip))
                    {
                        let _ = ToolTipService::SetToolTip(&item_el, val);
                    }
                } else {
                    let _ = ToolTipService::SetToolTip(&item_el, None);
                }
            }
            if let Some(text) = label {
                item.SetText(HSTRING::from(text))?;
            }
            let sender = self.sender();
            item.Click(RoutedEventHandler::new(move |_, _| {
                sender.send(Event::Click(action.clone()));
                Ok(())
            }))?;
        }
        Ok(row)
    }

    /// 渲染 P1 单设备详情与控制主面（标题栏上下文 + 被控横幅 + 壁纸预览卡 + 5 工具条）。
    pub(crate) fn render_p1(&mut self) -> Result<()> {
        if self.page != Page::DeviceDetail {
            return Ok(());
        }
        let Some(device_id) = self.p1_device_id.clone() else {
            return self.show_page(Page::Devices);
        };
        let Some(device) = self
            .devices
            .iter()
            .find(|d| d.device_id == device_id)
            .cloned()
        else {
            self.p1_device_id = None;
            return self.show_page(Page::Devices);
        };
        let local_id = self.auth.server_config().cached_device_id;
        let is_local = local_id.as_deref() == Some(device.device_id.as_str());
        if !can_enter_device_control_page(&device, is_local) {
            self.p1_device_id = None;
            return self.show_page(Page::Devices);
        }

        let online = self
            .online_override
            .get(&device.device_id)
            .copied()
            .unwrap_or(device.online);
        let name = self.device_name_of(&device);

        // 标题栏上下文（深炭黑胶囊 + 在线绿点/离线灰点 + 设备名 + 版本胶囊，对齐 macOS）
        self.label("P1TitleName", &name)?;
        self.label("P1TitleStatus", if online { "在线" } else { "离线" })?;
        if let Some(dot) = self.find_opt::<windows::UI::Xaml::Shapes::Ellipse>("P1TitleDot") {
            let _ = dot
                .cast::<windows::UI::Xaml::Shapes::Shape>()?
                .SetFill(&widgets::solid_brush(if online {
                    "#23C343"
                } else {
                    "#B4B9C4"
                })?);
        }
        if let Some(pill) = self.find_opt::<windows::UI::Xaml::Controls::Border>("P1TitlePill") {
            let _ = pill.SetBackground(&widgets::solid_brush("#1D2129")?);
        }
        if let Some(lbl) = self.find_opt::<TextBlock>("P1TitleStatus") {
            let _ = lbl.SetForeground(&widgets::solid_brush("#FFFFFF")?);
        }
        let ver = device.app_version.trim();
        self.set_visible("P1TitleVerPill", !ver.is_empty())?;
        if !ver.is_empty() {
            self.label("P1TitleVer", &format!("v{ver}"))?;
        }

        // 被控端多人接入横幅与控制端详情列表
        let controllers = if online {
            self.controllers_of(&device).to_vec()
        } else {
            Vec::new()
        };
        let banner_visible = !controllers.is_empty();
        self.set_visible("P1BannerWrap", banner_visible)?;
        if !banner_visible {
            self.p1_banner_expanded = false;
            let _ = self.set_visible("P1ControllersPanel", false);
        } else {
            self.label(
                "P1BannerText",
                &format!("当前有 {} 台设备正在控制此设备", controllers.len()),
            )?;
            self.label(
                "P1BannerToggleLabel",
                if self.p1_banner_expanded {
                    "收起"
                } else {
                    "详情"
                },
            )?;
            self.set_icon(
                "P1BannerChevron",
                if self.p1_banner_expanded {
                    "chevron-down"
                } else {
                    "chevron-right"
                },
            )?;
            if let Some(btn) =
                self.find_opt::<windows::UI::Xaml::Controls::Control>("P1BannerDisconnectAll")
            {
                let _ = btn.SetIsEnabled(!self.p1_disconnect_busy);
            }
            self.set_visible("P1ControllersPanel", self.p1_banner_expanded)?;
            if self.p1_banner_expanded {
                let panel: StackPanel = self.find("P1ControllersPanel")?;
                let children = panel_children(&panel)?;
                children.Clear()?;
                for ctrl in &controllers {
                    let ctrl_name = controller_display_name(
                        &ctrl.controller_device_name,
                        &ctrl.controller_device_id,
                        "控制端设备",
                    );
                    let (row_el, btn) = widgets::p1_controller_row(
                        os_icon_for(&ctrl.controller_os),
                        &ctrl_name,
                        ctrl.is_owner,
                        controller_mode_label(&ctrl.mode),
                        self.p1_disconnect_busy,
                    )?;
                    let sender = self.sender();
                    let did = device.device_id.clone();
                    let cid = ctrl.controller_device_id.clone();
                    let sid = ctrl.session_id.clone();
                    btn.Click(RoutedEventHandler::new(move |_, _| {
                        sender.send(Event::Click(Action::P1DisconnectController(
                            did.clone(),
                            cid.clone(),
                            sid.clone(),
                        )));
                        Ok(())
                    }))?;
                    children.Append(&as_ui_element(&row_el)?)?;
                }
            }
        }

        // 中央桌面预览卡：壁纸快照 + Watermark + 状态按钮
        let snapshot_rec = self
            .prefs
            .lock()
            .unwrap()
            .device_snapshots
            .get(&device.device_id)
            .cloned();
        let wallpaper_file = snapshot_rec
            .as_ref()
            .and_then(|rec| rec.wallpaper_file.as_deref())
            .filter(|f| !f.is_empty());
        let has_snapshot = snapshot_rec.is_some();
        let mut wallpaper_loaded = false;
        if let Some(file) = wallpaper_file {
            let cache_key = (device.device_id.clone(), file.to_string());
            if self.p1_wallpaper_key.as_ref() != Some(&cache_key) {
                let path = rc_client_core::app_prefs::default_wallpapers_dir().join(file);
                if let Ok(bytes) = std::fs::read(&path) {
                    if let Some(bmp) = crate::ui::brand::decode_image_bitmap(&bytes) {
                        if let Ok(src) = bmp.cast::<windows::UI::Xaml::Media::ImageSource>() {
                            if let Some(img) = self
                                .find_opt::<windows::UI::Xaml::Controls::Image>("P1WallpaperImage")
                            {
                                let _ = img.SetSource(&src);
                            }
                            self.p1_wallpaper_key = Some(cache_key);
                            wallpaper_loaded = true;
                        }
                    }
                }
            } else {
                wallpaper_loaded = true;
            }
        } else {
            self.p1_wallpaper_key = None;
            // 没有壁纸截图：铺一张内置默认背景（按设备码确定性分配，同一设备每次
            // 同一张）。离线态由灰罩层（P1OfflineTint）统一表达，默认图与真实
            // 截图同一套处理，不再单独维护灰度版素材。
            let default_key = (device.device_id.clone(), "default".into());
            if self.p1_wallpaper_key.as_ref() != Some(&default_key) {
                let bytes = crate::ui::default_backgrounds::default_background_for_device(
                    &device.device_id,
                );
                if let Some(bmp) = crate::ui::brand::decode_image_bitmap(bytes) {
                    if let Ok(src) = bmp.cast::<windows::UI::Xaml::Media::ImageSource>() {
                        if let Some(img) =
                            self.find_opt::<windows::UI::Xaml::Controls::Image>("P1WallpaperImage")
                        {
                            let _ = img.SetSource(&src);
                            self.p1_wallpaper_key = Some(default_key);
                            wallpaper_loaded = true;
                        }
                    }
                }
            } else {
                wallpaper_loaded = true;
            }
        }
        self.set_visible("P1WallpaperImage", wallpaper_loaded)?;
        // 离线时的灰罩层：默认图与真实截图同一套处理
        self.set_visible("P1OfflineTint", !online && wallpaper_loaded)?;

        let has_desktop_session = self.session.as_ref().is_some_and(|s| {
            s.target_id == device.device_id
                && s.handle.is_running()
                && !s.tools_only
                && self.session_host.is_some()
        });
        let has_tools_session = self.session.as_ref().is_some_and(|s| {
            s.target_id == device.device_id
                && s.handle.is_running()
                && (s.tools_only || self.session_host.is_none())
        });
        let has_active_session = has_desktop_session || has_tools_session;
        let wol_inflight = self.wol_inflight.contains(&device.device_id);

        self.set_icon_styled("P1PreviewIcon", os_icon_for(&device.os))?;
        self.set_visible("P1PreviewIconBadge", !wallpaper_loaded)?;
        // 离线的设备：预览台中央只给一枚「已离线」标签——不显示名字水印、
        // 连接提示与「进入桌面」（点了也连不上）；能远程唤醒的设备保留唤醒按钮。
        self.set_visible("P1OfflineBadge", !online)?;
        let show_stage_text = online || has_active_session;
        // 设备名水印是白色的，只在壁纸图上显示；浅色预览台上不出现
        self.set_visible("P1Watermark", wallpaper_loaded && show_stage_text)?;
        self.label("P1Watermark", &name)?;
        let hint = if has_desktop_session {
            "远程桌面连接运行中"
        } else if has_tools_session {
            "远程终端 / 工具通道运行中"
        } else if !has_snapshot {
            "尚未连接过该设备"
        } else if !online {
            "设备当前离线"
        } else {
            "最近已连接"
        };
        self.label("P1PreviewHint", hint)?;
        self.set_visible("P1PreviewHint", show_stage_text)?;
        self.set_visible("P1SessionActiveBadge", has_desktop_session)?;
        let local_ips = if device.wol_reachable.is_none() && !device.last_lan_addrs.is_empty() {
            super::power_ctrl::local_private_ipv4_addrs()
        } else {
            Vec::new()
        };
        let (wol_ready, wol_hint) = super::power_ctrl::wol_reachability_for_device(
            &device,
            online,
            has_active_session,
            &local_ips,
        );
        let show_wol = !online && !has_active_session && device.wol_capable;
        self.set_visible(
            "P1EnterDesktopBtn",
            (online || has_tools_session) && !has_desktop_session && !show_wol,
        )?;
        self.set_enabled("P1EnterDesktopBtn", online || has_tools_session)?;
        self.set_visible("P1FocusSessionBtn", has_desktop_session)?;
        self.set_visible("P1WolBtn", show_wol)?;
        if show_wol {
            if let Some(btn) = self.find_opt::<windows::UI::Xaml::Controls::Control>("P1WolBtn") {
                let _ = btn.SetIsEnabled(!wol_inflight && wol_ready);
            }
            if let Some(btn) =
                self.find_opt::<windows::UI::Xaml::Controls::ContentControl>("P1WolBtn")
            {
                let label = if wol_inflight {
                    "唤醒中…"
                } else if !wol_ready {
                    "暂不可唤醒"
                } else {
                    "唤醒此设备"
                };
                let _ = btn.SetContent(&windows::Foundation::PropertyValue::CreateString(
                    HSTRING::from(label),
                )?);
            }
            let _ = self.tooltip("P1WolBtn", wol_hint.unwrap_or(""));
        }

        // 底部工具条：4 个通用槽位填「更多工具」排序的前四名（内容与置灰都在
        // Toolbar::sync 里，失败只记日志、不打断本页渲染）；⋯ 常可用。
        self.chrome.more_tools_ctx = Some(self.more_tools_ctx_for(&device));
        self.set_enabled("P1ToolMore", true)?;
        self.sync_p1_toolbar_order();
        Ok(())
    }

    /// 按搜索框过滤后的设备（见 [`device_matches`]）。
    pub(crate) fn filtered_devices(&self) -> Vec<&MyDeviceInfo> {
        let filter = self.device_filter.trim().to_lowercase();
        let digits = filter.replace(' ', "");
        self.devices
            .iter()
            .filter(|device| {
                device_matches(
                    &self.device_name_of(device),
                    &device.device_id,
                    &filter,
                    &digits,
                )
            })
            .collect()
    }

    pub(crate) fn device_name_of(&self, device: &MyDeviceInfo) -> String {
        let alias = device.alias.trim();
        if !alias.is_empty() {
            alias.to_string()
        } else {
            let host = device.hostname.trim();
            if host.is_empty() {
                device.device_id.clone()
            } else {
                host.to_string()
            }
        }
    }

    /// 渲染侧栏「我的设备」动态设备行（按在线优先与最后在线排序，仅保留可进 P1 控制页的远端设备）。
    pub(crate) fn render_sidebar_devices(&self) -> Result<()> {
        let Some(host) = self.find_opt::<StackPanel>("SidebarDeviceRows") else {
            return Ok(());
        };
        let children = panel_children(&host)?;
        children.Clear()?;
        let local_id = self.auth.server_config().cached_device_id;
        let mut eligible: Vec<&MyDeviceInfo> = self
            .devices
            .iter()
            .filter(|d| {
                let is_local = local_id.as_deref() == Some(d.device_id.as_str());
                can_enter_device_control_page(d, is_local)
            })
            .collect();
        eligible
            .sort_by(|a, b| compare_my_devices(a, b, local_id.as_deref(), &self.online_override));
        for device in eligible {
            let online = self
                .online_override
                .get(&device.device_id)
                .copied()
                .unwrap_or(device.online);
            let name = self.device_name_of(device);
            let formatted = server_config::format_device_id(&device.device_id);
            let tip = format!("{name} ({formatted})");
            let count = if online {
                self.controllers_of(device).len()
            } else {
                0
            };
            let selected = self.page == Page::DeviceDetail
                && self.p1_device_id.as_deref() == Some(device.device_id.as_str());
            let (row, toggle) = widgets::sidebar_device_row(
                &name,
                &tip,
                os_icon_for(&device.os),
                online,
                count,
                selected,
            )?;
            let sender = self.sender();
            let id = device.device_id.clone();
            toggle
                .cast::<ButtonBase>()?
                .Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::SidebarSelectDevice(id.clone())));
                    Ok(())
                }))?;
            children.Append(&as_ui_element(&row)?)?;
        }
        Ok(())
    }

    /// 切换侧栏分组折叠状态，并更新右侧箭头指示。
    pub(crate) fn toggle_sidebar_group(&mut self, assist_group: bool) -> Result<()> {
        let expanded = if assist_group {
            self.sidebar_assist_expanded = !self.sidebar_assist_expanded;
            self.sidebar_assist_expanded
        } else {
            self.sidebar_devices_expanded = !self.sidebar_devices_expanded;
            self.sidebar_devices_expanded
        };
        let (host_name, chevron_name) = if assist_group {
            ("SidebarAssistHost", "SidebarAssistChevron")
        } else {
            ("SidebarDevicesHost", "SidebarDevicesChevron")
        };
        self.set_visible(host_name, expanded)?;
        self.set_icon(
            chevron_name,
            if expanded {
                "chevron-down"
            } else {
                "chevron-right"
            },
        )?;
        Ok(())
    }

    /// 重绘全局「本机被控中」横幅及可展开控制端详情抽屉。
    pub(crate) fn render_host_banner(&mut self) -> Result<()> {
        let controllers = self.effective_host_controllers().to_vec();
        let active = self.logged_in && self.effective_host_session_active();
        self.set_visible("HostBanner", active)?;
        if !active {
            self.host_banner_expanded = false;
            self.host_banner_disconnect_busy = false;
            self.controller_fallback_tick = None;
            self.host_banner_timers.clear();
            let _ = self.set_visible("HostBannerDrawer", false);
            return Ok(());
        }

        let count = controllers.len().max(1);
        self.label("BannerSub", &format!("当前有 {count} 台设备正在控制此电脑"))?;
        self.label(
            "BannerExpandLabel",
            if self.host_banner_expanded {
                "收起"
            } else {
                "详情"
            },
        )?;
        self.set_icon(
            "BannerExpandChevron",
            if self.host_banner_expanded {
                "chevron-down"
            } else {
                "chevron-right"
            },
        )?;
        if let Some(btn) = self.find_opt::<windows::UI::Xaml::Controls::Control>("BannerDisconnect")
        {
            btn.SetIsEnabled(!self.host_banner_disconnect_busy)?;
        }
        if let Some(btn) =
            self.find_opt::<windows::UI::Xaml::Controls::ContentControl>("BannerDisconnect")
        {
            let label = if self.host_banner_disconnect_busy {
                "断开中…"
            } else {
                "断开所有远控"
            };
            btn.SetContent(&windows::Foundation::PropertyValue::CreateString(
                HSTRING::from(label),
            )?)?;
        }

        self.set_visible("HostBannerDrawer", self.host_banner_expanded)?;
        self.host_banner_timers.clear();
        if self.host_banner_expanded {
            let groups_panel: StackPanel = self.find("HostBannerGroups")?;
            let children = panel_children(&groups_panel)?;
            children.Clear()?;
            let now_ms = current_unix_ms();
            let owner_items: Vec<_> = controllers.iter().filter(|c| c.is_owner).collect();
            let assist_items: Vec<_> = controllers.iter().filter(|c| !c.is_owner).collect();
            for (title, list) in [("本账号设备", owner_items), ("远程协助设备", assist_items)]
            {
                if list.is_empty() {
                    continue;
                }
                let (group_el, items_panel) = widgets::controller_group(title)?;
                let item_children = panel_children(&items_panel)?;
                for session in list {
                    let display_name = controller_display_name(
                        &session.controller_device_name,
                        &session.controller_device_id,
                        "远端控制设备",
                    );
                    let prefix = format!("{} | 连接时长 ", controller_mode_label(&session.mode));
                    let elapsed = format_duration_ms(session.connected_at_ms, now_ms);
                    let meta = format!("{prefix}{elapsed}");
                    let (card_el, meta_block, btn) = widgets::controller_card(
                        os_icon_for(&session.controller_os),
                        &display_name,
                        &meta,
                        self.host_banner_disconnect_busy,
                    )?;
                    self.host_banner_timers
                        .push((session.connected_at_ms, prefix, meta_block));
                    let sender = self.sender();
                    let sid = session.session_id.clone();
                    btn.Click(RoutedEventHandler::new(move |_, _| {
                        sender.send(Event::Click(Action::BannerDisconnectSession(sid.clone())));
                        Ok(())
                    }))?;
                    item_children.Append(&as_ui_element(&card_el)?)?;
                }
                children.Append(&as_ui_element(&group_el)?)?;
            }
        }
        self.tick_host_banner_timers();
        Ok(())
    }

    /// 每秒刷新一次主横幅计时器及抽屉内每个控制端的已连接时长。
    pub(crate) fn tick_host_banner_timers(&self) {
        let now_ms = current_unix_ms();
        let controllers = self.effective_host_controllers();
        let earliest = controllers
            .iter()
            .filter_map(|c| (c.connected_at_ms > 0).then_some(c.connected_at_ms))
            .min();
        let top_text = match earliest {
            Some(ts) => format_duration_ms(ts, now_ms),
            None => {
                let secs = (self.tick.saturating_sub(self.host_session_start_tick)) * 50 / 1000;
                format!(
                    "{:02}:{:02}:{:02}",
                    secs / 3600,
                    (secs % 3600) / 60,
                    secs % 60
                )
            }
        };
        let _ = self.label("BannerTimer", &top_text);
        for (connected_at_ms, prefix, block) in &self.host_banner_timers {
            let text = format!("{prefix}{}", format_duration_ms(*connected_at_ms, now_ms));
            let _ = block.SetText(HSTRING::from(text));
        }
    }
}

pub(crate) fn is_mobile_os(os: &str) -> bool {
    let lower = os.to_ascii_lowercase();
    lower.contains("android")
        || lower.contains("ios")
        || lower.contains("iphone")
        || lower.contains("ipad")
        || lower.contains("harmony")
}

/// 严格判断一台设备是否允许进入 P1 单设备控制页（本机及未开启允许被控的设备一律禁止跳转）。
pub(crate) fn can_enter_device_control_page(device: &MyDeviceInfo, is_local: bool) -> bool {
    !is_local && device.allow_remote_control
}

/// 登录后/刷新列表后选择默认首屏落地设备（在线优先，其次首台可控远端设备）。
pub(crate) fn find_preferred_sidebar_device<'a>(
    devices: &'a [MyDeviceInfo],
    local_id: Option<&str>,
    online_override: &std::collections::HashMap<String, bool>,
) -> Option<&'a MyDeviceInfo> {
    let mut eligible: Vec<&MyDeviceInfo> = devices
        .iter()
        .filter(|d| can_enter_device_control_page(d, local_id == Some(d.device_id.as_str())))
        .collect();
    eligible.sort_by(|a, b| compare_my_devices(a, b, local_id, online_override));
    eligible.into_iter().next()
}

/// 对齐 macOS 设备排序口径：在线优先 → 本机优先 → 最近在线时间降序 → 设备码升序。
pub(crate) fn compare_my_devices(
    a: &MyDeviceInfo,
    b: &MyDeviceInfo,
    local_id: Option<&str>,
    online_override: &std::collections::HashMap<String, bool>,
) -> std::cmp::Ordering {
    let a_on = online_override
        .get(&a.device_id)
        .copied()
        .unwrap_or(a.online);
    let b_on = online_override
        .get(&b.device_id)
        .copied()
        .unwrap_or(b.online);
    let a_local = local_id == Some(a.device_id.as_str());
    let b_local = local_id == Some(b.device_id.as_str());
    b_on.cmp(&a_on)
        .then_with(|| b_local.cmp(&a_local))
        .then_with(|| b.last_seen_at.cmp(&a.last_seen_at))
        .then_with(|| a.device_id.cmp(&b.device_id))
}

/// 按设备系统选图标（对齐 macOS 的 6 档口径）：Windows / macOS / Android 用实心品牌标，
/// 平板、手机、其它用线性设备形态图标。
///
/// Darwin 含 "win"，所以先判 macOS 再判 Windows。
pub(crate) fn os_icon_for(os: &str) -> &'static str {
    let lower = os.to_ascii_lowercase();
    if lower.contains("mac") || lower.contains("darwin") || lower.contains("apple") {
        "os-macos"
    } else if lower.contains("win") {
        "os-windows"
    } else if lower.contains("android") || lower.contains("harmony") {
        "os-android"
    } else if lower.contains("ipad") || lower.contains("tablet") {
        "tablet"
    } else if lower.contains("ios") || lower.contains("iphone") {
        "smartphone"
    } else {
        "laptop"
    }
}

#[cfg(test)]
mod icon_tests {
    use super::*;

    #[test]
    fn os_icons_match_the_macos_rules() {
        assert_eq!(os_icon_for("Windows 11"), "os-windows");
        assert_eq!(os_icon_for("windows"), "os-windows");
        assert_eq!(os_icon_for("macOS 15"), "os-macos");
        assert_eq!(os_icon_for("Darwin 24"), "os-macos");
        assert_eq!(os_icon_for("Android 15"), "os-android");
        assert_eq!(os_icon_for("HarmonyOS"), "os-android");
        assert_eq!(os_icon_for("iPadOS"), "tablet");
        assert_eq!(os_icon_for("iOS 18"), "smartphone");
        assert_eq!(os_icon_for("iPhone"), "smartphone");
        assert_eq!(os_icon_for("Linux"), "laptop");
        assert_eq!(os_icon_for(""), "laptop");
    }

    #[test]
    fn every_os_icon_exists_in_the_table() {
        for os in ["Windows", "macOS", "Android", "iPadOS", "iOS", "Linux", ""] {
            let icon = os_icon_for(os);
            assert!(
                crate::ui::icons::geometry(icon).is_some(),
                "{os} → {icon} 不在图标表里"
            );
        }
    }
}

fn controller_display_name(name: &str, device_id: &str, fallback: &str) -> String {
    let name = name.trim();
    if !name.is_empty() {
        return name.to_string();
    }
    let id = device_id.trim();
    if !id.is_empty() {
        return server_config::format_device_id(id);
    }
    fallback.to_string()
}

fn controller_mode_label(mode: &str) -> &'static str {
    match mode {
        "watch_only" => "观看模式",
        "tools" => "工具连接",
        _ => "远程控制",
    }
}

fn current_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn format_duration_ms(connected_at_ms: u64, now_ms: u64) -> String {
    if connected_at_ms == 0 {
        return "00:00:00".to_string();
    }
    let secs = now_ms.saturating_sub(connected_at_ms) / 1000;
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// 设备是否命中搜索关键词：设备名或设备码包含关键词，不分大小写；空关键词全部命中。
///
/// `filter` 是小写后的关键词，`digits` 是去掉空格的那一份：设备码在界面上是按
/// `419 450 905` 分组显示的，照着这个样子输入也要能搜到 `419450905`。
fn device_matches(name: &str, device_id: &str, filter: &str, digits: &str) -> bool {
    if filter.is_empty() {
        return true;
    }
    name.to_lowercase().contains(filter) || device_id.contains(digits)
}

#[cfg(test)]
mod tests {
    use super::device_matches;

    fn hits(filter: &str) -> bool {
        let filter = filter.trim().to_lowercase();
        device_matches("LUOXIAO-PC", "419450905", &filter, &filter.replace(' ', ""))
    }

    #[test]
    fn search_ignores_case_and_code_grouping() {
        assert!(hits("luoxiao"), "设备名不分大小写");
        assert!(hits("PC"), "设备名的一部分");
        assert!(hits("419 450"), "照界面上的分组写法搜设备码");
        assert!(hits("419450"), "连着写也行");
        assert!(hits("450 905"), "设备码的任意一段");
        assert!(hits(""), "空关键词显示全部");
        assert!(hits("   "), "只有空格也算空");
        assert!(!hits("zzz"), "不沾边的关键词不命中");
    }

    fn fake_device(
        id: &str,
        os: &str,
        online: bool,
        allow_remote_control: bool,
        last_seen_at: &str,
    ) -> rc_client_core::auth_client::MyDeviceInfo {
        rc_client_core::auth_client::MyDeviceInfo {
            device_id: id.to_string(),
            formatted_id: super::server_config::format_device_id(id),
            hostname: format!("host-{id}"),
            alias: String::new(),
            os: os.to_string(),
            os_version: String::new(),
            arch: String::new(),
            app_version: "0.2.42".to_string(),
            cpu_model: String::new(),
            gpu_model: String::new(),
            total_memory_mb: 0,
            mac_address: String::new(),
            device_pubkey: String::new(),
            allow_remote_assist: false,
            online,
            in_session: false,
            disabled: false,
            bound_at: None,
            last_seen_at: Some(last_seen_at.to_string()),
            wol_capable: true,
            allow_remote_control,
            active_controllers: Vec::new(),
            ..Default::default()
        }
    }

    #[test]
    fn no_jump_guard_and_preferred_sidebar_device_match_macos_policy() {
        let local = fake_device("111111111", "windows", true, true, "2026-12-03T10:00:00Z");
        let disabled = fake_device("222222222", "macos", true, false, "2026-12-03T11:00:00Z");
        let phone = fake_device("333333333", "ios", true, false, "2026-12-03T12:00:00Z");
        let offline_pc = fake_device("444444444", "windows", false, true, "2026-12-03T09:00:00Z");
        let online_pc = fake_device("555555555", "macos", true, true, "2026-12-03T08:00:00Z");

        assert!(!super::can_enter_device_control_page(&local, true));
        assert!(!super::can_enter_device_control_page(&disabled, false));
        assert!(!super::can_enter_device_control_page(&phone, false));
        assert!(super::can_enter_device_control_page(&offline_pc, false));
        assert!(super::can_enter_device_control_page(&online_pc, false));

        let overrides = std::collections::HashMap::new();
        let all_devices = [
            local.clone(),
            disabled.clone(),
            phone.clone(),
            offline_pc.clone(),
            online_pc.clone(),
        ];
        let picked =
            super::find_preferred_sidebar_device(&all_devices, Some("111111111"), &overrides)
                .expect("应选中在线远端计算机");
        assert_eq!(picked.device_id, "555555555");

        let blocked_devices = [local, disabled, phone];
        let only_blocked =
            super::find_preferred_sidebar_device(&blocked_devices, Some("111111111"), &overrides);
        assert!(only_blocked.is_none());
    }
}
