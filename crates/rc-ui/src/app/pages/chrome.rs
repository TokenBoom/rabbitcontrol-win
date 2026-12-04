//! 主窗口的「外壳」：标题栏按钮与「更多」菜单、模态框、轻提示、导航高亮。
//!
//! 这些不属于任何一个页面（账号、更新、关于横跨所有页面），单独成一块。
//! 安全锁定的流程在 [`super::client_lock`]，只借用这里的模态框和轻提示。

use std::thread;

use super::super::{actions::*, App};
use windows::core::{Interface, Result};

use windows::UI::Text::FontWeights;
use windows::UI::Xaml::Controls::{Border, Image, MenuFlyoutItem, PasswordBox, TextBlock};
use windows::UI::Xaml::Media::Animation::Storyboard;
use windows::UI::Xaml::RoutedEventHandler;

use rc_client_core::ui_error::{ErrorPresentation, UiError};

use crate::biz::update_check::{self, UpdateCheck};

/// 结构化错误的一句话文案（标题 + 恢复建议），与认证错误同一口径。
fn ui_error_text(ui: &UiError) -> String {
    rc_appcore::auth_text::ui_error_text(ui)
}
use crate::ui::widgets;

/// 顶部轻提示显示这么多个 tick（50ms 一个）后消失。
const TOAST_TICKS: u64 = 60;

/// 导航项视觉联动色值（对齐 macOS 图标方块与文字高亮）。
const NAV_ICON_ACTIVE: &str = "#FFFFFF";
const NAV_ICON_IDLE: &str = "#6E7685";
const NAV_BOX_ACTIVE: &str = "#3370FF";
const NAV_BOX_IDLE: &str = "#FFFFFF";
const NAV_BOX_BORDER_ACTIVE: &str = "#00000000";
const NAV_BOX_BORDER_IDLE: &str = "#E5E7EB";
const NAV_TEXT_ACTIVE: &str = "#3370FF";
const NAV_TEXT_IDLE: &str = "#1D2129";

/// 当前打开的模态框。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Modal {
    Account,
    ChangePassword,
    Update,
    LockSetup,
    LockUnlock,
    About,
    /// 结构化错误的提示框（core 错误目录标为「弹窗」的错误）。
    Notice,
    /// 接管确认：要连的设备正被别的设备控制着（流程在 [`super::session_view`]）。
    Takeover,
    /// 设备信息：硬件、系统版本、正在控制它的设备。
    DeviceInfo,
    /// 移除设备二次确认弹窗。
    RemoveConfirm,
    /// O1 更多工具弹窗（单设备控制快捷菜单）。
    MoreTools,
}

/// 模态框的面板与它的名字（XAML 里同名的 `StackPanel`）。
const MODAL_PANELS: [(&str, Modal); 11] = [
    ("ModalAccount", Modal::Account),
    ("ModalChangePassword", Modal::ChangePassword),
    ("ModalUpdate", Modal::Update),
    ("ModalLockSetup", Modal::LockSetup),
    ("ModalLockUnlock", Modal::LockUnlock),
    ("ModalAbout", Modal::About),
    ("ModalNotice", Modal::Notice),
    ("ModalTakeover", Modal::Takeover),
    ("ModalDeviceInfo", Modal::DeviceInfo),
    ("ModalRemoveConfirm", Modal::RemoveConfirm),
    ("ModalMoreTools", Modal::MoreTools),
];

/// 关模态框时顺手清空的密码框（不清的话下次打开还留着上次输到一半的）。
const MODAL_SECRETS: [&str; 6] = [
    "PasswordCurrent",
    "PasswordNew",
    "PasswordNewConfirm",
    "LockKeyInput",
    "LockKeyConfirm",
    "LockUnlockInput",
];

/// 更新弹窗此刻要显示的内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UpdateView {
    /// 正在检查。
    Checking,
    /// 有新版本。
    Found(UpdateCheck),
    /// 检查完了但没什么可更新的（已是最新 / 尚无发布版本）。
    Message(String),
    /// 没检查成（网络、限流…），可以重试。
    Failed(String),
}

