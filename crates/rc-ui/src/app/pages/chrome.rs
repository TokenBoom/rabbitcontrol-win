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
    Border, ContentControl, Control, Image, MenuFlyoutItem, PasswordBox, PathIcon, ProgressBar,
    ScrollViewer, StackPanel, TextBlock, Viewbox,
};
use windows::UI::Xaml::Media::Animation::Storyboard;
use windows::UI::Xaml::RoutedEventHandler;
use windows::UI::Xaml::{Application, FrameworkElement, Markup::XamlReader};

use rc_client_core::ui_error::{ErrorAction, ErrorPresentation, ErrorSeverity, UiError};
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
    /// 文件传输同名冲突确认（跳过 / 自动重命名 / 覆盖）。
    TransferConflict,
    /// 虚拟显示器驱动安装/卸载显式用户确认弹窗。
    VddDriverConfirm,
    /// 远程重启 / 关机二次确认弹窗。
    PowerConfirm,
    /// 独立模式本机收到远程重启 / 关机时的本地倒计时确认弹窗。
    HostPowerConfirm,
}

/// 模态框的面板与它的名字（XAML 里同名的 `StackPanel`）。
const MODAL_PANELS: [(&str, Modal); 15] = [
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
    ("ModalTransferConflict", Modal::TransferConflict),
    ("ModalVddDriverConfirm", Modal::VddDriverConfirm),
    ("ModalPowerConfirm", Modal::PowerConfirm),
    ("ModalHostPowerConfirm", Modal::HostPowerConfirm),
];

/// 关模态框时顺手清空的密码框（不清的话下次打开还留着上次输到一半的）。
const MODAL_SECRETS: [&str; 7] = [
    "PasswordCurrent",
    "PasswordNew",
    "PasswordNewConfirm",
    "LockKeyInput",
    "LockKeyConfirm",
    "LockUnlockInput",
    "DeviceAutoUnlockPwBox",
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

/// 「更多工具」的设备上下文：决定弹层的行与预览台工具条槽位的置灰
/// （打开弹层、渲染设备控制页时各取一次快照，见 [`App::more_tools_ctx_for`]）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct MoreToolsCtx {
    /// 目标设备当前是否在线。
    pub online: bool,
    /// 目标设备是否为当前本机。
    pub is_local: bool,
    /// 是否禁止观看模式（该设备已有活跃会话）。
    pub watch_forbid: bool,
    /// 远程开机是否可尝试（服务端权威 `wol_reachable` 或旧服本地回退判定）。
    pub wol_ready: bool,
    /// 远程重启 / 关机是否可用（在线 + 非本机 + `allow_remote_control && power_control_capable`）。
    pub power_ready: bool,
    /// 远程开机悬停说明。
    pub wol_hint: Option<&'static str>,
    /// 远程重启 / 关机悬停说明。
    pub power_hint: Option<&'static str>,
}

/// 「更多工具」里的一个工具在界面上的资料：键集合必须与
/// `MORE_TOOL_KEYS_DEFAULT` 一致（单测守着），数组顺序即弹层里固定的行序。
pub(crate) struct MoreToolSpec {
    /// 持久化排序里存的标识。
    pub key: &'static str,
    /// 显示名（弹层的行与预览台工具条的槽位共用）。
    pub label: &'static str,
    /// 图标：`assets/icons.xaml` 里的 `Geo.*` 资源键。
    pub geo: &'static str,
}

pub(crate) const MORE_TOOLS: [MoreToolSpec; 7] = [
    MoreToolSpec {
        key: "files",
        label: "文件传输",
        geo: "Geo.folder-symlink",
    },
    MoreToolSpec {
        key: "watch",
        label: "观看模式",
        geo: "Geo.eye",
    },
    MoreToolSpec {
        key: "terminal",
        label: "远程终端",
        geo: "Geo.square-terminal",
    },
    MoreToolSpec {
        key: "portmap",
        label: "端口映射",
        geo: "Geo.unplug",
    },
    MoreToolSpec {
        key: "wol",
        label: "远程开机",
        geo: "Geo.power",
    },
    MoreToolSpec {
        key: "reboot",
        label: "重启",
        geo: "Geo.rotate-cw",
    },
    MoreToolSpec {
        key: "shutdown",
        label: "关机",
        geo: "Geo.power",
    },
];

pub(crate) fn more_tool_spec(key: &str) -> Option<&'static MoreToolSpec> {
    MORE_TOOLS.iter().find(|spec| spec.key == key)
}

/// 一个工具现在能不能用：弹层的行、预览台工具条的槽位、点击时的复核共用这一条规则。
pub(crate) fn more_tool_enabled(key: &str, ctx: Option<MoreToolsCtx>) -> bool {
    let Some(ctx) = ctx else {
        return false;
    };
    match key {
        "files" | "terminal" | "portmap" => ctx.online,
        "watch" => ctx.online && !ctx.watch_forbid,
        "wol" => ctx.wol_ready,
        "reboot" | "shutdown" => ctx.online && !ctx.is_local && ctx.power_ready,
        _ => false,
    }
}

