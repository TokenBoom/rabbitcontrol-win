//! 应用动作/事件/纯值类型（跨线程消息包；不含 XAML 对象）。

use std::sync::mpsc::Sender;

use crate::biz::auth::AccountSession;
pub(crate) use crate::biz::session::StreamSetting;
use rc_client_core::auth_client::MyDeviceInfo;
use rc_client_core::session_bridge::SessionHandle;
use windows::core::Interface;
use windows::System::VirtualKey;
use windows::UI::Xaml::Controls::Primitives::ToggleButton;

use crate::ui::ShellNotifier;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Page {
    Devices,
    Assist,
    Favorites,
    Settings,
}

#[derive(Clone)]
pub(crate) enum Action {
    Login,
    OpenServerSettings,
    SaveServer,
    Logout,
    RefreshDevices,
    /// 设备搜索框的内容变了（边打边过滤）。
    DeviceSearch(String),
    Nav(Page),
    CopyId,
    AssistToggled(bool),
    AdvancedToggle,
    HistoryTabFav(bool),
    DeviceConnect(String),
    /// 设备行菜单「设备信息」：这台设备上报的硬件、系统版本，以及正在控制它的设备。
    DeviceInfo(String),
    /// 设备行菜单「断开远程连接」：本机走被控服务，其它同账号设备经服务端转发。
    DeviceDisconnect(String),
    /// 接管确认框：目标设备正被别的设备控制，确认后顶掉对方连上去 / 取消。
    TakeoverConfirm,
    TakeoverCancel,
    ConnectSubmit,
    DeviceToggleFav(String),
    DeviceRename(String),
    DeviceUnbind(String),
    RecentDelete(String),
    RecentConnect(String),
    SettingsTab(u8),
    QualityChanged,
    HudToggled(bool),
    /// 「静止画面无损文字锐化」开关（设置页）：画面静止约半秒后把文字细节换成无损的。
    RefineToggled(bool),
    EncryptToggled(bool),
    LockOnExitToggled(bool),
    ProbeServer,
    BannerDisconnect,
    SessionDisconnect,
    SessionReconnect,
    StageRectChanged(u32, u32),
    /// 会话窗口「显示与画质」菜单里选了一项（哪一组、第几个选项）。
    StreamSettingPicked(StreamSetting, usize),
    SessionFullscreen,
    /// 会话状态条的「静音」开关被点了一下（选中 = 不播远端声音）。
    SessionMuteClicked,
    /// 会话窗口的状态条就是标题栏：最小化 / 最大化 · 还原（按窗口当前的状态二选一）。
    SessionMinimize,
    SessionToggleMaximize,
    /// 用户点了会话窗口的关闭：弹应用内的确认卡片（Alt+F4 / 任务栏里的关闭走同一条路）。
    SessionCloseRequested,
    SessionCloseCancel,
    SessionCloseConfirm,
    ToolToggle,
    ToolTab(u8),
    /// 点了已经选中的工具 tab（ToggleButton 把它取消了选中）。
    ToolTabUnchecked(u8),
    TerminalNew,
    TerminalClose,
    /// 翻看历史时有新输出：点一下回到底部继续跟随。
    TerminalToBottom,
    /// 终端锁屏校验：提交被控端系统密码。
    TerminalLockSubmit,
    FileUploadPick,
    FileDownloadPick,
    TransferCancel(u64),
    PortmapAdd,
    PortmapRule(u64, u8),
    PromptOk,
    PromptCancel,
    ProxyApply,
    FileTransferToggled(bool),
    CheckUpdate,
    /// 设置页「被控验证方式」下拉变了。
    HostVerifyModeChanged,
    /// 设置页保存自定义访问密码。
    HostVerifySave,
    /// 设置页刷新临时验证码。
    HostRotateCode,
    /// 设置页「立即续签」本机设备证书。
    CertRenew,
    BackToLogin,
    WolWake(String),
    HostToggle(bool),
    HostApprove,
    HostReject,
    RenamePromptOk,
    RenamePromptCancel,
    AutoStartToggled(bool),
    /// 设置页「允许远程唤醒本机」开关。
    WolToggled(bool),
    /// 设置页「记录运行日志」开关。
    LogToggled(bool),
    /// 设置页「帧级对账调试日志」开关（core v0.2.26：1 秒双端帧计数与网络事件）。
    DebugLogToggled(bool),
    /// 设置页「日志级别」下拉变了。
    LogLevelChanged,
    /// 设置页日志「保留时间」下拉变了。
    LogRetentionChanged,
    /// 设置页「打开目录」（日志）。
    OpenLogDir,
    /// 设置页「导出日志…」。
    ExportLog,
    /// 设置页「清空」（日志）。
    ClearLog,
    /// 设置页「出站代理」的模式下拉变了（不使用 / 手动指定 / 跟随系统）。
    ProxyModeChanged,
    /// 标题栏「更多」菜单：安全锁定（没设密钥 = 去设置；设了 = 一键锁定；锁着 = 去解锁）。
    OpenSecurityLock,
    OpenFeedback,
    OpenAbout,
    /// 标题栏的账号按钮（账号 / 修改密码 / 退出登录）。
    OpenAccount,
    /// 标题栏的新版本提醒按钮：打开更新弹窗。
    OpenUpdate,
    ModalClose,
    /// 更新弹窗里的「自动检查更新」开关。
    UpdateAutoCheckToggled(bool),
    UpdateDownload,
    UpdateOpenPage,
    UpdateRetry,
    OpenChangePassword,
    ChangePasswordSubmit,
    ChangePasswordCancel,
    /// 安全锁定弹窗：设置（或修改）密钥并锁定。
    LockSetupSubmit,
    LockSetupCancel,
    LockUnlockSubmit,
    /// 锁定弹窗里的找回路径：退出登录（重新登录后可以重新设置密钥）。
    LockRecoverLogout,
    /// 验证码旁边的眼睛：显示 / 打码。
    ToggleHostCodeVisibility,
    /// 验证方式旁边的齿轮：去设置页的安全 tab 改自定义密码。
    OpenVerifySettings,
    /// 设置页「客户端安全锁定」。
    OpenLockSettings,
    LockAutoAssistToggled(bool),
    LockAutoStartToggled(bool),
    /// 关于弹窗里的两个链接（开源仓库 / 问题反馈）。「问题反馈」与 [`Action::OpenFeedback`] 是同一件事。
    OpenRepo,
    OpenIssues,
}