/// 外壳状态。
#[derive(Debug, Default)]
pub(crate) struct Chrome {
    /// 当前打开的模态框；`None` = 没有弹窗。
    pub modal: Option<Modal>,
    /// 轻提示到点收起的 tick。
    pub toast_until: Option<u64>,
    /// 轻提示正在淡出：淡完由完成事件收起；期间来了新的提示就重新落下。
    pub toast_fading: bool,
    /// 设置页上一次显示的选项卡（选项卡真的换了才播入场动效）。
    pub settings_tab: std::cell::Cell<Option<u8>>,
    /// 主界面自己的偏好（自动检查更新等）。
    pub local_prefs: crate::biz::local_prefs::LocalPrefs,
    /// 最近一次更新检查的结果：有新版本时提醒按钮常驻，弹窗二次打开直接用它。
    pub update: Option<UpdateView>,
}

impl App {
    /// 标题栏、弹窗、导航之外的那些接线（页面自己的在各自的模块里）。
    pub(crate) fn wire_chrome(&mut self) -> Result<()> {
        self.click("TitleAccount", Action::OpenAccount)?;
        self.click("TitleUpdate", Action::OpenUpdate)?;
        self.click("TitleCopyWindow", Action::PlaceholderToast("功能开发中"))?;
        self.click("TitleBell", Action::PlaceholderToast("功能开发中"))?;
        self.click("ModalClose", Action::ModalClose)?;
        self.menu_item("MenuSecurityLock", Action::OpenSecurityLock)?;
        self.menu_item("MenuSettings", Action::Nav(Page::Settings))?;
        self.menu_item("MenuFeedback", Action::OpenFeedback)?;
        self.menu_item("MenuCheckUpdate", Action::CheckUpdate)?;
        self.menu_item("MenuAbout", Action::OpenAbout)?;
        self.menu_item("MenuQuitApp", Action::QuitApp)?;
        self.click("UpdateRestartNowBtn", Action::UpdateRestartNow)?;
        self.click("UpdateRestartDismissBtn", Action::UpdateRestartDismiss)?;
        // 账号弹窗（退出登录按钮也在这里，沿用原来的接线和名字）
        self.click("AccountChangePassword", Action::OpenChangePassword)?;
        self.click("PasswordChangeCancel", Action::ChangePasswordCancel)?;
        self.click("PasswordChangeSubmit", Action::ChangePasswordSubmit)?;
        // 更新弹窗
        self.switch_toggled("UpdateAutoCheck", Action::UpdateAutoCheckToggled(true))?;
        self.click("UpdateDownload", Action::UpdateDownload)?;
        self.click("UpdateOpenPage", Action::UpdateOpenPage)?;
        self.click("UpdateRetry", Action::UpdateRetry)?;
        // 关于弹窗
        self.click("AboutRepo", Action::OpenRepo)?;
        self.click("AboutIssues", Action::OpenIssues)?;
        self.click("NoticeOk", Action::ModalClose)?;
        // 接管确认（流程在 session_view.rs）
        self.click("TakeoverCancel", Action::TakeoverCancel)?;
        self.click("TakeoverConfirm", Action::TakeoverConfirm)?;
        // 设备信息、移除确认与 O1 更多工具
        self.click("DeviceInfoClose", Action::ModalClose)?;
        self.click("DeviceInfoRenameBtn", Action::DeviceInfoRename)?;
        self.click("DeviceInfoRemoveBtn", Action::DeviceInfoRemove)?;
        self.click("RemoveDeviceCancel", Action::ModalClose)?;
        self.click("RemoveDeviceConfirm", Action::RemoveDeviceConfirm)?;
        self.click("MoreToolFilesBtn", Action::MoreToolsPick(0))?;
        self.click("MoreToolWatchBtn", Action::MoreToolsPick(1))?;
        self.click("MoreToolTerminalBtn", Action::MoreToolsPick(2))?;
        self.click("MoreToolPortmapBtn", Action::MoreToolsPick(3))?;
        self.click("MoreToolInfoBtn", Action::MoreToolsPick(4))?;
        self.click("MoreToolRenameBtn", Action::MoreToolsPick(5))?;
        self.click("MoreToolRemoveBtn", Action::MoreToolsPick(6))?;
        // 安全锁定（流程在 client_lock.rs）
        self.switch_toggled("LockAutoAssistToggle", Action::LockAutoAssistToggled(true))?;
        self.switch_toggled("LockAutoStartToggle", Action::LockAutoStartToggled(true))?;
        self.click("LockKeyButton", Action::OpenLockSettings)?;
        self.click("LockBannerUnlock", Action::OpenSecurityLock)?;
        self.click("LockSetupSubmit", Action::LockSetupSubmit)?;
        self.click("LockSetupCancel", Action::LockSetupCancel)?;
        self.click("LockUnlockSubmit", Action::LockUnlockSubmit)?;
        self.click("LockRecoverLogout", Action::LockRecoverLogout)?;
        // 本设备卡片上的两个图标
        self.click("AssistCodeEye", Action::ToggleHostCodeVisibility)?;
        self.click("AssistVerifySettings", Action::OpenVerifySettings)?;
        Ok(())
    }