/// 按工具键与设备上下文返回可选悬停说明（用于 O1 弹层行与预览台工具条槽位）。
pub(crate) fn more_tool_tooltip(key: &str, ctx: Option<MoreToolsCtx>) -> Option<&'static str> {
    let ctx = ctx?;
    match key {
        "wol" => ctx.wol_hint,
        "reboot" | "shutdown" => ctx.power_hint,
        _ => None,
    }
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
    /// 更新说明富文本渲染缓存与 `Hyperlink.Click` 句柄表。
    pub update_notes_cache: crate::ui::markdown::MarkdownRenderCache,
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
    /// 设备控制页上「更多工具」的上下文：弹层的行与预览台工具条共用
    /// （见 [`App::more_tools_ctx_for`]）。
    pub more_tools_ctx: Option<MoreToolsCtx>,
    /// 预览台工具条：4 个通用槽位，内容跟随「更多工具」的排序。
    pub toolbar: Toolbar,
    /// 设备信息弹窗的「复制信息」纯文本（打开弹窗时按当前数据组装）。
    pub device_info_copy_text: Option<String>,
    /// 设置页最近一次纯 DXGI 枚举到的物理硬件显卡列表。
    pub gpu_adapters: Vec<rc_d3d11::HardwareAdapterDesc>,
    /// 「编码显卡」下拉框已同步的下标（用于回填回声去重）。
    pub encode_gpu_synced_idx: Option<usize>,
    /// 「解码显卡」下拉框已同步的下标（用于回填回声去重）。
    pub decode_gpu_synced_idx: Option<usize>,
    /// 编码显卡是否处于「上次所选卡离线、临时回退主显示卡」状态。
    pub encode_gpu_fallback: bool,
    /// 解码显卡是否处于「上次所选卡离线、临时回退主显示卡」状态。
    pub decode_gpu_fallback: bool,
    /// 程序同步填充/回填显卡下拉框时置 `true`，阻止 `SelectionChanged` 闭包投递误操作事件。
    pub gpu_combo_suppress: Arc<AtomicBool>,
    /// 程序同步回填「静止画面无损文字锐化」开关时置 `true`，阻止 `Toggled` 闭包投递误操作/锁屏误触发事件。
    pub refine_toggle_suppress: Arc<AtomicBool>,
    /// 程序同步回填设置页「画质偏好」下拉框时置 `true`，阻止 `SelectionChanged` 闭包投递误操作事件。
    pub quality_combo_suppress: Arc<AtomicBool>,
    /// 上一次刷新设置页显卡副标题时的 Core 硬件能力修订号。
    pub gpu_caps_last_rev: u64,
    /// 上一次刷新设置页显卡副标题时后台探测是否正在进行。
    pub gpu_caps_last_probing: bool,
    /// 快速连续切卡时若前一次硬件探测仍在途，记录一次合并待重探标记，待在途探测落盘后自动补发。
    pub gpu_reprobe_pending: bool,
    /// 统一结构化错误常驻横幅当前挂接的推荐动作（与弹窗独立，避免互相覆写）。
    pub banner_error_action: Option<ErrorAction>,
    /// 统一结构化错误常驻横幅可复制诊断文本（错误码 + 详情）。
    pub banner_error_copy_text: String,
    /// `Modal::Notice` 当前挂接的推荐动作。
    pub notice_error_action: Option<ErrorAction>,
    /// `Modal::Notice` 可复制诊断文本（错误码 + 详情）。
    pub notice_error_copy_text: String,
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
        self.click("TransferConflictSkip", Action::TransferConflictDecide(0))?;
        self.click("TransferConflictRename", Action::TransferConflictDecide(1))?;
        self.click(
            "TransferConflictOverwrite",
            Action::TransferConflictDecide(2),
        )?;
        self.menu_item("MenuSecurityLock", Action::OpenSecurityLock)?;
        self.menu_item("MenuSettings", Action::Nav(Page::Settings))?;
        self.menu_item("MenuFeedback", Action::OpenFeedback)?;
        self.menu_item("MenuCheckUpdate", Action::CheckUpdate)?;
        self.menu_item("MenuAbout", Action::OpenAbout)?;
        self.menu_item("MenuQuitApp", Action::QuitApp)?;
        self.click("UpdateRestartNowBtn", Action::UpdateRestartNow)?;
        self.click("UpdateRestartDismissBtn", Action::UpdateRestartDismiss)?;
        self.click("PowerCountdownCancelBtn", Action::PowerCountdownCancel)?;
        self.click("PowerConfirmCancelBtn", Action::PowerConfirmCancel)?;
        self.click("PowerConfirmSubmitBtn", Action::PowerConfirmSubmit)?;
        self.click("HostPowerConfirmCancelBtn", Action::HostPowerConfirmCancel)?;
        self.click("HostPowerConfirmNowBtn", Action::HostPowerConfirmNow)?;
        self.click("UiErrorBannerActionBtn", Action::UiErrorBannerTrigger)?;
        self.click("UiErrorBannerDismissBtn", Action::UiErrorBannerDismiss)?;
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
        self.click("NoticeActionBtn", Action::NoticeErrorTrigger)?;
        self.click("NoticeOk", Action::ModalClose)?;
        // 接管确认（流程在 session_view.rs）
        self.click("TakeoverCancel", Action::TakeoverCancel)?;
        self.click("TakeoverConfirm", Action::TakeoverConfirm)?;
        // 设备信息、移除确认与 O1 更多工具
        self.click("DeviceInfoClose", Action::ModalClose)?;
        self.click("DeviceInfoCopyBtn", Action::DeviceInfoCopy)?;
        self.click("DeviceInfoRenameBtn", Action::DeviceInfoRename)?;
        self.click("DeviceInfoRemoveBtn", Action::DeviceInfoRemove)?;
        self.switch_toggled_suppressed(
            "DeviceAutoUnlockToggle",
            Action::DeviceAutoUnlockToggled(false),
            std::sync::Arc::clone(&self.auto_unlock.device_info_toggle_suppress),
        )?;
        self.click("DeviceAutoUnlockEditBtn", Action::DeviceAutoUnlockEditOpen)?;
        self.click("DeviceAutoUnlockClearBtn", Action::DeviceAutoUnlockClear)?;
        self.click(
            "DeviceAutoUnlockCancelBtn",
            Action::DeviceAutoUnlockEditCancel,
        )?;
        self.click("DeviceAutoUnlockSaveBtn", Action::DeviceAutoUnlockSave)?;
        self.key_enter("DeviceAutoUnlockPwBox", Action::DeviceAutoUnlockSave)?;
        self.click("RemoveDeviceCancel", Action::ModalClose)?;
        self.click("RemoveDeviceConfirm", Action::RemoveDeviceConfirm)?;
        self.click("MoreToolFilesBtn", Action::MoreToolsPick(0))?;
        self.click("MoreToolWatchBtn", Action::MoreToolsPick(1))?;
        self.click("MoreToolTerminalBtn", Action::MoreToolsPick(2))?;
        self.click("MoreToolPortmapBtn", Action::MoreToolsPick(3))?;
        self.click("MoreToolWolBtn", Action::MoreToolsPick(4))?;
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
        // 独立模式本机收到远程重启/关机倒计时期间，禁止其他非关键弹窗静默覆盖倒计时确认窗
        if self.chrome.modal == Some(Modal::HostPowerConfirm) && modal != Modal::HostPowerConfirm {
            return Ok(());
        }
        let was_open = self.chrome.modal.is_some();
        if modal != Modal::VddDriverConfirm {
            self.vdd_confirm_mode = None;
        }
        if modal != Modal::Notice {
            self.chrome.notice_error_action = None;
            self.chrome.notice_error_copy_text.clear();
        }
        if modal != Modal::DeviceInfo && self.chrome.modal == Some(Modal::DeviceInfo) {
            self.device_info_target = None;
            self.on_device_info_modal_closed();
        }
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
            self.pending_launch_target = None;
            if self.term.host.is_some()
                && self.session.is_none()
                && self.connect_cancel_flag.is_none()
                && self.pending_reconnect_tick.is_none()
            {
                let _ = self.on_terminal_session_disconnected("连接已断开", false);
            }
        }
        self.takeover_watch_only = None;
        self.device_info_target = None;
        self.on_device_info_modal_closed();
        self.remove_target = None;
        self.more_tools_target = None;
        self.vdd_confirm_mode = None;
        self.power_ctrl.confirm_draft = None;
        self.chrome.notice_error_action = None;
        self.chrome.notice_error_copy_text.clear();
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
        self.init_device_info_auto_unlock(
            device_id,
            is_local,
            super::devices::is_mobile_os(&device.os),
        )?;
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
        let name = self.device_name_of(&device);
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
        self.chrome.more_tools_ctx = Some(self.more_tools_ctx_for(&device));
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
        for key in self.ordered_more_tools() {
            if let Some(row) = rows.iter().find(|r| r.key == key) {
                children.Append(&row.row)?;
            }
        }
        Ok(())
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
            let enabled = reorder || more_tool_enabled(row.key, ctx);
            if let Ok(control) = row.row.cast::<windows::UI::Xaml::Controls::Control>() {
                control.SetIsEnabled(enabled)?;
            }
            if !reorder {
                if let Some(tip) = more_tool_tooltip(row.key, ctx) {
                    if let Ok(val) =
                        windows::Foundation::PropertyValue::CreateString(HSTRING::from(tip))
                    {
                        let _ =
                            windows::UI::Xaml::Controls::ToolTipService::SetToolTip(&row.row, val);
                    }
                } else {
                    let _ = windows::UI::Xaml::Controls::ToolTipService::SetToolTip(&row.row, None);
                }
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

    /// 设备控制页上「更多工具」的上下文：弹层的行与预览台工具条共用同一份判定，
    /// 两处的置灰不会各说各话。
    pub(crate) fn more_tools_ctx_for(
        &self,
        device: &rc_client_core::auth_client::MyDeviceInfo,
    ) -> MoreToolsCtx {
        let active_on_device = self
            .session
            .as_ref()
            .is_some_and(|s| s.target_id == device.device_id && s.handle.is_running());
        let online = self
            .online_override
            .get(&device.device_id)
            .copied()
            .unwrap_or(device.online);
        let is_local = self.auth.server_config().cached_device_id.as_deref()
            == Some(device.device_id.as_str());
        let local_ips = if device.wol_reachable.is_none() && !device.last_lan_addrs.is_empty() {
            super::power_ctrl::local_private_ipv4_addrs()
        } else {
            Vec::new()
        };
        let (wol_ready, wol_hint) = super::power_ctrl::wol_reachability_for_device(
            device,
            online,
            active_on_device,
            &local_ips,
        );
        let (power_ready, power_hint) =
            super::power_ctrl::power_ready_for_device(device, online, is_local);
        MoreToolsCtx {
            online,
            is_local,
            watch_forbid: active_on_device,
            wol_ready,
            power_ready,
            wol_hint,
            power_hint,
        }
    }

    /// 预览台工具条跟上「更多工具」的排序：前四名填进 4 个通用槽位（见 [`Toolbar`]）。
    ///
    /// 工具条是设备控制页的装饰内容：同步出错只在 [`Toolbar::sync`] 里记一条日志，
    /// 不能让整页的渲染跟着中断（以前在这里 `?` 冒泡，图标换不上时整页后半段都没渲染）。
    pub(crate) fn sync_p1_toolbar_order(&mut self) {
        let order = self.ordered_more_tools();
        let ctx = self.chrome.more_tools_ctx;
        let root = self.root.clone();
        self.chrome.toolbar.sync(&root, &order, ctx);
    }

    /// 按 core 错误目录完整展示结构化错误（对齐 `presentation` / `severity` / `code` / `detail` / `action`）。
    ///
    /// - `Inline`：写进调用方指定的文字位（附带错误码便于排查）；
    /// - `Banner`：在主窗口顶部常驻展示可关闭横幅（按 `severity` 着色，含 `code` / `detail` 与可点击 `action` 按钮）；
    /// - `Modal`：弹出 `Modal::Notice` 提示框（含 `message` / `suggestion` / `detail` / `code` 与 `action` 按钮）；
    /// - `Toast`：底部 3 秒轻提示。
    pub(crate) fn show_ui_error(&mut self, ui: &UiError, inline: &str) -> Result<()> {
        let copy_text = format_ui_error_copy_text(ui);
        let action = (ui.action != ErrorAction::None).then_some(ui.action);
        let action_label = ui_error_action_label(ui.action);
        match ui.presentation {
            ErrorPresentation::Inline => {
                let mut text = ui_error_text(ui);
                if !ui.code.trim().is_empty() {
                    text.push_str(&format!(" [{}]", ui.code.trim()));
                }
                self.label(inline, &text)
            }
            ErrorPresentation::Modal => {
                self.label("NoticeMessage", &ui.message)?;
                let suggestion = if ui.suggestion.trim().is_empty() {
                    String::new()
                } else {
                    format!("建议：{}", ui.suggestion.trim())
                };
                self.label("NoticeSuggestion", &suggestion)?;
                self.set_visible("NoticeSuggestion", !suggestion.is_empty())?;
                let detail = ui
                    .detail
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("详细信息：{s}"))
                    .unwrap_or_default();
                self.label("NoticeDetail", &detail)?;
                self.set_visible("NoticeDetail", !detail.is_empty())?;
                let code_text = if ui.code.trim().is_empty() {
                    String::new()
                } else {
                    format!("错误码：{}", ui.code.trim())
                };
                self.label("NoticeCode", &code_text)?;
                self.set_visible("NoticeCode", !code_text.is_empty())?;
                self.chrome.notice_error_action = action;
                self.chrome.notice_error_copy_text = copy_text;
                if let Some(btn_label) = action_label {
                    self.set_button_label("NoticeActionBtn", btn_label);
                    self.set_visible("NoticeActionBtn", true)?;
                } else {
                    self.set_visible("NoticeActionBtn", false)?;
                }
                self.open_modal(Modal::Notice, &ui.title)
            }
            ErrorPresentation::Banner => {
                self.label("UiErrorBannerTitle", &ui.title)?;
                let code_text = if ui.code.trim().is_empty() {
                    String::new()
                } else {
                    format!("[{}]", ui.code.trim())
                };
                self.label("UiErrorBannerCode", &code_text)?;
                self.set_visible("UiErrorBannerCode", !code_text.is_empty())?;
                let body = if ui.suggestion.trim().is_empty() {
                    ui.message.clone()
                } else if ui.message.trim().is_empty() {
                    ui.suggestion.clone()
                } else {
                    format!("{} {}", ui.message.trim(), ui.suggestion.trim())
                };
                self.label("UiErrorBannerBody", &body)?;
                let detail = ui
                    .detail
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("详细信息：{s}"))
                    .unwrap_or_default();
                self.label("UiErrorBannerDetail", &detail)?;
                self.set_visible("UiErrorBannerDetail", !detail.is_empty())?;
                self.apply_ui_error_banner_severity(ui.severity);
                self.chrome.banner_error_action = action;
                self.chrome.banner_error_copy_text = copy_text;
                if let Some(btn_label) = action_label {
                    self.set_button_label("UiErrorBannerActionBtn", btn_label);
                    self.set_visible("UiErrorBannerActionBtn", true)?;
                } else {
                    self.set_visible("UiErrorBannerActionBtn", false)?;
                }
                self.set_visible("UiErrorBanner", true)
            }
            ErrorPresentation::Toast => {
                let text = ui_error_text(ui);
                self.show_toast(&text)
            }
        }
    }

    fn set_button_label(&self, name: &str, label: &str) {
        if let Some(btn) = self.find_opt::<ContentControl>(name) {
            if let Ok(val) = windows::Foundation::PropertyValue::CreateString(HSTRING::from(label))
            {
                let _ = btn.SetContent(&val);
            }
        }
    }

    fn apply_ui_error_banner_severity(&self, severity: ErrorSeverity) {
        let (bg, border, title) = ui_error_banner_palette(severity);
        if let Some(el) = self.find_opt::<Border>("UiErrorBanner") {
            if let Ok(b) = widgets::solid_brush(bg) {
                let _ = el.SetBackground(&b);
            }
            if let Ok(b) = widgets::solid_brush(border) {
                let _ = el.SetBorderBrush(&b);
            }
        }
        if let Some(el) = self.find_opt::<TextBlock>("UiErrorBannerTitle") {
            if let Ok(b) = widgets::solid_brush(title) {
                let _ = el.SetForeground(&b);
            }
        }
    }

    pub(crate) fn dismiss_ui_error_banner(&mut self) -> Result<()> {
        self.chrome.banner_error_action = None;
        self.chrome.banner_error_copy_text.clear();
        self.set_visible("UiErrorBanner", false)
    }

    pub(crate) fn on_ui_error_action(&mut self, from_banner: bool) -> Result<()> {
        let peeked = if from_banner {
            self.chrome.banner_error_action
        } else {
            self.chrome.notice_error_action
        };
        let Some(action) = peeked else {
            return Ok(());
        };
        // 安全锁定期间禁止通过错误横幅/弹窗的 Relogin / ChangePassword 绕过客户端安全锁定
        if self.client_lock.locked
            && matches!(action, ErrorAction::Relogin | ErrorAction::ChangePassword)
        {
            return self.explain_lock();
        }
        let copy_text = if from_banner {
            self.chrome.banner_error_action = None;
            let copy = std::mem::take(&mut self.chrome.banner_error_copy_text);
            let _ = self.set_visible("UiErrorBanner", false);
            copy
        } else {
            self.chrome.notice_error_action = None;
            let copy = std::mem::take(&mut self.chrome.notice_error_copy_text);
            let _ = self.close_modal();
            copy
        };
        match action {
            ErrorAction::Retry => {
                if !self.proxy_mode && self.host_rt.handle.is_some() {
                    let _ = self.host_rt.refresh_mtls(&self.auth.manager());
                }
                if self.logged_in {
                    self.refresh_devices_silently()?;
                }
                self.show_toast("已发起重试")
            }
            ErrorAction::Relogin => {
                if self.logged_in {
                    self.do_logout()
                } else {
                    self.show_login_form("")
                }
            }
            ErrorAction::ChangePassword => {
                if self.logged_in {
                    self.on_open_change_password()
                } else {
                    self.show_login_form("")
                }
            }
            ErrorAction::OpenSettings | ErrorAction::OpenPermissions => {
                if self.logged_in {
                    self.page = Page::Settings;
                    self.show_page(Page::Settings)
                } else {
                    self.open_gate_server_view(self.auth.server_config().is_configured())
                }
            }
            ErrorAction::ContactAdmin => {
                if !copy_text.is_empty() {
                    super::super::copy_to_clipboard(&copy_text);
                }
                self.show_toast("已复制错误码与详情，请联系管理员排查")
            }
            ErrorAction::None => Ok(()),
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
        self.password_change_in_flight = true;
        let manager = self.auth.manager();
        let server_path = self.auth.server_path();
        let proxy_mode = self.proxy_mode;
        let events = self.sender();
        thread::spawn(move || {
            let result = crate::biz::auth::change_password_unified(
                &manager,
                &server_path,
                &current,
                &new,
                proxy_mode,
            );
            events.send(Event::PasswordChanged(result));
        });
        Ok(())
    }

    pub(crate) fn on_password_changed(
        &mut self,
        result: std::result::Result<Option<u64>, String>,
    ) -> Result<()> {
        self.password_change_in_flight = false;
        self.find::<windows::UI::Xaml::Controls::Control>("PasswordChangeSubmit")?
            .SetIsEnabled(true)?;
        match result {
            Ok(new_epoch) => {
                if let Some(epoch) = new_epoch {
                    if self.daemon_managed_cached {
                        self.known_auth_epoch = self.known_auth_epoch.max(epoch);
                    }
                }
                // 3 秒宽限窗（60 × 50ms）：屏蔽便携/纳管模式下改密前旧信令晚到的 `password_changed` 自踢线
                self.password_change_grace_until_tick = Some(self.tick + 60);
                if !self.proxy_mode {
                    let _ = self.host_rt.refresh_mtls(&self.auth.manager());
                    // 独立回退模式下改密后旧信令连接可能已被服务端断开：用新令牌与新证书立即重建信令
                    self.sync_signal_from_prefs();
                }
                let _ = self.refresh_cert_status();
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
        let proxy_mode = self.proxy_mode;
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

                if is_setup_exe {
                    if proxy_mode {
                        // 启动安装程序前先通知常驻后台代理发送 ByeReason::SessionSwitching，供远端主控无缝重连
                        crate::biz::agent_proxy::proxy_prepare_update_restart();
                    } else {
                        events.send(Event::PrepareRemoteUpdateRestart);
                        std::thread::sleep(Duration::from_millis(150));
                    }
                }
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
                // 自更新安装程序已接管：走专用 UpdateExit 退出 rc-ui，绝不置位 FullExit 写 ManualStop=1
                crate::ui::shell::request_update_exit(self.hwnd);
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
            if let Some(host) = self.find_opt::<StackPanel>("UpdateNotesHost") {
                let scroll = self.find_opt::<ScrollViewer>("UpdateNotesScroll");
                let events = self.sender();
                if let Err(err) = crate::ui::markdown::render_update_notes(
                    &host,
                    scroll.as_ref(),
                    &mut self.chrome.update_notes_cache,
                    &check.notes,
                    move |url| events.send(Event::Click(Action::OpenExternalUrl(url))),
                ) {
                    tracing::warn!("[update] 渲染更新说明失败：{err}");
                }
            }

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
            if let Some(host) = self.find_opt::<StackPanel>("UpdateNotesHost") {
                if let Err(err) = crate::ui::markdown::clear_update_notes(
                    &host,
                    &mut self.chrome.update_notes_cache,
                ) {
                    tracing::warn!("[update] 清空更新说明失败：{err}");
                }
            }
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

/// 预览台工具条的槽位数（`view.xaml` 里 P1ToolSlot0 … P1ToolSlot3）。
pub(crate) const TOOLBAR_SLOTS: usize = 4;

/// 工具条一个槽位该显示的内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolbarSlot {
    /// 工具键。
    pub key: String,
    /// 现在能不能点。
    pub enabled: bool,
}

/// 4 个槽位各显示什么：按「更多工具」的排序取前四名——任何工具都能上工具条。
/// 没有设备上下文（`ctx` 为 `None`）时槽位照排，但全部置灰。
pub(crate) fn toolbar_plan(
    order: &[String],
    ctx: Option<MoreToolsCtx>,
) -> [Option<ToolbarSlot>; TOOLBAR_SLOTS] {
    let mut plan: [Option<ToolbarSlot>; TOOLBAR_SLOTS] = std::array::from_fn(|_| None);
    for (slot, key) in plan.iter_mut().zip(order) {
        *slot = Some(ToolbarSlot {
            key: key.clone(),
            enabled: more_tool_enabled(key, ctx),
        });
    }
    plan
}

/// 槽位按钮 / 图标宿主 / 文字在 `view.xaml` 里的名字（下标即槽位序号）。
const SLOT_BUTTONS: &[&str] = &["P1ToolSlot0", "P1ToolSlot1", "P1ToolSlot2", "P1ToolSlot3"];
const SLOT_ICON_HOSTS: &[&str] = &[
    "P1ToolSlot0Icon",
    "P1ToolSlot1Icon",
    "P1ToolSlot2Icon",
    "P1ToolSlot3Icon",
];
const SLOT_LABELS: &[&str] = &[
    "P1ToolSlot0Label",
    "P1ToolSlot1Label",
    "P1ToolSlot2Label",
    "P1ToolSlot3Label",
];
// 三张名字表必须一槽一行，否则同步时会越界
const _: () = assert!(
    SLOT_BUTTONS.len() == TOOLBAR_SLOTS
        && SLOT_ICON_HOSTS.len() == TOOLBAR_SLOTS
        && SLOT_LABELS.len() == TOOLBAR_SLOTS
);

/// 在名字范围里按名字取一个指定类型的元素；失败时说清是「找不到」还是「类型不对」。
fn tree_element<T: Interface>(root: &FrameworkElement, name: &str) -> Result<T> {
    let found = root.FindName(name).map_err(|e| {
        windows::core::Error::new(e.code(), HSTRING::from(format!("查找元素 {name}：{e}")))
    })?;
    found.cast().map_err(|e| {
        windows::core::Error::new(
            e.code(),
            HSTRING::from(format!("元素 {name} 存在，但不是代码期望的类型：{e}")),
        )
    })
}

/// 按资源键造一个独立的图标元素：路径数据取自应用资源里的 `Geo.*`（与 XAML 里写的
/// `Data="{StaticResource Geo.…}"` 是同一份），颜色沿用 XAML 的 `TextSecondaryBrush`。
fn load_icon(geo: &str) -> Result<PathIcon> {
    let app = Application::Current().map_err(|e| {
        windows::core::Error::new(e.code(), HSTRING::from(format!("取应用对象：{e}")))
    })?;
    let resources = app.Resources().map_err(|e| {
        windows::core::Error::new(e.code(), HSTRING::from(format!("取应用资源字典：{e}")))
    })?;
    let key = windows::Foundation::PropertyValue::CreateString(HSTRING::from(geo))?;
    let text = resources
        .Lookup(key)
        .map_err(|e| {
            windows::core::Error::new(
                e.code(),
                HSTRING::from(format!("应用资源里找不到 {geo}：{e}")),
            )
        })?
        .cast::<windows::Foundation::IReference<HSTRING>>()
        .map_err(|_| {
            windows::core::Error::new(
                windows::Win32::Foundation::E_INVALIDARG,
                HSTRING::from(format!(
                    "资源 {geo} 不是字符串（icons.xaml 的 Geo.* 应为 x:String）"
                )),
            )
        })?
        .Value()?;
    let fragment = format!(
        "<PathIcon xmlns=\"http://schemas.microsoft.com/winfx/2006/xaml/presentation\" \
         Data=\"{}\" Foreground=\"{{StaticResource TextSecondaryBrush}}\"/>",
        text.to_string_lossy()
    );
    XamlReader::Load(fragment)?.cast()
}

/// 预览台工具条：4 个通用槽位，内容跟随「更多工具」的排序。
///
/// 换图标的做法是**每次都造一个新的 `PathIcon` 元素**放进槽位（`Viewbox.Child`），
/// 旧的随宿主释放。两条限制都是这个 XAML 框架的硬规则，违反了只会得到一句
/// 「参数错误」（0x80070057），不说原因：
///
/// 1. 一个 `Geometry` 只能属于一个 `PathIcon`：把别的图标（或解析出来的图标）的几何
///    `SetData` 给槽位里已有的图标必然失败。
/// 2. 一个元素只能有一个父级：图标元素还挂在旧槽位上时，不能直接挂到新槽位
///    （所以不缓存复用图标元素）。
///
/// 2026-12-09 在这上面卡了很久，教训记在这里：第 1 条失败的是 `SetData` 而不是解析
/// ——`Data=""` 也能解析出一个 0×0 的几何、不报错，日志里从来没有解析失败，错误
/// 却被一次次归到「字符串怎么变成几何」上。这条链路现在由
/// `toolbar_syncs_on_real_xaml` 在真实的 `view.xaml` 上整段守着（第 2 条就是它抓出来的）。
#[derive(Debug, Default)]
pub(crate) struct Toolbar {
    /// 各槽位当前显示的工具键；和上次一样就不再动图标与文字。
    slots: [Option<&'static str>; TOOLBAR_SLOTS],
    /// 上一次同步失败的说明（同一条只记一次日志）；同步全部成功后清空。
    last_error: Option<String>,
}

impl Toolbar {
    /// 按排序与设备上下文刷新 4 个槽位。任何一步失败都只影响那个槽位，其余槽位
    /// 照常更新，调用方的流程不中断；失败合成一条日志（设备控制页每次渲染都会
    /// 走到这里，相同的失败集合只记一次，避免刷屏）。
    pub(crate) fn sync(
        &mut self,
        root: &FrameworkElement,
        order: &[String],
        ctx: Option<MoreToolsCtx>,
    ) {
        let mut failures = Vec::new();
        for (index, slot) in toolbar_plan(order, ctx).into_iter().enumerate() {
            let Some(slot) = slot else {
                continue;
            };
            if let Err(err) = self.sync_slot(root, index, &slot, ctx) {
                // 系统错误文案自带换行，压成一行
                let err = err.to_string().replace(['\r', '\n'], " ");
                failures.push(format!("第 {} 个槽位（{}）：{err}", index + 1, slot.key));
            }
        }
        let failed = failures.join("；");
        if failed.is_empty() {
            self.last_error = None;
        } else if self.last_error.as_deref() != Some(failed.as_str()) {
            tracing::warn!("[toolbar] 工具条没同步上：{failed}");
            self.last_error = Some(failed);
        }
    }

    /// 最近一次同步的失败说明（所有失败槽位）；`None` = 上一次同步全部成功。
    #[cfg(test)]
    pub(crate) fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    fn sync_slot(
        &mut self,
        root: &FrameworkElement,
        index: usize,
        slot: &ToolbarSlot,
        ctx: Option<MoreToolsCtx>,
    ) -> Result<()> {
        let button: Control = tree_element(root, SLOT_BUTTONS[index])?;
        button.SetIsEnabled(slot.enabled)?;
        if let Ok(el) = button.cast::<windows::UI::Xaml::UIElement>() {
            if let Some(tip) = more_tool_tooltip(&slot.key, ctx) {
                if let Ok(val) =
                    windows::Foundation::PropertyValue::CreateString(HSTRING::from(tip))
                {
                    let _ = windows::UI::Xaml::Controls::ToolTipService::SetToolTip(&el, val);
                }
            } else {
                let _ = windows::UI::Xaml::Controls::ToolTipService::SetToolTip(&el, None);
            }
        }
        // 内容没变就到此为止（设备控制页每次渲染都会走到这里，不去动图标与文字）
        if self.slots[index] == Some(slot.key.as_str()) {
            return Ok(());
        }
        let spec = more_tool_spec(&slot.key).ok_or_else(|| {
            windows::core::Error::new(
                windows::Win32::Foundation::E_INVALIDARG,
                HSTRING::from(format!("工具 {} 没有登记在 MORE_TOOLS 里", slot.key)),
            )
        })?;
        let label: TextBlock = tree_element(root, SLOT_LABELS[index])?;
        label.SetText(HSTRING::from(spec.label))?;
        let host: Viewbox = tree_element(root, SLOT_ICON_HOSTS[index])?;
        // 新的图标元素直接替换进去（旧元素由宿主释放）：不跨槽位挪用已有元素
        host.SetChild(&load_icon(spec.geo)?)?;
        // 无障碍 / 界面自动化读到的名字跟着内容走：槽位是通用的，按钮名本身看不出是什么工具
        windows::UI::Xaml::Automation::AutomationProperties::SetName(
            &button,
            HSTRING::from(spec.label),
        )?;
        self.slots[index] = Some(spec.key);
        Ok(())
    }
}

/// 映射 `ErrorAction` 为按钮展示文案（`None` 表示不展示动作按钮）。
pub(crate) fn ui_error_action_label(action: ErrorAction) -> Option<&'static str> {
    match action {
        ErrorAction::Retry => Some("重试"),
        ErrorAction::Relogin => Some("重新登录"),
        ErrorAction::ChangePassword => Some("修改密码"),
        ErrorAction::OpenSettings => Some("打开设置"),
        ErrorAction::OpenPermissions => Some("检查权限"),
        ErrorAction::ContactAdmin => Some("复制错误码"),
        ErrorAction::None => None,
    }
}

/// 按 `ErrorSeverity` 返回常驻横幅 `(背景, 边框, 标题色)`。
pub(crate) fn ui_error_banner_palette(
    severity: ErrorSeverity,
) -> (&'static str, &'static str, &'static str) {
    match severity {
        ErrorSeverity::Info => ("#EEF7FF", "#BFD9FF", "#1D5CD6"),
        ErrorSeverity::Warning => ("#FFF8E6", "#F2D28B", "#9A6700"),
        ErrorSeverity::Error | ErrorSeverity::Critical => ("#FFF5F5", "#F5C2C7", "#C92A2A"),
    }
}

/// 组装供「复制错误码 / 联系管理员」复制的诊断摘要。
pub(crate) fn format_ui_error_copy_text(ui: &UiError) -> String {
    let mut parts = Vec::new();
    if !ui.code.trim().is_empty() {
        parts.push(format!("code={}", ui.code.trim()));
    }
    if !ui.title.trim().is_empty() {
        parts.push(ui.title.trim().to_string());
    }
    if let Some(detail) = ui
        .detail
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("detail={detail}"));
    }
    parts.join(" | ")
}

#[cfg(test)]
mod tests {
    use super::{
        account_meta, format_ui_error_copy_text, should_run_silent_update_check,
        ui_error_action_label, ui_error_banner_palette, validate_new_password, ErrorAction,
        ErrorSeverity, UiError, SILENT_UPDATE_RETRY_BACKOFF, SILENT_UPDATE_TTL,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn ui_error_helpers_cover_actions_severities_and_copy_text() {
        assert_eq!(ui_error_action_label(ErrorAction::Retry), Some("重试"));
        assert_eq!(
            ui_error_action_label(ErrorAction::Relogin),
            Some("重新登录")
        );
        assert_eq!(
            ui_error_action_label(ErrorAction::ChangePassword),
            Some("修改密码")
        );
        assert_eq!(
            ui_error_action_label(ErrorAction::OpenSettings),
            Some("打开设置")
        );
        assert_eq!(
            ui_error_action_label(ErrorAction::OpenPermissions),
            Some("检查权限")
        );
        assert_eq!(
            ui_error_action_label(ErrorAction::ContactAdmin),
            Some("复制错误码")
        );
        assert_eq!(ui_error_action_label(ErrorAction::None), None);

        assert_ne!(
            ui_error_banner_palette(ErrorSeverity::Info),
            ui_error_banner_palette(ErrorSeverity::Warning)
        );
        assert_ne!(
            ui_error_banner_palette(ErrorSeverity::Warning),
            ui_error_banner_palette(ErrorSeverity::Critical)
        );

        let ui = UiError {
            code: "codec.encoder_init_failed".into(),
            title: "编码器初始化失败".into(),
            message: "无法初始化硬件编码器".into(),
            suggestion: "请更新显卡驱动".into(),
            severity: ErrorSeverity::Error,
            presentation: rc_client_core::ui_error::ErrorPresentation::Banner,
            action: ErrorAction::Retry,
            retryable: true,
            status: None,
            detail: Some("MFCreateTransform E_FAIL".into()),
        };
        let copy = format_ui_error_copy_text(&ui);
        assert!(copy.contains("code=codec.encoder_init_failed"), "{copy}");
        assert!(copy.contains("编码器初始化失败"), "{copy}");
        assert!(copy.contains("detail=MFCreateTransform E_FAIL"), "{copy}");
    }

    #[test]
    fn more_tools_table_covers_every_persisted_tool_key() {
        let keys: Vec<&str> = super::MORE_TOOLS.iter().map(|spec| spec.key).collect();
        assert_eq!(
            keys,
            rc_appcore::local_prefs::MORE_TOOL_KEYS_DEFAULT,
            "MORE_TOOLS 的键与顺序必须跟持久化的默认顺序一致（弹层按行号取工具）"
        );
        let icons = include_str!("../../ui/assets/icons.xaml");
        for spec in super::MORE_TOOLS.iter() {
            assert!(
                icons.contains(&format!("x:Key=\"{}\"", spec.geo)),
                "{} 的图标资源 {} 不在 icons.xaml 里",
                spec.key,
                spec.geo
            );
        }
    }

    #[test]
    fn toolbar_takes_first_four_of_the_order_whatever_they_are() {
        use super::{toolbar_plan, MoreToolsCtx, ToolbarSlot, TOOLBAR_SLOTS};
        let online = Some(MoreToolsCtx {
            online: true,
            is_local: false,
            watch_forbid: false,
            wol_ready: false,
            power_ready: true,
            wol_hint: None,
            power_hint: None,
        });
        let order = |keys: &[&str]| keys.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        fn shown(plan: &[Option<ToolbarSlot>; TOOLBAR_SLOTS]) -> Vec<(&str, bool)> {
            plan.iter()
                .flatten()
                .map(|slot| (slot.key.as_str(), slot.enabled))
                .collect()
        }

        // 前四名上工具条，排在后面的不上
        assert_eq!(
            shown(&toolbar_plan(
                &order(&["terminal", "files", "wol", "watch", "portmap", "reboot", "shutdown"]),
                online
            )),
            [
                ("terminal", true),
                ("files", true),
                ("wol", false),
                ("watch", true)
            ]
        );
        // 电源类排进前四：在线且 power_ready 时可点
        assert_eq!(
            shown(&toolbar_plan(
                &order(&["shutdown", "reboot", "portmap", "files", "watch", "terminal", "wol"]),
                online
            )),
            [
                ("shutdown", true),
                ("reboot", true),
                ("portmap", true),
                ("files", true)
            ]
        );
        // 本机或无电源能力时重启/关机置灰
        let no_power = Some(MoreToolsCtx {
            online: true,
            is_local: false,
            watch_forbid: false,
            wol_ready: false,
            power_ready: false,
            wol_hint: None,
            power_hint: None,
        });
        assert_eq!(
            shown(&toolbar_plan(
                &order(&["shutdown", "reboot", "portmap", "files"]),
                no_power
            )),
            [
                ("shutdown", false),
                ("reboot", false),
                ("portmap", true),
                ("files", true)
            ]
        );
        // 排序不足 4 个（以后工具变少）时后面的槽位空着，不会越界
        assert_eq!(
            shown(&toolbar_plan(&order(&["files"]), online)),
            [("files", true)]
        );
    }

    #[test]
    fn toolbar_greys_out_by_device_context() {
        use super::{toolbar_plan, MoreToolsCtx};
        let order: Vec<String> = ["files", "watch", "wol", "terminal"]
            .iter()
            .map(|k| k.to_string())
            .collect();
        let enabled_of = |ctx: Option<MoreToolsCtx>| -> Vec<bool> {
            toolbar_plan(&order, ctx)
                .iter()
                .flatten()
                .map(|slot| slot.enabled)
                .collect()
        };
        // 没有设备上下文：全部置灰
        assert_eq!(enabled_of(None), [false, false, false, false]);
        // 离线：在线才能用的全部置灰，远程开机看 wol_ready
        assert_eq!(
            enabled_of(Some(MoreToolsCtx {
                online: false,
                is_local: false,
                watch_forbid: false,
                wol_ready: true,
                power_ready: false,
                wol_hint: None,
                power_hint: None,
            })),
            [false, false, true, false]
        );
        // 在线但该设备已有活跃会话：观看模式不让再开，远程开机也收起
        assert_eq!(
            enabled_of(Some(MoreToolsCtx {
                online: true,
                is_local: false,
                watch_forbid: true,
                wol_ready: false,
                power_ready: true,
                wol_hint: None,
                power_hint: None,
            })),
            [true, false, false, true]
        );
    }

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

/// 实机回归：在真实的 `view.xaml` 上跑预览台工具条的同步（需要 XAML Islands 运行时）。
///
/// 守着这条链路上的每一环：槽位的控件名、`Geo.*` 资源取值、片段解析、换图标元素、
/// 文字与置灰。任何一环断了这里直接报出来，不用等界面上发现「工具条没跟着排序变」。
#[cfg(test)]
mod toolbar_xaml_tests {
    use super::{
        more_tool_spec, MoreToolsCtx, Toolbar, SLOT_BUTTONS, SLOT_ICON_HOSTS, SLOT_LABELS,
        TOOLBAR_SLOTS,
    };
    use windows::core::{Interface, HSTRING};
    use windows::UI::Xaml::Controls::{Control, PathIcon, TextBlock, Viewbox};
    use windows::UI::Xaml::Hosting::WindowsXamlManager;
    use windows::UI::Xaml::Markup::XamlReader;
    use windows::UI::Xaml::{Application, FrameworkElement, ResourceDictionary};

    const ALL: [&str; 7] = [
        "files", "watch", "terminal", "portmap", "wol", "reboot", "shutdown",
    ];

    fn order(keys: &[&str]) -> Vec<String> {
        keys.iter().map(|k| k.to_string()).collect()
    }

    /// 与 `App::install_styles` 相同：样式与图标字典并入应用资源，再装真实的 `view.xaml`。
    fn load_real_view() -> FrameworkElement {
        unsafe {
            windows::Win32::System::WinRT::RoInitialize(
                windows::Win32::System::WinRT::RO_INIT_SINGLETHREADED,
            )
        }
        .expect("RoInitialize");
        WindowsXamlManager::InitializeForCurrentThread().expect("XAML Islands 初始化");
        let app = Application::Current().expect("Application::Current");
        let merged = app
            .Resources()
            .and_then(|r| r.MergedDictionaries())
            .expect("应用资源字典");
        for source in [
            include_str!("../../ui/assets/styles.xaml"),
            include_str!("../../ui/assets/icons.xaml"),
        ] {
            let dict: ResourceDictionary = XamlReader::Load(source)
                .expect("资源字典解析")
                .cast()
                .expect("应为 ResourceDictionary");
            merged.Append(&dict).expect("并入应用资源");
        }
        XamlReader::Load(include_str!("../../ui/assets/view.xaml"))
            .expect("view.xaml 解析")
            .cast()
            .expect("view.xaml 的根应为 FrameworkElement")
    }

    /// 槽位当前显示的（文字，能不能点，图标的外接框）。
    fn slot(root: &FrameworkElement, index: usize) -> (String, bool, (f32, f32)) {
        let named = |name: &str| root.FindName(HSTRING::from(name)).expect("槽位控件存在");
        let button: Control = named(SLOT_BUTTONS[index]).cast().expect("槽位按钮");
        let label: TextBlock = named(SLOT_LABELS[index]).cast().expect("槽位文字");
        let host: Viewbox = named(SLOT_ICON_HOSTS[index]).cast().expect("图标宿主");
        let icon: PathIcon = host
            .Child()
            .expect("宿主里应有图标")
            .cast()
            .expect("应为 PathIcon");
        let bounds = icon.Data().expect("几何").Bounds().expect("外接框");
        (
            label.Text().expect("文字").to_string_lossy(),
            button.IsEnabled().expect("IsEnabled"),
            (bounds.Width, bounds.Height),
        )
    }

    /// 一个 `Geo.*` 资源直接解析成图标时的外接框（槽位里的图标应与它一致）。
    fn reference_bounds(geo: &str) -> (f32, f32) {
        let resources = Application::Current()
            .expect("Application::Current")
            .Resources()
            .expect("应用资源字典");
        let key =
            windows::Foundation::PropertyValue::CreateString(HSTRING::from(geo)).expect("资源键");
        let text = resources
            .Lookup(key)
            .expect("资源存在")
            .cast::<windows::Foundation::IReference<HSTRING>>()
            .expect("应为字符串资源")
            .Value()
            .expect("资源值");
        let icon: PathIcon = XamlReader::Load(format!(
            "<PathIcon xmlns=\"http://schemas.microsoft.com/winfx/2006/xaml/presentation\" Data=\"{}\"/>",
            text.to_string_lossy()
        ))
        .expect("解析")
        .cast()
        .expect("应为 PathIcon");
        let bounds = icon.Data().expect("几何").Bounds().expect("外接框");
        (bounds.Width, bounds.Height)
    }

    /// 核对 4 个槽位：文字、可点状态、图标都与期望的工具一致。
    fn assert_slots(root: &FrameworkElement, expect: &[(&str, bool)]) {
        let expect: Vec<(&str, &str, bool)> = expect
            .iter()
            .map(|(key, enabled)| {
                let spec = more_tool_spec(key).expect("已登记的工具");
                (spec.label, spec.geo, *enabled)
            })
            .collect();
        assert_eq!(expect.len(), TOOLBAR_SLOTS);
        for (index, (label, geo, want_enabled)) in expect.into_iter().enumerate() {
            let (text, enabled, bounds) = slot(root, index);
            assert_eq!(text, label, "第 {} 个槽位的文字", index + 1);
            assert_eq!(
                enabled,
                want_enabled,
                "第 {} 个槽位（{}）的可点状态",
                index + 1,
                label
            );
            assert_eq!(
                bounds,
                reference_bounds(geo),
                "第 {} 个槽位的图标",
                index + 1
            );
            assert!(
                bounds.0 > 1.0 && bounds.1 > 1.0,
                "第 {} 个槽位的图标不该是空的",
                index + 1
            );
        }
    }

    #[test]
    #[ignore] // 需要 XAML Islands 运行时：cargo test -p rc-ui toolbar_syncs_on_real_xaml -- --ignored --nocapture
    fn toolbar_syncs_on_real_xaml() {
        let root = load_real_view();
        let online = Some(MoreToolsCtx {
            online: true,
            is_local: false,
            watch_forbid: false,
            wol_ready: true,
            power_ready: true,
            wol_hint: None,
            power_hint: None,
        });
        let offline = Some(MoreToolsCtx {
            online: false,
            is_local: false,
            watch_forbid: false,
            wol_ready: false,
            power_ready: false,
            wol_hint: None,
            power_hint: None,
        });
        let mut toolbar = Toolbar::default();
        let sync = |toolbar: &mut Toolbar, ctx: Option<MoreToolsCtx>, keys: &[&str]| {
            toolbar.sync(&root, &order(keys), ctx);
            assert_eq!(toolbar.last_error(), None, "排序 {keys:?} 的同步不该失败");
        };
        let first: [&str; 7] = [
            "terminal", "files", "wol", "watch", "portmap", "reboot", "shutdown",
        ];

        // 前四名填满 4 个槽位：任何工具都能上工具条，图标 / 文字 / 可点状态都对得上
        sync(&mut toolbar, online, &first);
        assert_slots(
            &root,
            &[
                ("terminal", true),
                ("files", true),
                ("wol", true),
                ("watch", true),
            ],
        );
        // 内容没变再同步一次：不出错，也不需要动
        sync(&mut toolbar, online, &first);
        assert_slots(
            &root,
            &[
                ("terminal", true),
                ("files", true),
                ("wol", true),
                ("watch", true),
            ],
        );
        // 换排序：上一轮排在前面的工具挪到后面的槽位。图标元素不能跨槽位挪用
        // （一个元素只能有一个父级）——缓存复用图标元素的做法就是在这一步失败的
        sync(&mut toolbar, online, &ALL);
        assert_slots(
            &root,
            &[
                ("files", true),
                ("watch", true),
                ("terminal", true),
                ("portmap", true),
            ],
        );
        // 电源类排进前四：在线且 power_ready 时可用
        sync(
            &mut toolbar,
            online,
            &[
                "reboot", "shutdown", "terminal", "wol", "files", "watch", "portmap",
            ],
        );
        assert_slots(
            &root,
            &[
                ("reboot", true),
                ("shutdown", true),
                ("terminal", true),
                ("wol", true),
            ],
        );
        // 设备离线：在线才能用的置灰，内容不变
        sync(
            &mut toolbar,
            offline,
            &[
                "terminal", "files", "watch", "portmap", "wol", "reboot", "shutdown",
            ],
        );
        assert_slots(
            &root,
            &[
                ("terminal", false),
                ("files", false),
                ("watch", false),
                ("portmap", false),
            ],
        );
    }

    #[test]
    #[ignore] // 需要 XAML Islands 运行时：cargo test -p rc-ui geometry_cannot_be_moved_between_path_icons -- --ignored --nocapture
    fn geometry_cannot_be_moved_between_path_icons() {
        // 工具条为什么换「整个图标元素」而不是搬几何：把属于别的 PathIcon 的几何
        // SetData 过来，这个 XAML 框架一律报「参数错误」，目标图标保持旧图。
        // 这条行为要是变了（系统更新），这个测试会失败，届时可以简化实现。
        unsafe {
            windows::Win32::System::WinRT::RoInitialize(
                windows::Win32::System::WinRT::RO_INIT_SINGLETHREADED,
            )
        }
        .expect("RoInitialize");
        WindowsXamlManager::InitializeForCurrentThread().expect("XAML Islands 初始化");
        let load = |data: &str| -> PathIcon {
            XamlReader::Load(format!(
                "<PathIcon xmlns=\"http://schemas.microsoft.com/winfx/2006/xaml/presentation\" Data=\"{data}\"/>"
            ))
            .expect("解析")
            .cast()
            .expect("应为 PathIcon")
        };
        let src = load("M2 2L20 20");
        let dst = load("M2 12L20 12");
        let geometry = src.Data().expect("源几何");
        assert!(
            dst.SetData(&geometry).is_err(),
            "跨 PathIcon SetData 竟然成功了：Geometry 可以共享了，工具条实现可以简化"
        );
    }
}
