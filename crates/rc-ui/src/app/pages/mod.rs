//! 页面子模块：各页面行为与渲染（`impl App` 跨文件分块）。
//!
//! 另有两块不属于单个页面：[`chrome`]（标题栏、弹窗、轻提示）与
//! [`client_lock`]（客户端安全锁定的流程）。

pub mod assist;
pub mod chrome;
pub mod client_lock;
pub mod desktop_auto_unlock;
pub mod devices;
pub mod favorites;
pub mod gpu_settings;
pub mod log_settings;
pub mod login;
pub mod power_ctrl;
pub mod proxy_sync;
pub mod reconnect_events;
pub mod remote_update;
pub mod session_chrome;
pub mod session_privacy;
pub mod session_view;
pub mod settings_page;
pub mod terminal;
pub mod terminal_view;
pub mod tools;
pub mod tools_files;
pub mod tools_portmap;

use windows::UI::Xaml::Controls::Primitives::ToggleButton;

use super::actions::set_checked;
use super::actions::Page;
use super::App;
use windows::core::Result;

impl App {
    pub(crate) fn show_page(&mut self, page: Page) -> Result<()> {
        if page != Page::DeviceDetail {
            self.sidebar_selected_device = None;
        }
        let is_detail = page == Page::DeviceDetail;
        self.set_visible("DeviceDetailPage", is_detail)?;
        self.set_visible("DevicesPage", page == Page::Devices)?;
        self.set_visible("AssistPage", page == Page::Assist)?;
        self.set_visible("FavoritesPage", page == Page::Favorites)?;
        self.set_visible("SettingsPage", page == Page::Settings)?;
        // 页面标题在页面自己内部（详情页是设备名胶囊），顶栏不再重复小标题
        self.page = page;
        self.select_nav(page)?;
        let _ = self.render_sidebar_devices();
        if is_detail {
            self.render_p1()?;
        }
        if page == Page::Devices {
            self.render_devices()?;
        }
        if page == Page::Favorites {
            self.render_favorites()?;
        }
        if page == Page::Assist {
            self.sync_connect_enabled(true)?;
            self.render_p2_session_bar()?;
            self.render_p2_lan_sub()?;
            self.render_history()?;
        }
        if page == Page::Settings {
            self.settings_tab_current()?;
            self.sync_gpu_settings_ui()?;
            if self.chrome.settings_tab.get().unwrap_or(0) == 0 {
                self.trigger_vdd_status_probe(false);
            }
        }
        // 切到哪个页面，哪个页面淡入
        let root = match page {
            Page::DeviceDetail => "DeviceDetailPage",
            Page::Devices => "DevicesPage",
            Page::Assist => "AssistPage",
            Page::Favorites => "FavoritesPage",
            Page::Settings => "SettingsPage",
        };
        self.play_enter(root);
        Ok(())
    }

    pub(crate) fn select_nav(&self, page: Page) -> Result<()> {
        let show_all_selected = page == Page::Devices;
        for (name, checked) in [
            ("NavDevices", show_all_selected),
            ("NavAssist", page == Page::Assist),
            ("NavFavorites", page == Page::Favorites),
            // Session / Settings / P1 设备详情不激活固定侧栏项
        ] {
            if let Some(button) = self.find_opt::<ToggleButton>(name) {
                set_checked(&button, checked)?;
            }
        }
        self.paint_nav_icons(page)
    }
}