    /// 「更多」菜单里的一项：菜单项不是按钮，`click` 接不上，单独挂。
    fn menu_item(&self, name: &str, action: Action) -> Result<()> {
        let sender = self.sender();
        let item: MenuFlyoutItem = self.find(name)?;
        item.Click(RoutedEventHandler::new(move |_, _| {
            sender.send(Event::Click(action.clone()));
            Ok(())
        }))?;
        Ok(())
    }

    // ===== 模态框 =====

    /// 打开模态框并切到指定面板。模态框本来没开时带一段入场（遮罩淡入、卡片放大到位）。
    pub(crate) fn open_modal(&mut self, modal: Modal, title: &str) -> Result<()> {
        let was_open = self.chrome.modal.is_some();
        self.chrome.modal = Some(modal);
        self.label("ModalTitle", title)?;
        for (name, panel) in MODAL_PANELS {
            self.set_visible(name, panel == modal)?;
        }
        self.set_visible("ModalOverlay", true)?;
        if !was_open {
            self.play_named("ModalIn");
        }
        Ok(())
    }

    pub(crate) fn close_modal(&mut self) -> Result<()> {
        self.chrome.modal = None;
        // 接管确认框关掉（取消、右上角 ×、或者被别的弹窗顶替）就清掉接管目标、观看模式和待开工具栏
        if self.takeover_target.take().is_some() {
            self.pending_tool_tab = None;
        }
        self.takeover_watch_only = None;
        self.device_info_target = None;
        self.remove_target = None;
        self.more_tools_target = None;
        for name in MODAL_SECRETS {
            if let Some(box_) = self.find_opt::<PasswordBox>(name) {
                box_.SetPassword("")?;
            }
        }
        for name in ["PasswordChangeError", "LockSetupError", "LockUnlockError"] {
            let _ = self.label(name, "");
        }
        if let Some(button) =
            self.find_opt::<windows::UI::Xaml::Controls::Control>("PasswordChangeSubmit")
        {
            button.SetIsEnabled(true)?;
        }
        self.set_visible("ModalOverlay", false)
    }