pub(crate) enum Event {
    Click(Action),
    RestoreFinished(std::result::Result<Option<AccountSession>, String>),
    LoginFinished(std::result::Result<AccountSession, String>),
    LogoutFinished(std::result::Result<(), String>),
    SaveServerFinished(std::result::Result<(), String>),
    DevicesFinished(std::result::Result<Vec<MyDeviceInfo>, String>),
    /// 静默刷新设备列表的结果（信令重新连上 / 回到前台时触发；不置忙碌，失败不打扰）。
    DevicesRefreshed(std::result::Result<Vec<MyDeviceInfo>, String>),
    DeviceActionFinished(std::result::Result<(), String>),
    /// 「断开远程连接」请求发出去的结果（后台线程）；失败时带原因。
    DeviceDisconnectFinished(String, std::result::Result<(), String>),
    SessionLaunched(Box<SessionLaunchOutcome>, String, String),
    SessionPointer(SessionPointerEvent),
    SessionKey(SessionKeyEvent),
    Terminal(TerminalEvent),
    HostStarted(std::result::Result<rc_appcore::host::StartedHost, String>),
    AutoStartFinished(std::result::Result<bool, String>),
    UpdateCheckFinished(std::result::Result<crate::biz::update_check::UpdateCheck, String>),
    /// 启动时的后台检查：只在有新版本时发出，不改 busy 状态。
    UpdateAvailable(crate::biz::update_check::UpdateCheck),
    /// 修改密码的结果（后台线程）。
    PasswordChanged(std::result::Result<(), String>),
    /// 安全密钥的校验值算好了（后台线程：PBKDF2 要算一会儿）。
    LockKeyReady(std::result::Result<rc_appcore::client_lock::Verifier, String>),
    /// 解锁校验的结果（后台线程）：密钥对不对。
    LockVerified(bool),
    WolFinished(String, std::result::Result<String, String>),
    /// 设备证书续签结果（后台线程）。
    CertRenewFinished(std::result::Result<String, String>),
    /// 剪贴板文本读回来了（终端粘贴用）。
    ClipboardRead(std::result::Result<String, String>),
    /// 工具面板分隔条：按下 / 拖动（相对按下点的横向位移，逻辑像素）/ 松开。
    ToolSplitter(Option<f64>),
    /// 系统网络接口 / 路由变化（`NotifyIpInterfaceChange`，切网快恢复用）。
    NetworkChanged,
    /// 轻提示淡出完了，可以收起来（见 `motion.rs`）。
    ToastFaded,
}

/// 会话启动结果（Box 降低 Event 枚举整体尺寸）。
pub(crate) struct SessionLaunchOutcome {
    pub(crate) result: std::result::Result<SessionHandle, String>,
    pub(crate) target_id: String,
    pub(crate) target_name: String,
    /// 发起这次连接时带没带「接管」。
    pub(crate) takeover: bool,
}

