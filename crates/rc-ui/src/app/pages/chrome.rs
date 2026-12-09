//! 主窗口的「外壳」：标题栏按钮与「更多」菜单、模态框、轻提示、导航高亮。
//!
//! 这些不属于任何一个页面（账号、更新、关于横跨所有页面），单独成一块。
//! 安全锁定的流程在 [`super::client_lock`]，只借用这里的模态框和轻提示。

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};

use super::super::{actions::*, App};
use windows::core::{Interface, Result, HSTRING};

use windows::UI::Text::FontWeights;
use windows::UI::Xaml::Controls::Primitives::RangeBase;
use windows::UI::Xaml::Controls::{
    Border, ContentControl, Control, Image, MenuFlyoutItem, PasswordBox, ProgressBar, TextBlock,
};
use windows::UI::Xaml::Media::Animation::Storyboard;
use windows::UI::Xaml::RoutedEventHandler;

use rc_client_core::ui_error::{ErrorPresentation, UiError};
use rc_client_core::updater::{UpdateProgress, UpdateStage};

use crate::biz::update_check::{self, InstallOutcome, UpdateCheck};

/// 结构化错误的一句话文案（标题 + 恢复建议），与认证错误同一口径。
fn ui_error_text(ui: &UiError) -> String {
    rc_appcore::auth_text::ui_error_text(ui)
}
use crate::ui::widgets;

/// 顶部轻提示显示这么多个 tick（50ms 一个）后消失。
const TOAST_TICKS: u64 = 60;
/// 后台静默检查更新的成功结果缓存有效期（与 macOS 一致：10 分钟）。
const SILENT_UPDATE_TTL: Duration = Duration::from_secs(10 * 60);
/// 后台静默检查更新失败后的退避间隔（与 macOS 一致：60 秒）。
const SILENT_UPDATE_RETRY_BACKOFF: Duration = Duration::from_secs(60);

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

/// 工具键 → 控件名段（files → Files）。
fn cap(key: &str) -> String {
    let mut c = key.chars();
    match c.next() {
        Some(first) => first.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// 更多工具弹层的设备上下文（打开时快照；决定非排序模式下各行的置灰）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct MoreToolsCtx {
    /// 目标设备当前是否在线。
    pub online: bool,
    /// 是否禁止观看模式（该设备已有活跃会话）。
    pub watch_forbid: bool,
    /// 远程开机是否可尝试（被控端开启了远程唤醒）。
    pub wol_ready: bool,
}

/// 更多工具弹层的一个工具行及其排序控件的元素引用。
#[derive(Clone)]
pub(crate) struct MoreToolRowEls {
    /// 工具键（`moreToolsOrder` 里存的标识）。
    pub key: &'static str,
    /// 行按钮（重排 Append 与置灰都用它）。
    pub row: windows::UI::Xaml::UIElement,
    /// 排序模式的上移按钮。
    pub up: windows::UI::Xaml::UIElement,
    /// 排序模式的下移按钮。
    pub down: windows::UI::Xaml::UIElement,
    /// 非排序模式的右箭头。
    pub chevron: windows::UI::Xaml::UIElement,
}

impl std::fmt::Debug for MoreToolRowEls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MoreToolRowEls")
            .field("key", &self.key)
            .finish()
    }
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
    /// 本机下载与安装线程运行标记（防止并发触发更新）。
    pub update_running: Arc<AtomicBool>,
    /// 用户取消下载标记。
    pub update_cancel: Arc<AtomicBool>,
    /// 本机自更新最新进度快照。
    pub update_progress: Option<UpdateProgress>,
    /// 后台静默检查更新是否正在进行中。
    pub silent_update_inflight: bool,
    /// 最近一次静默或手动检查成功的时间点。
    pub last_silent_update_ok: Option<Instant>,
    /// 最近一次发起静默检查的时间点。
    pub last_silent_update_attempt: Option<Instant>,
    /// 更多工具弹层的「调整顺序」模式：行上显示上移 / 下移按钮、隐藏右箭头。
    pub more_tools_reorder: bool,
    /// 更多工具弹层的 7 个工具行元素引用（首次打开时从 namescope 快照）。
    ///
    /// 行被 Clear/Append 重排过之后名字就从 namescope 注销了（FindName 永远
    /// 失败），此后对这些元素的一切操作必须走这份引用，不能再按名查。
    pub more_tool_rows: Option<Vec<MoreToolRowEls>>,
    /// 打开弹层时的设备上下文。
    pub more_tools_ctx: Option<MoreToolsCtx>,
    /// 排序模式的分组提示条（「以下入口不显示在预览台工具条」），代码构建、
    /// 随行重排插到工具行与电源行之间；None = 尚未创建。
    pub more_tools_hint: Option<windows::UI::Xaml::UIElement>,
    /// 设备信息弹窗的「复制信息」纯文本（打开弹窗时按当前数据组装）。
    pub device_info_copy_text: Option<String>,
}