    /// 「设备信息」弹窗：这台设备登录时上报的硬件与系统版本、此刻正在控制它的设备，
    /// 并内嵌「修改备注」与「移除设备」动作入口。
    pub(crate) fn open_device_info(&mut self, device_id: &str) -> Result<()> {
        let Some(device) = self
            .devices
            .iter()
            .find(|d| d.device_id == device_id)
            .cloned()
        else {
            return Ok(());
        };
        self.device_info_target = Some(device_id.to_string());
        let is_local = self.auth.server_config().cached_device_id.as_deref() == Some(device_id);
        let or_dash = |text: &str| {
            let text = text.trim();
            if text.is_empty() {
                "—".to_string()
            } else {
                text.to_string()
            }
        };
        let clean_mac = rc_win32core::net::sanitize_mac_address(&device.mac_address);
        self.label("DeviceInfoName", &self.device_name_of(&device))?;
        self.label(
            "DeviceInfoCode",
            &rc_client_core::server_config::format_device_id(&device.device_id),
        )?;
        self.label("DeviceInfoCpu", &or_dash(&device.cpu_model))?;
        self.label("DeviceInfoGpu", &or_dash(&device.gpu_model))?;
        self.label(
            "DeviceInfoMemory",
            &crate::biz::session::memory_text(device.total_memory_mb),
        )?;
        self.label(
            "DeviceInfoOs",
            &crate::biz::session::os_text(&device.os, &device.os_version),
        )?;
        self.label("DeviceInfoMac", &or_dash(clean_mac))?;
        self.label(
            "DeviceInfoVersion",
            &crate::biz::session::app_version_text(&device.app_version, &device.arch),
        )?;
        // 本机不可在详情弹窗内自我移除
        self.set_visible("DeviceInfoRemoveBtn", !is_local)?;
        let controllers = self
            .controlled
            .get(device_id)
            .unwrap_or(&device.active_controllers);
        if controllers.is_empty() {
            self.set_visible("DeviceInfoControllers", false)?;
        } else {
            self.label(
                "DeviceInfoControllers",
                &format!(
                    "正在被远程控制：{}",
                    crate::biz::session::controller_list_text(controllers)
                ),
            )?;
            self.set_visible("DeviceInfoControllers", true)?;
        }
        self.open_modal(Modal::DeviceInfo, "设备信息")
    }

    /// 打开「移除设备」二次确认框。
    pub(crate) fn open_remove_confirm(&mut self, device_id: &str) -> Result<()> {
        let is_local = self.auth.server_config().cached_device_id.as_deref() == Some(device_id);
        if is_local {
            return self.show_toast("不能移除当前正在使用的本机设备");
        }
        let name = self
            .devices
            .iter()
            .find(|d| d.device_id == device_id)
            .map(|d| self.device_name_of(d))
            .unwrap_or_else(|| rc_client_core::server_config::format_device_id(device_id));
        self.remove_target = Some(device_id.to_string());
        self.label(
            "RemoveDeviceMessage",
            &format!("确定要从当前账号下移除「{name}」吗？"),
        )?;
        self.open_modal(Modal::RemoveConfirm, "移除设备")
    }

    /// 打开 O1「更多工具」模态菜单，按设备在线状态与桌面会话规则刷新可用项。
    pub(crate) fn open_more_tools(&mut self, device_id: &str) -> Result<()> {
        let Some(device) = self
            .devices
            .iter()
            .find(|d| d.device_id == device_id)
            .cloned()
        else {
            return Ok(());
        };
        let online = self
            .online_override
            .get(device_id)
            .copied()
            .unwrap_or(device.online);
        let is_local = self.auth.server_config().cached_device_id.as_deref() == Some(device_id);
        let name = self.device_name_of(&device);
        let active_on_device = self
            .session
            .as_ref()
            .is_some_and(|s| s.target_id == device_id && s.handle.is_running());
        let watch_forbid = active_on_device;
        self.more_tools_target = Some(device_id.to_string());
        self.label(
            "MoreToolsDeviceLabel",
            &format!(
                "{} · {}（{}）",
                name,
                rc_client_core::server_config::format_device_id(device_id),
                if online { "在线" } else { "离线" }
            ),
        )?;
        self.set_enabled("MoreToolFilesBtn", online)?;
        self.set_enabled("MoreToolWatchBtn", online && !watch_forbid)?;
        self.set_enabled("MoreToolTerminalBtn", online)?;
        self.set_enabled("MoreToolPortmapBtn", online)?;
        self.set_visible("MoreToolRemoveBtn", !is_local)?;
        self.open_modal(Modal::MoreTools, "更多工具")
    }