/// 会话舞台鼠标事件（纯值）。
#[derive(Debug, Clone, Copy)]
pub(crate) enum SessionPointerEvent {
    Move {
        x: f64,
        y: f64,
    },
    Button {
        x: f64,
        y: f64,
        button: u8,
        pressed: bool,
    },
    Wheel {
        delta: i32,
    },
    /// 指针捕获丢失 / 取消：安全释放全部已按下的鼠标键，避免拖拽卡键（不动正在按住的键盘修饰键）。
    ReleaseButtons,
    /// 舞台失焦：安全释放全部已按下的键鼠与修饰键。
    ReleaseAll,
}

/// 会话键盘事件（纯值）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct SessionKeyEvent {
    pub(crate) key: VirtualKey,
    pub(crate) pressed: bool,
}

/// 终端面板事件（纯值）。会话窗口里的元素经事件通道回传，App 在 UI 线程统一处理。
#[derive(Debug, Clone, Copy)]
pub(crate) enum TerminalEvent {
    /// 输入框 `PreviewKeyDown` 里被本地消费的按键（虚拟键码 + 修饰键）：
    /// 交给输入框解析的字符键不发——它们走 [`TerminalEvent::TextCommitted`]。
    Key {
        code: u32,
        shift: bool,
        ctrl: bool,
        alt: bool,
    },
    /// 输入框里有了文本（可打印字符 / 输入法上屏）。
    TextCommitted,
    /// 输入法组合输入开始 / 结束。
    Composition(bool),
    /// 输入框获得 / 失去键盘焦点。
    Focus(bool),
    /// 终端画面上的指针事件（坐标相对画面左上角，逻辑像素）。
    Pointer(TerminalPointer),
    /// 终端画面尺寸变了（App 自己去读实际宽高）。
    Resized,
}

/// 终端画面上的指针事件（纯值）。
#[derive(Debug, Clone, Copy)]
pub(crate) enum TerminalPointer {
    /// 按下：`button` 0 左 / 1 右 / 2 中，`time_us` 是事件时间戳（微秒，数连击用）。
    Press {
        x: f64,
        y: f64,
        button: u8,
        time_us: u64,
    },
    /// 移动。
    Move { x: f64, y: f64 },
    /// 松开。
    Release,
    /// 滚轮（`delta` 为正向上滚）。
    Wheel { delta: i32 },
    /// 滚动条滑块：`pressed` 为真是按下（`y` 落在滑块上就是抓住它，落在轨道别处就是跳过去），
    /// 为假是按着拖动；`y` 是指针离画面顶端的距离。
    Thumb { y: f64, pressed: bool },
}

impl Action {
    /// 开关类操作：由开关的 `Toggled` 事件派发，`on` = 开关当前是否打开。
    ///
    /// 返回 `None` 表示这个操作不是开关类操作——接线时必须报错，不能兜底成别的操作
    /// （曾经兜底成「切换性能 HUD」，被控 / 自启 / 文件互传开关因此全都无效）。
    pub(crate) fn from_switch(kind: &Action, on: bool) -> Option<Action> {
        match kind {
            Action::HudToggled(_) => Some(Action::HudToggled(on)),
            Action::RefineToggled(_) => Some(Action::RefineToggled(on)),
            Action::EncryptToggled(_) => Some(Action::EncryptToggled(on)),
            Action::LockOnExitToggled(_) => Some(Action::LockOnExitToggled(on)),
            Action::HostToggle(_) => Some(Action::HostToggle(on)),
            Action::AutoStartToggled(_) => Some(Action::AutoStartToggled(on)),
            Action::WolToggled(_) => Some(Action::WolToggled(on)),
            Action::LogToggled(_) => Some(Action::LogToggled(on)),
            Action::DebugLogToggled(_) => Some(Action::DebugLogToggled(on)),
            Action::FileTransferToggled(_) => Some(Action::FileTransferToggled(on)),
            Action::AssistToggled(_) => Some(Action::AssistToggled(on)),
            Action::UpdateAutoCheckToggled(_) => Some(Action::UpdateAutoCheckToggled(on)),
            Action::LockAutoAssistToggled(_) => Some(Action::LockAutoAssistToggled(on)),
            Action::LockAutoStartToggled(_) => Some(Action::LockAutoStartToggled(on)),
            _ => None,
        }
    }