impl Chrome {
    /// 当前是否正处于下载、校验、安装或重启阶段（禁止关闭更新弹窗或覆盖状态）。
    pub(crate) fn is_update_busy(&self) -> bool {
        if self.update_running.load(Ordering::Acquire) {
            return true;
        }
        matches!(
            self.update_progress.as_ref().map(|p| p.stage),
            Some(
                UpdateStage::Downloading
                    | UpdateStage::Verifying
                    | UpdateStage::Installing
                    | UpdateStage::Restarting
            )
        )
    }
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
        self.click("UpdateCancel", Action::UpdateCancel)?;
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
        self.click("DeviceInfoCopyBtn", Action::DeviceInfoCopy)?;
        self.click("DeviceInfoRenameBtn", Action::DeviceInfoRename)?;
        self.click("DeviceInfoRemoveBtn", Action::DeviceInfoRemove)?;
        self.click("RemoveDeviceCancel", Action::ModalClose)?;
        self.click("RemoveDeviceConfirm", Action::RemoveDeviceConfirm)?;
        self.click("MoreToolFilesBtn", Action::MoreToolsPick(0))?;
        self.click("MoreToolWatchBtn", Action::MoreToolsPick(1))?;
        self.click("MoreToolTerminalBtn", Action::MoreToolsPick(2))?;
        self.click("MoreToolPortmapBtn", Action::MoreToolsPick(3))?;
        self.click("MoreToolWolBtn", Action::MoreToolsPick(4))?;
        // 重启 / 关机：等待核心提供远程电源指令，按钮恒定置灰（见 open_more_tools）
        self.click("MoreToolRebootBtn", Action::MoreToolsPick(5))?;
        self.click("MoreToolShutdownBtn", Action::MoreToolsPick(6))?;
        // 标题 ⋯ 下拉菜单（刷新 / 设备详情 / 修改备注 / 移除设备）
        // MenuFlyoutItem 不是 ButtonBase，必须用 menu_item 而不是 click
        self.menu_item("FlyoutMenuRefresh", Action::RefreshDevices)?;
        self.menu_item("FlyoutMenuInfo", Action::P1DeviceInfo)?;
        self.menu_item("FlyoutMenuRename", Action::P1DeviceRename)?;
        self.menu_item("FlyoutMenuRemove", Action::P1DeviceRemoveAsk)?;
        self.click("MoreToolsReorderBtn", Action::MoreToolsReorderToggle)?;
        self.click("MoreToolsCloseBtn", Action::MoreToolsClose)?;
        // 上移 / 下移按钮逐个显式绑定：names_test 靠源码字面量核对 XAML 控件被引用，
        // 动态拼出来的名字它看不到。
        self.click(
            "MoreToolFilesUp",
            Action::MoreToolMove("files".into(), true),
        )?;
        self.click(
            "MoreToolFilesDown",
            Action::MoreToolMove("files".into(), false),
        )?;
        self.click(
            "MoreToolWatchUp",
            Action::MoreToolMove("watch".into(), true),
        )?;
        self.click(
            "MoreToolWatchDown",
            Action::MoreToolMove("watch".into(), false),
        )?;
        self.click(
            "MoreToolTerminalUp",
            Action::MoreToolMove("terminal".into(), true),
        )?;
        self.click(
            "MoreToolTerminalDown",
            Action::MoreToolMove("terminal".into(), false),
        )?;
        self.click(
            "MoreToolPortmapUp",
            Action::MoreToolMove("portmap".into(), true),
        )?;
        self.click(
            "MoreToolPortmapDown",
            Action::MoreToolMove("portmap".into(), false),
        )?;
        self.click("MoreToolWolUp", Action::MoreToolMove("wol".into(), true))?;
        self.click("MoreToolWolDown", Action::MoreToolMove("wol".into(), false))?;
        self.click(
            "MoreToolRebootUp",
            Action::MoreToolMove("reboot".into(), true),
        )?;
        self.click(
            "MoreToolRebootDown",
            Action::MoreToolMove("reboot".into(), false),
        )?;
        self.click(
            "MoreToolShutdownUp",
            Action::MoreToolMove("shutdown".into(), true),
        )?;
        self.click(
            "MoreToolShutdownDown",
            Action::MoreToolMove("shutdown".into(), false),
        )?;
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
        // 「复制信息」的纯文本（只带非空字段，空字段不占行）
        let os_text = crate::biz::session::os_text(&device.os, &device.os_version);
        let version_text = crate::biz::session::app_version_text(&device.app_version, &device.arch);
        let mut copy_text = format!(
            "{}
设备码：{}",
            self.device_name_of(&device),
            rc_client_core::server_config::format_device_id(&device.device_id)
        );
        for (label, value) in [
            ("系统", os_text.as_str()),
            ("版本", version_text.as_str()),
            ("处理器", device.cpu_model.trim()),
            ("显卡", device.gpu_model.trim()),
            (
                "内存",
                crate::biz::session::memory_text(device.total_memory_mb).as_str(),
            ),
            ("MAC", clean_mac.trim()),
        ] {
            if !value.is_empty() && value != "—" {
                copy_text.push_str(&format!(
                    "
{label}：{value}"
                ));
            }
        }
        self.chrome.device_info_copy_text = Some(copy_text);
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
        // 打开时回到非排序态；置灰由 sync 按上下文统一应用
        self.chrome.more_tools_reorder = false;
        self.chrome.more_tools_ctx = Some(MoreToolsCtx {
            online,
            watch_forbid,
            wol_ready: !is_local && device.wol_capable,
        });
        // 远程开机的置灰条件：被控端开启了「允许远程唤醒本机」（wol_capable）。
        // TODO(同网段判定)：控制端 / 服务端与被控端是否同网段目前没有数据
        // 可判（被控端不下发 IP），等核心 / 服务端提供后再收紧，见 core issue。
        self.reorder_more_tools_list()?;
        self.sync_more_tools_reorder_mode()?;
        self.open_modal(Modal::MoreTools, "更多工具")
    }

    /// 首次调用时从 namescope 快照 7 个工具行的元素引用（此刻它们还挂在
    /// 可视树上、名字可查；重排后名字注销，必须走引用）。幂等。
    fn ensure_more_tool_rows(&mut self) -> Result<()> {
        if self.chrome.more_tool_rows.is_some() {
            return Ok(());
        }
        const ROWS: [(&str, &str); 7] = [
            ("files", "MoreToolFilesBtn"),
            ("watch", "MoreToolWatchBtn"),
            ("terminal", "MoreToolTerminalBtn"),
            ("portmap", "MoreToolPortmapBtn"),
            ("wol", "MoreToolWolBtn"),
            ("reboot", "MoreToolRebootBtn"),
            ("shutdown", "MoreToolShutdownBtn"),
        ];
        let mut rows = Vec::with_capacity(ROWS.len());
        for (key, btn) in ROWS {
            let row: windows::UI::Xaml::UIElement = self.find(btn)?;
            let up: windows::UI::Xaml::UIElement = self.find(&format!("MoreTool{}Up", cap(key)))?;
            let down: windows::UI::Xaml::UIElement =
                self.find(&format!("MoreTool{}Down", cap(key)))?;
            let chevron: windows::UI::Xaml::UIElement =
                self.find(&format!("MoreTool{}Chevron", cap(key)))?;
            rows.push(MoreToolRowEls {
                key,
                row,
                up,
                down,
                chevron,
            });
        }
        self.chrome.more_tool_rows = Some(rows);
        Ok(())
    }

    /// 更多工具的显示顺序（弹层行序 = 预览台工具条的相对顺序）。
    ///
    /// 以持久化的偏好为主，缺的键按默认序补齐、多余的键忽略。
    pub(crate) fn ordered_more_tools(&self) -> Vec<String> {
        let saved = self.chrome.local_prefs.more_tools_order.clone();
        let mut out: Vec<String> = saved
            .into_iter()
            .filter(|k| rc_appcore::local_prefs::MORE_TOOL_KEYS_DEFAULT.contains(&k.as_str()))
            .collect();
        for key in rc_appcore::local_prefs::MORE_TOOL_KEYS_DEFAULT {
            let key = key.to_string();
            if !out.contains(&key) {
                out.push(key);
            }
        }
        out
    }

    /// 按 [`Self::ordered_more_tools`] 重排弹层的工具行（事件绑定在元素上，不丢）。
    pub(crate) fn reorder_more_tools_list(&mut self) -> Result<()> {
        self.ensure_more_tool_rows()?;
        let rows = self.chrome.more_tool_rows.clone().unwrap_or_default();
        let host: windows::UI::Xaml::Controls::StackPanel = self.find("MoreToolsListHost")?;
        let children = crate::app::panel_children(&host)?;
        // 行元素引用已在快照里：摘除重排后名字注销也不影响（不再按名查）。
        children.Clear()?;
        const TOOLBAR_TOOLS: [&str; 4] = ["files", "watch", "terminal", "portmap"];
        let mut hint_done = false;
        for key in self.ordered_more_tools() {
            // 排序模式下在工具行与电源行之间插一条分组提示：前者决定预览台
            // 工具条的顺序，后者只影响弹层本身。
            if self.chrome.more_tools_reorder
                && !hint_done
                && !TOOLBAR_TOOLS.contains(&key.as_str())
            {
                children.Append(&self.more_tools_hint_element()?)?;
                hint_done = true;
            }
            if let Some(row) = rows.iter().find(|r| r.key == key) {
                children.Append(&row.row)?;
            }
        }
        Ok(())
    }

    /// 排序模式的分组提示条（懒构建；引用缓存在 Chrome 状态里供下次重排复用）。
    fn more_tools_hint_element(&mut self) -> Result<windows::UI::Xaml::UIElement> {
        if let Some(el) = self.chrome.more_tools_hint.clone() {
            return Ok(el);
        }
        let text = windows::UI::Xaml::Controls::TextBlock::new()?;
        text.SetText(windows::core::HSTRING::from("以下入口不显示在预览台工具条"))?;
        text.SetFontSize(12.0)?;
        text.SetForeground(&crate::ui::widgets::solid_brush("#98A2B3")?)?;
        text.SetTextAlignment(windows::UI::Xaml::TextAlignment::Center)?;
        let text_fe: windows::UI::Xaml::FrameworkElement = text.cast()?;
        text_fe.SetMargin(windows::UI::Xaml::Thickness {
            Left: 4.0,
            Top: 2.0,
            Right: 4.0,
            Bottom: 2.0,
        })?;
        let el: windows::UI::Xaml::UIElement = text.cast()?;
        self.chrome.more_tools_hint = Some(el.clone());
        Ok(el)
    }

    /// 「调整顺序」模式的行外观：显示上移 / 下移、隐藏右箭头。
    pub(crate) fn sync_more_tools_reorder_mode(&mut self) -> Result<()> {
        self.ensure_more_tool_rows()?;
        let reorder = self.chrome.more_tools_reorder;
        let ctx = self.chrome.more_tools_ctx;
        let rows = self.chrome.more_tool_rows.clone().unwrap_or_default();
        for row in &rows {
            // 排序模式全行可用（置灰行的上移 / 下移也必须能点——父按钮禁用会
            // 连带禁用子按钮）；非排序模式按设备上下文恢复置灰。
            let enabled = if reorder {
                true
            } else {
                match (ctx, row.key) {
                    (Some(ctx), "files" | "terminal" | "portmap") => ctx.online,
                    (Some(ctx), "watch") => ctx.online && !ctx.watch_forbid,
                    (Some(ctx), "wol") => ctx.wol_ready,
                    // 重启 / 关机：核心还没有远程电源指令（TODO，已提 core issue）
                    (_, "reboot" | "shutdown") => false,
                    _ => true,
                }
            };
            if let Ok(control) = row.row.cast::<windows::UI::Xaml::Controls::Control>() {
                control.SetIsEnabled(enabled)?;
            }
            let mode = if reorder {
                windows::UI::Xaml::Visibility::Visible
            } else {
                windows::UI::Xaml::Visibility::Collapsed
            };
            row.up.SetVisibility(mode)?;
            row.down.SetVisibility(mode)?;
            row.chevron.SetVisibility(if reorder {
                windows::UI::Xaml::Visibility::Collapsed
            } else {
                windows::UI::Xaml::Visibility::Visible
            })?;
        }
        let reorder_btn: windows::UI::Xaml::Controls::ContentControl =
            self.find::<windows::UI::Xaml::Controls::ContentControl>("MoreToolsReorderBtn")?;
        let _ = reorder_btn.SetContent(&windows::Foundation::PropertyValue::CreateString(
            windows::core::HSTRING::from(if reorder { "完成" } else { "调整顺序" }),
        )?);
        Ok(())
    }

    /// 更多工具的上移 / 下移：交换持久化顺序里的相邻键。
    pub(crate) fn move_more_tool(&mut self, key: &str, up: bool) -> Result<()> {
        let mut order = self.ordered_more_tools();
        let Some(pos) = order.iter().position(|k| k == key) else {
            return Ok(());
        };
        let target = if up {
            pos.saturating_sub(1)
        } else {
            (pos + 1).min(order.len() - 1)
        };
        if target == pos {
            return Ok(());
        }
        order.swap(pos, target);
        self.chrome.local_prefs.more_tools_order = order;
        self.save_local_prefs()?;
        Ok(())
    }

    /// 详情页工具条按更多工具的顺序重排（四个工具按钮 + 间隔线的列位置）。
    pub(crate) fn sync_p1_toolbar_order(&self) -> Result<()> {
        let order = self.ordered_more_tools();
        let tools = ["files", "watch", "terminal", "portmap"];
        let mut col = 0usize;
        for key in &order {
            if !tools.contains(&key.as_str()) {
                continue;
            }
            let name = match key.as_str() {
                "files" => "P1ToolFiles",
                "watch" => "P1ToolWatch",
                "terminal" => "P1ToolTerminal",
                "portmap" => "P1ToolPortmap",
                _ => unreachable!(),
            };
            if let Some(el) = self.find_opt::<windows::UI::Xaml::FrameworkElement>(name) {
                let _ = windows::UI::Xaml::Controls::Grid::SetColumn(&el, col as i32);
            }
            // 工具之间的分隔线（列 1/3/5/7）：跟随左侧工具的右缘
            if let Some(sep) = self
                .find_opt::<windows::UI::Xaml::FrameworkElement>(&format!("P1ToolSep{}", col / 2))
            {
                let _ = windows::UI::Xaml::Controls::Grid::SetColumn(&sep, (col + 1) as i32);
            }
            col += 2;
        }
        Ok(())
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

    /// 手动检查更新（「更多」菜单 / 设置页）：若正在下载则仅打开弹窗，否则后台拉取最新版。
    pub(crate) fn on_check_update(&mut self) -> Result<()> {
        self.open_modal(Modal::Update, "更新")?;
        if self.chrome.is_update_busy() {
            return self.render_update_modal();
        }
        self.chrome.update_progress = None;
        self.chrome.update = Some(UpdateView::Checking);
        self.render_update_modal()?;
        let mirror = self.prefs.lock().unwrap().update_mirror_url.clone();
        let events = self.sender();
        thread::spawn(move || {
            events.send(Event::UpdateCheckFinished(update_check::check_with_mirror(
                &mirror,
            )));
        });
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
        if result.is_ok() {
            self.chrome.last_silent_update_ok = Some(Instant::now());
        }
        if self.chrome.is_update_busy() {
            return Ok(());
        }
        self.chrome.update = Some(match result {
            Ok(check) if check.is_newer => UpdateView::Found(check),
            Ok(check) => UpdateView::Message(check.status_text()),
            Err(err) => UpdateView::Failed(err),
        });
        if matches!(self.chrome.update, Some(UpdateView::Found(_))) {
            let _ = self.set_visible("TitleUpdate", self.logged_in);
        }
        if self.chrome.modal == Some(Modal::Update) {
            return self.render_update_modal();
        }
        Ok(())
    }

    /// 按冷却与退避策略在后台静默检查更新，已发现新版时只更新标题栏提醒，不弹窗打扰。
    pub(crate) fn maybe_silent_update_check(&mut self) {
        if !self.chrome.local_prefs.auto_check_update || self.chrome.is_update_busy() {
            return;
        }
        let now = Instant::now();
        if !should_run_silent_update_check(
            now,
            self.chrome.silent_update_inflight,
            self.chrome.last_silent_update_ok,
            self.chrome.last_silent_update_attempt,
        ) {
            return;
        }
        self.chrome.silent_update_inflight = true;
        self.chrome.last_silent_update_attempt = Some(now);
        let mirror = self.prefs.lock().unwrap().update_mirror_url.clone();
        let events = self.sender();
        thread::spawn(move || {
            events.send(Event::SilentUpdateFinished(
                update_check::check_with_mirror(&mirror),
            ));
        });
    }

    /// 接收后台静默检查结果；仅在发现更高版本时点亮右上角提醒按钮。
    pub(crate) fn on_silent_update_finished(
        &mut self,
        result: std::result::Result<UpdateCheck, String>,
    ) -> Result<()> {
        self.chrome.silent_update_inflight = false;
        let Ok(check) = result else {
            return Ok(());
        };
        self.chrome.last_silent_update_ok = Some(Instant::now());
        if !check.is_newer {
            return Ok(());
        }
        self.on_update_available(check)
    }

    /// 后台静默检查发现新版本后更新缓存并点亮右上角提醒按钮。
    pub(crate) fn on_update_available(&mut self, check: UpdateCheck) -> Result<()> {
        if self.chrome.is_update_busy() {
            return Ok(());
        }
        self.chrome.update = Some(UpdateView::Found(check));
        let _ = self.set_visible("TitleUpdate", self.logged_in);
        if self.chrome.modal == Some(Modal::Update) {
            return self.render_update_modal();
        }
        Ok(())
    }

    /// 触发本机应用内下载、SHA-256 校验与安装升级。
    pub(crate) fn on_start_self_update(&mut self) -> Result<()> {
        let Some(UpdateView::Found(check)) = self.chrome.update.clone() else {
            return self.on_check_update();
        };
        let target_ver = check.latest.clone().unwrap_or_default();
        let Some(download_url) = check.download_url.clone() else {
            self.chrome.update_progress = Some(UpdateProgress {
                stage: UpdateStage::Failed,
                progress_pct: 0,
                downloaded_bytes: 0,
                total_bytes: check.asset_size,
                target_version: target_ver,
                message: "当前版本未附带安装包直链，请前往发布页面下载".to_string(),
                need_controller_relay: false,
                error: Some("当前版本未附带安装包直链，请前往发布页面下载".to_string()),
            });
            return self.render_update_modal();
        };
        let Some(expected_sha) = check
            .sha256
            .clone()
            .filter(|s| rc_client_core::updater::is_valid_sha256_hex(s))
        else {
            let msg =
                "当前 Release 缺少有效的 SHA-256 校验摘要，请前往发布页面手动下载".to_string();
            self.chrome.update_progress = Some(UpdateProgress {
                stage: UpdateStage::Failed,
                progress_pct: 0,
                downloaded_bytes: 0,
                total_bytes: check.asset_size,
                target_version: target_ver,
                message: msg.clone(),
                need_controller_relay: false,
                error: Some(msg),
            });
            return self.render_update_modal();
        };

        if self
            .chrome
            .update_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return self.show_toast("正在执行更新，请稍候");
        }

        self.chrome.update_cancel.store(false, Ordering::Release);
        self.chrome.update_progress = Some(UpdateProgress {
            stage: UpdateStage::Downloading,
            progress_pct: 0,
            downloaded_bytes: 0,
            total_bytes: check.asset_size,
            target_version: target_ver.clone(),
            message: format!("正在准备下载 v{target_ver}…"),
            need_controller_relay: false,
            error: None,
        });
        self.render_update_modal()?;

        let mirror = self.prefs.lock().unwrap().update_mirror_url.clone();
        let asset_name = check
            .asset_name
            .clone()
            .unwrap_or_else(|| format!("rabbitcontrol-win-v{target_ver}-setup.exe"));
        let is_setup_exe = check.is_setup_exe();
        let asset_size = check.asset_size;
        let running_flag = Arc::clone(&self.chrome.update_running);
        let cancel_flag = Arc::clone(&self.chrome.update_cancel);
        let events = self.sender();
        let target_ver_bg = target_ver.clone();

        if let Err(err) = thread::Builder::new()
            .name("rc-win-self-update".to_string())
            .spawn(move || {
                struct RunningGuard(Arc<AtomicBool>);
                impl Drop for RunningGuard {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _guard = RunningGuard(running_flag);

                let dest_path = match update_check::prepare_download_path(&asset_name) {
                    Ok(p) => p,
                    Err(err) => {
                        events.send(Event::UpdateInstallFinished(Err(err)));
                        return;
                    }
                };

                let mut last_pct: Option<u8> = None;
                let mut last_emit = std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_secs(1))
                    .unwrap_or_else(std::time::Instant::now);
                let mut progress_cb = |done: u64, total: u64| {
                    let effective_total = if total > 0 { total } else { asset_size };
                    let pct = if effective_total > 0 {
                        done.saturating_mul(100)
                            .checked_div(effective_total)
                            .unwrap_or(0)
                            .min(100) as u8
                    } else {
                        0
                    };
                    let should_emit = last_pct != Some(pct)
                        || last_emit.elapsed() >= std::time::Duration::from_millis(250);
                    if !should_emit {
                        return;
                    }
                    last_pct = Some(pct);
                    last_emit = std::time::Instant::now();
                    let msg = if cancel_flag.load(Ordering::Acquire) {
                        "正在取消下载…".to_string()
                    } else if effective_total > 0 && done >= effective_total {
                        "正在校验安装包 SHA-256 摘要…".to_string()
                    } else {
                        format!("正在下载 v{target_ver_bg}…")
                    };
                    let stage = if effective_total > 0 && done >= effective_total {
                        UpdateStage::Verifying
                    } else {
                        UpdateStage::Downloading
                    };
                    events.send(Event::UpdateProgress(UpdateProgress {
                        stage,
                        progress_pct: pct,
                        downloaded_bytes: done,
                        total_bytes: effective_total,
                        target_version: target_ver_bg.clone(),
                        message: msg,
                        need_controller_relay: false,
                        error: None,
                    }));
                };

                let final_size = match update_check::download_update_package(
                    &download_url,
                    &mirror,
                    &expected_sha,
                    &dest_path,
                    &cancel_flag,
                    &mut progress_cb,
                ) {
                    Ok(sz) => sz,
                    Err(err) => {
                        let _ = std::fs::remove_file(&dest_path);
                        events.send(Event::UpdateInstallFinished(Err(err)));
                        return;
                    }
                };

                if cancel_flag.load(Ordering::Acquire) {
                    let _ = std::fs::remove_file(&dest_path);
                    events.send(Event::UpdateInstallFinished(Err(
                        "已取消更新下载".to_string()
                    )));
                    return;
                }

                events.send(Event::UpdateProgress(UpdateProgress {
                    stage: UpdateStage::Installing,
                    progress_pct: 100,
                    downloaded_bytes: final_size,
                    total_bytes: final_size,
                    target_version: target_ver_bg,
                    message: if is_setup_exe {
                        "校验通过，正在启动安装程序…".to_string()
                    } else {
                        "校验通过，正在打开安装包所在目录…".to_string()
                    },
                    need_controller_relay: false,
                    error: None,
                }));

                let res = update_check::install_verified_package(&dest_path, is_setup_exe);
                if res.is_err() && is_setup_exe {
                    let _ = std::fs::remove_file(&dest_path);
                }
                events.send(Event::UpdateInstallFinished(res));
            })
        {
            self.chrome.update_running.store(false, Ordering::Release);
            let msg = format!("启动更新线程失败：{err}");
            self.chrome.update_progress = Some(UpdateProgress {
                stage: UpdateStage::Failed,
                progress_pct: 0,
                downloaded_bytes: 0,
                total_bytes: asset_size,
                target_version: target_ver,
                message: msg.clone(),
                need_controller_relay: false,
                error: Some(msg),
            });
            return self.render_update_modal();
        }
        Ok(())
    }

    /// 取消正在进行的更新包下载。
    pub(crate) fn on_cancel_self_update(&mut self) -> Result<()> {
        if !self.chrome.update_running.load(Ordering::Acquire) {
            return Ok(());
        }
        self.chrome.update_cancel.store(true, Ordering::Release);
        if let Some(p) = self.chrome.update_progress.as_mut() {
            p.message = "正在取消下载…".to_string();
        }
        if self.chrome.modal == Some(Modal::Update) {
            return self.render_update_modal();
        }
        Ok(())
    }

    /// 接收后台下载/校验/安装阶段推回的实时进度并刷新弹窗。
    pub(crate) fn on_update_progress(&mut self, progress: UpdateProgress) -> Result<()> {
        self.chrome.update_progress = Some(progress);
        if self.chrome.modal == Some(Modal::Update) {
            return self.render_update_modal();
        }
        Ok(())
    }

    /// 处理自更新安装阶段返回结果。
    pub(crate) fn on_update_install_finished(
        &mut self,
        result: std::result::Result<InstallOutcome, String>,
    ) -> Result<()> {
        self.chrome.update_running.store(false, Ordering::Release);
        let (target_ver, asset_size) = match &self.chrome.update {
            Some(UpdateView::Found(c)) => (c.latest.clone().unwrap_or_default(), c.asset_size),
            _ => (String::new(), 0),
        };
        match result {
            Ok(InstallOutcome::InstallerLaunched) => {
                self.chrome.update_progress = Some(UpdateProgress {
                    stage: UpdateStage::Restarting,
                    progress_pct: 100,
                    downloaded_bytes: asset_size,
                    total_bytes: asset_size,
                    target_version: target_ver,
                    message: "正在启动安装程序并退出旧版本…".to_string(),
                    need_controller_relay: false,
                    error: None,
                });
                if self.chrome.modal == Some(Modal::Update) {
                    let _ = self.render_update_modal();
                }
                crate::ui::shell::request_force_exit(self.hwnd);
                Ok(())
            }
            Ok(InstallOutcome::PortableReady(_path)) => {
                self.chrome.update_progress = Some(UpdateProgress {
                    stage: UpdateStage::Succeeded,
                    progress_pct: 100,
                    downloaded_bytes: asset_size,
                    total_bytes: asset_size,
                    target_version: target_ver,
                    message: "校验通过，已在资源管理器打开便携包所在目录，请解压覆盖".to_string(),
                    need_controller_relay: false,
                    error: None,
                });
                if self.chrome.modal == Some(Modal::Update) {
                    return self.render_update_modal();
                }
                self.show_toast("更新包校验通过，请在资源管理器中解压覆盖")
            }
            Err(err) => {
                self.chrome.update_progress = Some(UpdateProgress {
                    stage: UpdateStage::Failed,
                    progress_pct: 0,
                    downloaded_bytes: 0,
                    total_bytes: asset_size,
                    target_version: target_ver,
                    message: err.clone(),
                    need_controller_relay: false,
                    error: Some(err),
                });
                if self.chrome.modal == Some(Modal::Update) {
                    return self.render_update_modal();
                }
                Ok(())
            }
        }
    }

    /// 更新弹窗里的「查看发布页面」按钮。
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
        let progress = self.chrome.update_progress.clone();
        let (found, line, is_message, failed, checking) = match &view {
            Some(UpdateView::Found(check)) => (Some(check.clone()), None, false, false, false),
            Some(UpdateView::Message(text)) => (None, Some(text.clone()), true, false, false),
            Some(UpdateView::Failed(text)) => (None, Some(text.clone()), false, true, false),
            Some(UpdateView::Checking) | None => (None, None, false, false, true),
        };
        self.set_visible("UpdateFound", found.is_some())?;
        self.set_visible("UpdateMessage", checking || line.is_some())?;
        self.set_visible("UpdateRetry", failed || is_message)?;
        if let Some(btn) = self.find_opt::<ContentControl>("UpdateRetry") {
            let label = if is_message { "重新检查" } else { "重试" };
            let _ = btn.SetContent(&windows::Foundation::PropertyValue::CreateString(
                HSTRING::from(label),
            )?);
        }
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
            self.label(
                "UpdateVersion",
                &format!("发现新版本 v{} → v{version}", update_check::CURRENT_VERSION),
            )?;
            let date = check.published_date();
            let size_hint = if check.asset_size > 0 {
                format!(
                    " · 安装包约 {}",
                    update_check::format_bytes(check.asset_size)
                )
            } else {
                String::new()
            };
            self.label("UpdateDate", &format!("发布于 {date}{size_hint}"))?;
            let notes = check.plain_notes();
            self.label(
                "UpdateNotes",
                if notes.is_empty() {
                    "这次更新没有写更新说明"
                } else {
                    &notes
                },
            )?;

            let has_verified_asset = check.download_url.is_some()
                && check
                    .sha256
                    .as_deref()
                    .is_some_and(rc_client_core::updater::is_valid_sha256_hex);

            let stage = progress.as_ref().map(|p| p.stage);
            let show_progress = matches!(
                stage,
                Some(
                    UpdateStage::Downloading
                        | UpdateStage::Verifying
                        | UpdateStage::Installing
                        | UpdateStage::Restarting
                        | UpdateStage::Succeeded
                )
            );
            self.set_visible("UpdateProgressBox", show_progress)?;
            if show_progress {
                if let Some(p) = &progress {
                    let pct = p.progress_pct.min(100) as f64;
                    if let Some(bar) = self.find_opt::<ProgressBar>("UpdateProgressBar") {
                        let _ = bar.cast::<RangeBase>().and_then(|rb| rb.SetValue(pct));
                    }
                    let _ = self.label("UpdateProgressStage", &p.message);
                    let bytes_text = if p.total_bytes > 0 {
                        format!(
                            "{} / {} ({}%)",
                            update_check::format_bytes(p.downloaded_bytes),
                            update_check::format_bytes(p.total_bytes),
                            p.progress_pct.min(100)
                        )
                    } else if p.progress_pct > 0 {
                        format!("{}%", p.progress_pct.min(100))
                    } else {
                        String::new()
                    };
                    let _ = self.label("UpdateProgressBytes", &bytes_text);
                }
            }

            let err_msg = match progress.as_ref() {
                Some(p) if p.stage == UpdateStage::Failed => {
                    p.error.clone().or_else(|| Some(p.message.clone()))
                }
                _ if !has_verified_asset => {
                    Some("该版本暂未找到已校验的安装包，请前往发布页面手动下载".to_string())
                }
                _ => None,
            };
            self.set_visible("UpdateErrorText", err_msg.is_some())?;
            if let Some(msg) = err_msg {
                let _ = self.label("UpdateErrorText", &msg);
            }

            let is_downloading = matches!(
                stage,
                Some(UpdateStage::Downloading | UpdateStage::Verifying)
            );
            let is_installing = matches!(
                stage,
                Some(UpdateStage::Installing | UpdateStage::Restarting)
            );
            let cancel_requested = self.chrome.update_cancel.load(Ordering::Acquire);

            self.set_visible("UpdateCancel", is_downloading)?;
            if let Some(cancel_btn) = self.find_opt::<Control>("UpdateCancel") {
                let _ = cancel_btn.SetIsEnabled(is_downloading && !cancel_requested);
            }
            if let Some(open_btn) = self.find_opt::<Control>("UpdateOpenPage") {
                let _ = open_btn.SetIsEnabled(!is_downloading && !is_installing);
            }

            self.set_visible("UpdateDownload", has_verified_asset)?;
            if let Some(dl_btn) = self.find_opt::<ContentControl>("UpdateDownload") {
                let btn_label = match stage {
                    Some(UpdateStage::Downloading) => "更新中…",
                    Some(UpdateStage::Verifying) => "校验中…",
                    Some(UpdateStage::Installing) => "正在安装…",
                    Some(UpdateStage::Restarting) => "正在重启…",
                    Some(UpdateStage::Succeeded) => "重新下载",
                    _ => "立即下载并更新",
                };
                let _ = dl_btn.SetContent(&windows::Foundation::PropertyValue::CreateString(
                    HSTRING::from(btn_label),
                )?);
            }
            if let Some(dl_ctrl) = self.find_opt::<Control>("UpdateDownload") {
                let _ =
                    dl_ctrl.SetIsEnabled(has_verified_asset && !is_downloading && !is_installing);
            }
        } else {
            self.set_visible("UpdateProgressBox", false)?;
            self.set_visible("UpdateErrorText", false)?;
            self.set_visible("UpdateCancel", false)?;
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

/// 判断当前时刻是否满足后台静默检查更新的冷却与退避条件。
pub(crate) fn should_run_silent_update_check(
    now: Instant,
    inflight: bool,
    last_ok: Option<Instant>,
    last_attempt: Option<Instant>,
) -> bool {
    if inflight {
        return false;
    }
    if last_ok.is_some_and(|t| now.saturating_duration_since(t) < SILENT_UPDATE_TTL) {
        return false;
    }
    if last_attempt.is_some_and(|t| now.saturating_duration_since(t) < SILENT_UPDATE_RETRY_BACKOFF)
    {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{
        account_meta, should_run_silent_update_check, validate_new_password,
        SILENT_UPDATE_RETRY_BACKOFF, SILENT_UPDATE_TTL,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn silent_update_check_respects_inflight_ttl_and_backoff() {
        let base = Instant::now();
        assert!(should_run_silent_update_check(base, false, None, None));
        assert!(!should_run_silent_update_check(base, true, None, None));

        // 10 分钟 TTL 内不重复检查
        assert!(!should_run_silent_update_check(
            base + Duration::from_secs(120),
            false,
            Some(base),
            Some(base),
        ));
        assert!(should_run_silent_update_check(
            base + SILENT_UPDATE_TTL,
            false,
            Some(base),
            Some(base),
        ));

        // 失败（无 last_ok）时 60 秒内退避，到期后允许重试
        assert!(!should_run_silent_update_check(
            base + Duration::from_secs(30),
            false,
            None,
            Some(base),
        ));
        assert!(should_run_silent_update_check(
            base + SILENT_UPDATE_RETRY_BACKOFF,
            false,
            None,
            Some(base),
        ));
    }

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