    /// 按 core 错误目录建议的形式显示一个结构化错误（#3 统一错误回显）。
    ///
    /// 目录给每个错误标了展示级别：`inline` 写进调用方指定的文字位（`inline` 是元素名）；
    /// `toast` 弹轻提示；`modal` 弹提示框。`banner`（常驻横幅）主窗口没有通用的横幅位，
    /// 按轻提示显示——都是「不挡操作、说清楚就行」的错误。
    pub(crate) fn show_ui_error(&mut self, ui: &UiError, inline: &str) -> Result<()> {
        match ui.presentation {
            ErrorPresentation::Inline => self.label(inline, &ui_error_text(ui)),
            ErrorPresentation::Modal => {
                self.label("NoticeMessage", &ui.message)?;
                let suggestion = if ui.suggestion.is_empty() {
                    String::new()
                } else {
                    format!("建议：{}", ui.suggestion)
                };
                self.label("NoticeSuggestion", &suggestion)?;
                self.open_modal(Modal::Notice, &ui.title)
            }
            ErrorPresentation::Toast | ErrorPresentation::Banner => {
                let text = ui_error_text(ui);
                self.show_toast(&text)
            }
        }
    }

    /// 底部轻提示：一句话的反馈，从下面轻轻升起，3 秒后淡出。
    /// 位置（底部居中、状态栏之上）写在 `view.xaml` 里，这里不再动它的边距——
    /// 以前按锁定状态把提示条从顶部往下挪，是为了避开同样贴在顶部的锁定横幅；改到底部后两者不打架。
    pub(crate) fn show_toast(&mut self, text: &str) -> Result<()> {
        self.chrome.toast_until = Some(self.tick + TOAST_TICKS);
        self.chrome.toast_fading = false;
        self.label("ToastText", text)?;
        self.set_visible("Toast", true)?;
        self.play_named("ToastIn");
        Ok(())
    }

    /// 到点让轻提示淡出（每个 tick 调一次）；淡完由完成事件收起。
    pub(crate) fn tick_toast(&mut self) -> Result<()> {
        if self
            .chrome
            .toast_until
            .is_some_and(|until| self.tick >= until)
        {
            self.chrome.toast_until = None;
            self.chrome.toast_fading = true;
            if !self.play_named("ToastOut") {
                self.chrome.toast_fading = false;
                return self.set_visible("Toast", false);
            }
        }
        Ok(())
    }

    // ===== 标题栏 =====

    /// 登录前 / 登出后把标题栏收起来（沉浸式登录页），登录后放回来。
    pub(crate) fn set_title_bar_visible(&self, visible: bool) -> Result<()> {
        for name in [
            "TitleBrandRow",
            "AppTitle",
            "TitleLogo",
            "TitleCopyWindow",
            "TitleBell",
            "TitleMore",
            "TitleAccount",
            "TitleDivider",
            "Minimize",
            "CloseWindow",
        ] {
            let _ = self.set_visible(name, visible);
        }
        if !visible {
            let _ = self.set_visible("TitleP1Context", false);
        }
        // 新版本提醒只在登录后、且确实有新版本时出现
        let _ = self.set_visible("TitleUpdate", visible && self.has_update());
        Ok(())
    }

    fn has_update(&self) -> bool {
        matches!(self.chrome.update, Some(UpdateView::Found(_)))
    }

    // ===== 导航 =====

    /// 导航项方块图标与文字：选中 = 蓝底白标 + 蓝字加粗，平时 = 白底灰标 + 深灰字。
    pub(crate) fn paint_nav_icons(&self, page: Page) -> Result<()> {
        let all_selected = page == Page::Devices && self.sidebar_selected_device.is_none();
        for (box_name, icon_name, label_name, active) in [
            (
                "NavDevicesIconBox",
                "NavDevicesIcon",
                "NavDevicesLabel",
                all_selected,
            ),
            (
                "NavAssistIconBox",
                "NavAssistIcon",
                "NavAssistLabel",
                page == Page::Assist,
            ),
            (
                "NavFavoritesIconBox",
                "NavFavoritesIcon",
                "NavFavoritesLabel",
                page == Page::Favorites,
            ),
        ] {
            if let Some(icon_box) = self.find_opt::<Border>(box_name) {
                let bg = widgets::solid_brush(if active { NAV_BOX_ACTIVE } else { NAV_BOX_IDLE })?;
                let border = widgets::solid_brush(if active {
                    NAV_BOX_BORDER_ACTIVE
                } else {
                    NAV_BOX_BORDER_IDLE
                })?;
                icon_box.SetBackground(&bg)?;
                icon_box.SetBorderBrush(&border)?;
            }
            if let Some(root) = self.find_opt::<windows::UI::Xaml::FrameworkElement>(icon_name) {
                let _ = crate::ui::icon::set_foreground_on(
                    &root,
                    if active {
                        NAV_ICON_ACTIVE
                    } else {
                        NAV_ICON_IDLE
                    },
                );
            }
            if let Some(label) = self.find_opt::<TextBlock>(label_name) {
                let brush = widgets::solid_brush(if active {
                    NAV_TEXT_ACTIVE
                } else {
                    NAV_TEXT_IDLE
                })?;
                label.SetForeground(&brush)?;
                label.SetFontWeight(if active {
                    FontWeights::SemiBold()?
                } else {
                    FontWeights::Normal()?
                })?;
            }
        }
        Ok(())
    }