    /// 轻量开关类操作：不发起耗时流程，主界面忙碌时也应立即生效。
    ///
    /// 这些开关在忙碌时并未禁用；若把它们的点击拦下，开关显示的状态就和实际对不上。
    /// 耗时流程（登录 / 刷新 / 连接 / 被控开关 / 自启）的控件在忙碌时被禁用，走不到这里。
    pub(crate) fn is_light_toggle(&self) -> bool {
        matches!(
            self,
            Action::HudToggled(_)
                | Action::RefineToggled(_)
                | Action::EncryptToggled(_)
                | Action::LockOnExitToggled(_)
                | Action::AssistToggled(_)
                | Action::FileTransferToggled(_)
                | Action::UpdateAutoCheckToggled(_)
                | Action::WolToggled(_)
                | Action::LogToggled(_)
                | Action::DebugLogToggled(_)
        )
    }

    /// 客户端安全锁定期间不能做的操作：一切会改动客户端设置的操作，以及退出登录。
    ///
    /// 发起远程连接、看设备列表不受影响（与 UU 远程一致：锁定只限制本地设置和退出）；
    /// 打开日志目录、导出、清空日志也不受限（不改设置）。
    pub(crate) fn is_protected_by_lock(&self) -> bool {
        matches!(
            self,
            Action::Logout
                | Action::HostToggle(_)
                | Action::HostRotateCode
                | Action::HostVerifyModeChanged
                | Action::HostVerifySave
                | Action::CertRenew
                | Action::AssistToggled(_)
                | Action::FileTransferToggled(_)
                | Action::LockOnExitToggled(_)
                | Action::HudToggled(_)
                | Action::RefineToggled(_)
                | Action::EncryptToggled(_)
                | Action::AutoStartToggled(_)
                | Action::QualityChanged
                | Action::ProxyApply
                | Action::ProbeServer
                | Action::SaveServer
                | Action::OpenLockSettings
                | Action::LockAutoAssistToggled(_)
                | Action::LockAutoStartToggled(_)
                | Action::WolToggled(_)
                | Action::LogToggled(_)
                | Action::DebugLogToggled(_)
                | Action::LogLevelChanged
                | Action::LogRetentionChanged
        )
    }
}

/// 全局禁用控件清单（busy 态）；缺失的条目自动跳过。

#[derive(Clone)]
pub(crate) struct Events {
    pub(crate) tx: Sender<Event>,
    pub(crate) notifier: ShellNotifier,
}

impl Events {
    pub(crate) fn send(&self, event: Event) {
        let _ = self.tx.send(event);
        self.notifier.notify();
    }
}

/// 包装 PropertyValue→IReference 的 ToggleButton 选中态设置（0.37 投影）。
pub(crate) fn set_checked(toggle: &ToggleButton, on: bool) -> windows::core::Result<()> {
    let value = windows::Foundation::PropertyValue::CreateBoolean(on)?;
    let reference: windows::Foundation::IReference<bool> = value.cast()?;
    toggle.SetIsChecked(&reference)
}

#[cfg(test)]
mod switch_tests {
    use super::*;

    #[test]
    fn every_switch_action_carries_the_switch_state() {
        let cases: &[Action] = &[
            Action::HudToggled(true),
            Action::EncryptToggled(true),
            Action::LockOnExitToggled(true),
            Action::HostToggle(true),
            Action::AutoStartToggled(true),
            Action::FileTransferToggled(true),
            Action::AssistToggled(true),
        ];
        for kind in cases {
            let on = Action::from_switch(kind, true).expect("开关类操作必须能派发");
            let off = Action::from_switch(kind, false).expect("开关类操作必须能派发");
            // 派发出的必须是同一种操作（不能再兜底成别的），且带上开关的实际状态
            assert!(
                matches!(
                    (kind, &on),
                    (Action::HudToggled(_), Action::HudToggled(true))
                        | (Action::EncryptToggled(_), Action::EncryptToggled(true))
                        | (
                            Action::LockOnExitToggled(_),
                            Action::LockOnExitToggled(true)
                        )
                        | (Action::HostToggle(_), Action::HostToggle(true))
                        | (Action::AutoStartToggled(_), Action::AutoStartToggled(true))
                        | (
                            Action::FileTransferToggled(_),
                            Action::FileTransferToggled(true)
                        )
                        | (Action::AssistToggled(_), Action::AssistToggled(true))
                ),
                "打开开关却派发出了别的操作 / 状态"
            );
            assert!(
                matches!(
                    (kind, &off),
                    (Action::HudToggled(_), Action::HudToggled(false))
                        | (Action::EncryptToggled(_), Action::EncryptToggled(false))
                        | (
                            Action::LockOnExitToggled(_),
                            Action::LockOnExitToggled(false)
                        )
                        | (Action::HostToggle(_), Action::HostToggle(false))
                        | (Action::AutoStartToggled(_), Action::AutoStartToggled(false))
                        | (
                            Action::FileTransferToggled(_),
                            Action::FileTransferToggled(false)
                        )
                        | (Action::AssistToggled(_), Action::AssistToggled(false))
                ),
                "关闭开关却派发出了别的操作 / 状态"
            );
        }
    }