    // ===== 账号 =====

    /// 右上角的账号按钮：显示当前登录的是谁。
    pub(crate) fn on_open_account(&mut self) -> Result<()> {
        let session = self.auth.manager().current_session();
        let (email, display_name, role) = session
            .map(|s| (s.email, s.display_name, s.role))
            .unwrap_or_default();
        self.label("AccountEmail", &email)?;
        self.tooltip("AccountEmail", &email)?;
        let initial = email
            .chars()
            .next()
            .map(|c| c.to_uppercase().collect::<String>())
            .unwrap_or_default();
        self.label("AccountAvatar", &initial)?;
        self.label("AccountMeta", &account_meta(&display_name, &role, &email))?;
        let device = self
            .auth
            .server_config()
            .cached_device_id
            .as_deref()
            .map(rc_client_core::server_config::format_device_id)
            .unwrap_or_default();
        self.label("AccountDevice", &format!("本机设备 ID　{device}"))?;
        self.open_modal(Modal::Account, "账号")
    }

    pub(crate) fn on_open_change_password(&mut self) -> Result<()> {
        self.open_modal(Modal::ChangePassword, "修改密码")
    }

    pub(crate) fn on_change_password_submit(&mut self) -> Result<()> {
        let read = |name: &str| {
            self.find_opt::<PasswordBox>(name)
                .and_then(|box_| box_.Password().ok())
                .map(|s| s.to_string())
                .unwrap_or_default()
        };
        let (current, new, confirm) = (
            read("PasswordCurrent"),
            read("PasswordNew"),
            read("PasswordNewConfirm"),
        );
        if let Err(err) = validate_new_password(&current, &new, &confirm) {
            return self.label("PasswordChangeError", &err);
        }
        self.label("PasswordChangeError", "")?;
        self.find::<windows::UI::Xaml::Controls::Control>("PasswordChangeSubmit")?
            .SetIsEnabled(false)?;
        let manager = self.auth.manager();
        let events = self.sender();
        thread::spawn(move || {
            let result = manager
                .change_password(&current, &new)
                .map(|_| ())
                // 用户当场输入的凭据：401 要说成「当前密码不对」，而不是「未登录」
                .map_err(rc_appcore::auth_text::format_credentials_error);
            events.send(Event::PasswordChanged(result));
        });
        Ok(())
    }

    pub(crate) fn on_password_changed(
        &mut self,
        result: std::result::Result<(), String>,
    ) -> Result<()> {
        self.find::<windows::UI::Xaml::Controls::Control>("PasswordChangeSubmit")?
            .SetIsEnabled(true)?;
        match result {
            Ok(()) => {
                self.close_modal()?;
                self.show_toast("密码已修改")
            }
            Err(err) => self.label("PasswordChangeError", &err),
        }
    }

    // ===== 更新 =====

    /// 手动检查更新（「更多」菜单 / 设置页）：打开弹窗，转着圈等结果。
    pub(crate) fn on_check_update(&mut self) -> Result<()> {
        self.open_modal(Modal::Update, "更新")?;
        self.chrome.update = Some(UpdateView::Checking);
        self.render_update_modal()?;
        let events = self.sender();
        thread::spawn(move || events.send(Event::UpdateCheckFinished(update_check::check())));
        Ok(())
    }