    #[test]
    fn non_switch_actions_are_rejected_instead_of_retargeted() {
        assert!(Action::from_switch(&Action::Login, true).is_none());
        assert!(Action::from_switch(&Action::Logout, true).is_none());
        assert!(Action::from_switch(&Action::RefreshDevices, true).is_none());
        assert!(Action::from_switch(&Action::CopyId, true).is_none());
    }

    #[test]
    fn title_bar_and_settings_switches_carry_their_state() {
        for kind in [
            Action::UpdateAutoCheckToggled(false),
            Action::LockAutoAssistToggled(false),
            Action::LockAutoStartToggled(false),
            Action::RefineToggled(false),
            Action::DebugLogToggled(false),
        ] {
            let on = Action::from_switch(&kind, true).expect("开关类操作必须能派发");
            let off = Action::from_switch(&kind, false).expect("开关类操作必须能派发");
            assert!(
                matches!(
                    (kind, on, off),
                    (
                        Action::UpdateAutoCheckToggled(_),
                        Action::UpdateAutoCheckToggled(true),
                        Action::UpdateAutoCheckToggled(false)
                    ) | (
                        Action::LockAutoAssistToggled(_),
                        Action::LockAutoAssistToggled(true),
                        Action::LockAutoAssistToggled(false)
                    ) | (
                        Action::LockAutoStartToggled(_),
                        Action::LockAutoStartToggled(true),
                        Action::LockAutoStartToggled(false)
                    ) | (
                        Action::RefineToggled(_),
                        Action::RefineToggled(true),
                        Action::RefineToggled(false)
                    ) | (
                        Action::DebugLogToggled(_),
                        Action::DebugLogToggled(true),
                        Action::DebugLogToggled(false)
                    )
                ),
                "派发出的必须是同一种操作，并带上开关的实际状态"
            );
        }
    }

    #[test]
    fn still_refinement_switch_is_a_lock_protected_light_toggle() {
        assert!(
            Action::RefineToggled(true).is_light_toggle(),
            "改偏好即刻生效"
        );
        assert!(
            Action::RefineToggled(true).is_protected_by_lock(),
            "锁定期间不能改设置"
        );
        assert!(Action::DebugLogToggled(true).is_light_toggle());
        assert!(Action::DebugLogToggled(true).is_protected_by_lock());
    }

    #[test]
    fn lock_blocks_settings_and_logout_but_not_connecting() {
        let blocked = [
            Action::Logout,
            Action::HostToggle(true),
            Action::HostToggle(false),
            Action::HostRotateCode,
            Action::HostVerifyModeChanged,
            Action::HostVerifySave,
            Action::AssistToggled(false),
            Action::AutoStartToggled(true),
            Action::ProxyApply,
            Action::LockAutoStartToggled(true),
        ];
        for (index, action) in blocked.iter().enumerate() {
            assert!(
                action.is_protected_by_lock(),
                "第 {index} 个操作在锁定期间必须被拦下"
            );
        }
        let allowed = [
            Action::DeviceConnect("419450905".to_string()),
            Action::ConnectSubmit,
            Action::DeviceSearch("pc".to_string()),
            Action::RefreshDevices,
            Action::Nav(Page::Devices),
            Action::OpenAccount,
            Action::OpenSecurityLock,
            Action::CopyId,
            // 找回路径：锁定状态下也允许从解锁弹窗退出登录
            Action::LockRecoverLogout,
        ];
        for (index, action) in allowed.iter().enumerate() {
            assert!(
                !action.is_protected_by_lock(),
                "第 {index} 个操作不该被锁定拦下"
            );
        }
    }

    #[test]
    fn only_instant_toggles_pass_the_busy_gate() {
        for light in [
            Action::HudToggled(true),
            Action::EncryptToggled(false),
            Action::LockOnExitToggled(true),
            Action::AssistToggled(false),
            Action::FileTransferToggled(true),
        ] {
            assert!(light.is_light_toggle());
        }
        for heavy in [
            Action::HostToggle(true),
            Action::AutoStartToggled(true),
            Action::Login,
            Action::RefreshDevices,
        ] {
            assert!(!heavy.is_light_toggle());
        }
    }
}