    /// 右上角的新版本提醒：直接看已拿到的更新信息，不重新检查。
    pub(crate) fn on_open_update(&mut self) -> Result<()> {
        if self.chrome.update.is_none() {
            return self.on_check_update();
        }
        self.open_modal(Modal::Update, "更新")?;
        self.render_update_modal()
    }

    pub(crate) fn on_update_check_finished(
        &mut self,
        result: std::result::Result<UpdateCheck, String>,
    ) -> Result<()> {
        self.chrome.update = Some(match result {
            Ok(check) if check.is_newer => UpdateView::Found(check),
            Ok(check) => UpdateView::Message(check.status_text()),
            Err(err) => UpdateView::Failed(err),
        });
        self.render_update_modal()
    }

    /// 启动时的后台检查：有新版本就让右上角的提醒按钮出现。
    pub(crate) fn on_update_available(&mut self, check: UpdateCheck) -> Result<()> {
        self.chrome.update = Some(UpdateView::Found(check));
        let _ = self.set_visible("TitleUpdate", self.logged_in);
        if self.chrome.modal == Some(Modal::Update) {
            return self.render_update_modal();
        }
        Ok(())
    }

    /// 更新弹窗里的「立即更新」（直奔安装包）与「查看发布页面」。
    pub(crate) fn open_update_link(&mut self, installer: bool) -> Result<()> {
        let (package, page) = self.update_urls();
        let url = if installer { package.or(page) } else { page };
        self.open_url(url.as_deref().unwrap_or(update_check::REPO_URL))
    }

    /// 更新弹窗里两个按钮要打开的地址：`(安装包下载, 发布页面)`；还没检查出来时都是 `None`。
    pub(crate) fn update_urls(&self) -> (Option<String>, Option<String>) {
        let mirror = self.prefs.lock().unwrap().update_mirror_url.clone();
        match &self.chrome.update {
            Some(UpdateView::Found(check)) => (
                Some(check.effective_install_url(&mirror)),
                Some(check.url.clone()),
            ),
            _ => (None, None),
        }
    }

    /// 把当前状态摆进更新弹窗（弹窗开着的时候调用）。
    pub(crate) fn render_update_modal(&mut self) -> Result<()> {
        let view = self.chrome.update.clone();
        let (found, line, failed, checking) = match &view {
            Some(UpdateView::Found(check)) => (Some(check.clone()), None, false, false),
            Some(UpdateView::Message(text)) => (None, Some(text.clone()), false, false),
            Some(UpdateView::Failed(text)) => (None, Some(text.clone()), true, false),
            Some(UpdateView::Checking) | None => (None, None, false, true),
        };
        self.set_visible("UpdateFound", found.is_some())?;
        self.set_visible("UpdateMessage", checking || line.is_some())?;
        self.set_visible("UpdateRetry", failed)?;
        // 检查中：三点脉冲一直转；检查完就停
        self.set_visible("UpdateSpinner", checking)?;
        if checking {
            self.play_storyboard("UpdateSpinnerPulse")?;
        } else if let Some(pulse) = self.find_opt::<Storyboard>("UpdateSpinnerPulse") {
            pulse.Stop()?;
        }
        let _ = self.label(
            "UpdateStatusLine",
            if checking {
                "正在检查更新…"
            } else {
                line.as_deref().unwrap_or("")
            },
        );
        if let Some(check) = found {
            let version = check.latest.as_deref().unwrap_or_default();
            self.label("UpdateVersion", &format!("发现新版本 {version}"))?;
            let date = check.published_date();
            self.label("UpdateDate", &format!("发布于 {date}"))?;
            let notes = check.plain_notes();
            self.label(
                "UpdateNotes",
                if notes.is_empty() {
                    "这次更新没有写更新说明"
                } else {
                    &notes
                },
            )?;
        }
        self.set_switch_on("UpdateAutoCheck", self.chrome.local_prefs.auto_check_update)
    }

    /// 「自动检查更新」开关。程序把开关拨到已保存的值时它也会发 `Toggled`：
    /// 与已保存的值一致就不是用户在操作。
    pub(crate) fn on_update_auto_check_toggled(&mut self, on: bool) -> Result<()> {
        if on == self.chrome.local_prefs.auto_check_update {
            return Ok(());
        }
        self.chrome.local_prefs.auto_check_update = on;
        if let Err(err) = self
            .chrome
            .local_prefs
            .save_to(&crate::biz::local_prefs::LocalPrefs::path())
        {
            return self.show_toast(&err);
        }
        Ok(())
    }

    // ===== 关于 / 链接 =====

    pub(crate) fn on_open_about(&mut self) -> Result<()> {
        let core = rc_client_core::version::core_build_info();
        self.label(
            "AboutVersion",
            &format!(
                "版本 {} · core {}（会话协议 v{}）",
                update_check::CURRENT_VERSION,
                core.core_version,
                core.session_protocol_version
            ),
        )?;
        if let Some(bitmap) = crate::ui::brand::icon_bitmap(144) {
            if let Ok(source) = bitmap.cast::<windows::UI::Xaml::Media::ImageSource>() {
                if let Some(image) = self.find_opt::<Image>("AboutLogo") {
                    image.SetSource(&source)?;
                }
            }
        }
        self.open_modal(Modal::About, "关于 RabbitControl")
    }

    /// 打开一个网页（问题反馈 / 开源仓库 / 安装包下载）；打不开就在轻提示里说。
    pub(crate) fn open_url(&mut self, url: &str) -> Result<()> {
        match crate::ui::shell::open_url(url) {
            Ok(()) => Ok(()),
            Err(err) => self.show_toast(&err),
        }
    }
}

/// 账号弹窗里邮箱下面那一行：昵称（和邮箱不一样才显示）· 角色。
fn account_meta(display_name: &str, role: &str, email: &str) -> String {
    let role_text = match role {
        "admin" => "管理员",
        "user" => "普通成员",
        "" => "",
        other => other,
    };
    let mut parts: Vec<&str> = Vec::new();
    let name = display_name.trim();
    if !name.is_empty() && name != email {
        parts.push(name);
    }
    if !role_text.is_empty() {
        parts.push(role_text);
    }
    parts.join(" · ")
}

/// 修改密码前的本地检查（服务端还会按同一规则再校验一遍，这里先把明显的问题拦住）。
fn validate_new_password(
    current: &str,
    new: &str,
    confirm: &str,
) -> std::result::Result<(), String> {
    if current.is_empty() {
        return Err("请输入当前密码".into());
    }
    if !(8..=128).contains(&new.len()) {
        return Err("新密码长度需为 8–128 位".into());
    }
    if new != confirm {
        return Err("两次输入的新密码不一致".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{account_meta, validate_new_password};

    #[test]
    fn account_meta_shows_nickname_only_when_it_differs_from_the_email() {
        assert_eq!(account_meta("", "user", "a@b.c"), "普通成员");
        assert_eq!(
            account_meta("a@b.c", "admin", "a@b.c"),
            "管理员",
            "昵称就是邮箱时不重复显示"
        );
        assert_eq!(account_meta("张三", "user", "a@b.c"), "张三 · 普通成员");
        assert_eq!(account_meta("张三", "", "a@b.c"), "张三");
        assert_eq!(
            account_meta("", "owner", "a@b.c"),
            "owner",
            "不认识的角色原样显示"
        );
    }

    #[test]
    fn new_password_is_checked_before_sending() {
        assert_eq!(
            validate_new_password("", "abcd1234", "abcd1234").unwrap_err(),
            "请输入当前密码"
        );
        assert_eq!(
            validate_new_password("old", "short", "short").unwrap_err(),
            "新密码长度需为 8–128 位"
        );
        assert_eq!(
            validate_new_password("old", "abcd1234", "abcd1235").unwrap_err(),
            "两次输入的新密码不一致"
        );
        assert!(validate_new_password("old", "abcd1234", "abcd1234").is_ok());
    }
}
