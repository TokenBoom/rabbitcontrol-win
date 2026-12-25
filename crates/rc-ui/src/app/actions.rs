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
    DeviceDetail,
    Devices,
    Assist,
    Favorites,
    Settings,
}

/// 发起连接时期望打开的前台宿主目标（区分完整桌面、工具抽屉与独立无头远程终端）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum LaunchUiTarget {
    /// 完整远程桌面会话窗口。
    #[default]
    Desktop,
    /// 会话窗口 + 工具抽屉（1 文件 / 2 端口映射）。
    ToolPanel(u8),
    /// 仅独立远程终端窗口（`tools_only = true`，不创建 `SessionWindow`）。
    HeadlessTerminal,
}

/// 被控端验证方式的三档界面状态（与 macOS 设置页/P2 本设备卡片对齐）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HostVerifyUiMode {
    TempCode,
    CustomPassword,
    ApprovalOnly,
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
    LockOnExitToggled(bool),
    ProbeServer,
    BannerDisconnect,
    SessionDisconnect,
    /// 关闭桌面会话窗口（右上角 ×）：若独立终端窗仍在运行则降级为无头纯工具会话，否则断开。
    SessionWindowClose,
    SessionReconnect,
    /// 会话窗口「显示与画质」菜单里选了一项（哪一组、第几个选项）。
    StreamSettingPicked(StreamSetting, usize),
    SessionFullscreen,
    /// 会话状态条的「静音」开关被点了一下（选中 = 不播远端声音）。
    SessionMuteClicked,
    /// 会话窗口的状态条就是标题栏：最小化 / 最大化 · 还原（按窗口当前的状态二选一）。
    SessionMinimize,
    SessionToggleMaximize,
    ToolToggle,
    ToolTab(u8),
    /// 点了已经选中的工具 tab（ToggleButton 把它取消了选中）。
    ToolTabUnchecked(u8),
    /// 翻看历史时有新输出：点一下回到底部继续跟随。
    TerminalToBottom,
    /// 独立远程终端窗口操作（W3，对齐 macOS `terminal.html`）。
    TermWinBackToList,
    TermWinListRefresh,
    TermWinListCreate,
    TermWinOpenSession(u32),
    TermWinRenameStart(u32),
    TermWinTerminateSession(u32),
    TermWinMoreToggle,
    TermWinMoreDismiss,
    TermWinMenuRename,
    TermWinMenuTerminate,
    TermWinNewLive,
    TermWinOpenDesktop,
    TermWinMinimize,
    TermWinToggleMaximize,
    TermWinClose,
    TermWinNoticeReconnect,
    TermWinLockToggleEye,
    TermWinLockSubmit,
    TermWinLockClearSaved,
    TermWinRenameClose,
    TermWinRenameSave,
    TermWinFontOpen,
    TermWinFontClose,
    TermWinFontTab(u8),
    TermWinFontSearch(String),
    TermWinFontMonoOnly(bool),
    TermWinFontRefresh,
    TermWinFontSelect(String, String),
    TermWinFontSizeChanged(u16),
    TermWinFontReset,
    TermWinFontSave,
    TermWinFontOpenDir,
    TermWinFontDismissFallback,
    FileUploadPick,
    FileDownloadPick,
    FileDirUp,
    FileDirRefresh,
    FileDirOpen(String),
    FileEntryDownload(String),
    FileMkdirOpen,
    FileRenameOpen(String, String),
    FileDeleteAsk(String, String),
    FileDeleteConfirm,
    FileDeleteCancel,
    FileClearFinished,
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
    /// 设置页「允许远程重启与关机本机」开关。
    RemotePowerToggled(bool),
    /// 设置页「活跃桌面收到远程重启/关机时弹出倒计时确认」开关。
    RemotePowerConfirmToggled(bool),
    /// 远程电源二次确认弹窗：提交发送指令。
    PowerConfirmSubmit,
    /// 远程电源二次确认弹窗：取消。
    PowerConfirmCancel,
    /// 主窗口顶部远程电源倒计时横幅：取消执行。
    PowerCountdownCancel,
    /// 独立模式本机收到远程电源指令时的确认弹窗：立即执行。
    HostPowerConfirmNow,
    /// 独立模式本机收到远程电源指令时的确认弹窗：取消。
    HostPowerConfirmCancel,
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
    UpdateCancel,
    UpdateOpenPage,
    UpdateRetry,
    /// 打开经安全白名单校验的外链（如更新说明 Markdown 中的 `https://` 链接；不关闭当前弹窗）。
    OpenExternalUrl(String),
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
    /// 门禁 1：检测连接预检（预览 Root CA 指纹与注册策略）。
    GateProbe,
    /// 门禁 1：展开/收起高级端口与 HTTPS 设置。
    GateAdvToggle,
    /// 门禁 1：服务器输入变更后使旧探测结果失效。
    GateInputChanged,
    /// 设置页「网络」面板服务器地址被编辑：使先前的新服务器指纹预检失效。
    NetworkOriginEdited,
    /// 门禁 2：切换登录 / 注册选项卡（`true` = 注册）。
    GateAuthTab(bool),
    /// 门禁 2：提交自助注册。
    GateRegister,
    /// 门禁 2b：提交强制修改初始密码。
    GateForcePasswordSubmit,
    /// 门禁 2b：放弃强制改密并退出登录。
    GateForcePasswordLogout,
    /// 侧栏：折叠或展开分组（`false` = 我的设备，`true` = 远程协助）。
    SidebarGroupToggle(bool),
    /// 侧栏：选中某台设备行。
    SidebarSelectDevice(String),
    /// 全局「本机被控中」横幅：展开/收起控制端详情抽屉。
    BannerExpandToggle,
    /// 全局「本机被控中」横幅抽屉：断开指定会话的控制端。
    BannerDisconnectSession(String),
    /// 后台更新就绪横幅：立即重启应用。
    UpdateRestartNow,
    /// 后台更新就绪横幅：暂不提醒。
    UpdateRestartDismiss,
    /// 关闭统一结构化错误常驻横幅。
    UiErrorBannerDismiss,
    /// 点击统一结构化错误常驻横幅的建议动作按钮。
    UiErrorBannerTrigger,
    /// 点击通用错误弹窗（`Modal::Notice`）的建议动作按钮。
    NoticeErrorTrigger,
    /// P1 被控端横幅：折叠/展开详情列表。
    P1BannerToggle,
    /// P1 被控端横幅：断开目标设备全部远控会话。
    P1DisconnectAll,
    /// P1 被控端横幅：断开指定控制端会话 `(target_id, controller_id, session_id)`。
    P1DisconnectController(String, String, String),
    /// P1 主操作：进入桌面。
    P1EnterDesktop,
    /// P1 离线唤醒按钮。
    P1WolWake,
    /// 打开 O1「更多工具」弹窗。
    OpenMoreTools,
    /// 执行 O1「更多工具」弹窗中的某项操作。
    MoreToolsPick(u8),
    /// 聚焦/唤起当前远程会话窗口。
    FocusSessionWindow,
    /// P3 全设备列表：折叠或展开分组（`false` = 电脑，`true` = 手机/平板）。
    P3GroupToggle(bool),
    /// 设备行快捷入口：针对指定设备打开工具面板 (`0` 终端 / `1` 文件 / `2` 端口映射)。
    DeviceOpenTool(String, u8),
    /// 设备信息弹窗内点「修改备注」。
    DeviceInfoRename,
    /// 设备信息弹窗内点「移除设备」。
    DeviceInfoRemove,
    /// 移除设备确认弹窗点「确认移除」。
    RemoveDeviceConfirm,
    /// P2 协助页：更换新的设备 ID。
    AssistRefreshId,
    /// P2 活跃会话快捷栏：切换到工具面板 Tab。
    P2SessionTool(u8),
    /// 会话 S2：展开或收起安全状态浮层。
    SessionShieldToggle,
    /// 会话 S2：检查或发起被控端远程更新（Windows / macOS）。
    SessionRemoteUpdateTrigger,
    /// 会话 S2：取消正在进行的被控端远程更新。
    SessionRemoteUpdateCancel,
    /// 会话 S1：展开或收起网络与媒体 4 段式详情浮层。
    SessionNetToggle,
    /// 会话 S1/S2：点击外部空白关闭浮层。
    SessionPopoversDismiss,
    /// 会话 S3：展开或收起控制中心双栏浮层。
    SessionControlCenterToggle,
    /// 会话 S3：打开控制中心并定位到指定分类（0 显示 / 1 画质 / 2 窗口与声音 / 3 安全 / 4 外设 / 5 工具与更多）。
    SessionControlCenterOpenTab(u8),
    /// 会话 S3：在控制中心内切换左侧分类。
    SessionControlCenterSelectTab(u8),
    /// 会话 S3：切换播放/静音远端声音（不依赖顶栏按钮选中态）。
    SessionMuteToggle,
    /// 会话 S1：点击顶栏「+」创建虚拟显示器。
    SessionAddVirtualDisplay,
    /// 会话 S1/S3：切换到指定显示器 ID。
    SessionSwitchDisplay(u32),
    /// 会话 S1：移除指定虚拟显示器 ID。
    SessionRemoveVirtualDisplay(u32),
    /// 会话 S3：一键消除黑边，等比缩放贴合画面。
    SessionFitWindow,
    /// 会话 S3：切换画质模式（自动均衡 / 办公清晰 / 游戏模式）。
    SessionCodecPrefPicked(rc_client_core::codec_selector::CodecSelectionPref),
    /// 会话 S3：选择视频编码格式（仅具体格式 AV1 / HEVC / H.264；稳定枚举 ID，不依赖动态列表下标）。
    SessionCodecChoicePicked(rc_client_core::display_ctrl::StreamCodec),
    /// 会话 S3：主动触发本机硬件编解码能力重新检测。
    SessionCodecReprobe,
    /// 会话 S3 / 舞台：切换连接模式（自动 / 仅 P2P / TCP 中继）并重连。
    SessionConnectionModePicked(rc_client_core::app_prefs::ConnectionMode),
    /// 会话 S3：开关静止画面无损文字锐化。
    SessionStillRefinementToggle,
    /// 会话 S3：切换观看模式（仅观看不控）。
    SessionWatchOnlyToggle,
    /// 会话 S3：立即锁定被控端屏幕。
    SessionLockRemoteNow,
    /// 会话 S2 安全盾：提交本人自控的远程密码解锁（密码从解锁卡片读）。
    SessionUnlockDesktopSubmit,
    /// 会话 S2 安全盾：使用本机 DPAPI 已保存密码立即解锁远程桌面。
    SessionUnlockWithSavedPassword,
    /// 会话 S1 舞台自动解锁横幅：取消当前在途自动解锁并向远端发送 `DesktopUnlockCancel`。
    SessionCancelAutoUnlock,
    /// 设备信息弹窗：切换该设备「连接时自动解锁」开关。
    DeviceAutoUnlockToggled(bool),
    /// 设备信息弹窗：展开/切换系统密码编辑区。
    DeviceAutoUnlockEditOpen,
    /// 设备信息弹窗：取消编辑系统密码。
    DeviceAutoUnlockEditCancel,
    /// 设备信息弹窗：保存（支持在线校验时先走 `VerifySystemPasswordRequest`）系统密码。
    DeviceAutoUnlockSave,
    /// 设备信息弹窗：清除该设备已保存的系统密码并关闭自动解锁。
    DeviceAutoUnlockClear,
    /// 设置页 → 安全：清除全部已保存的被控端登录密码。
    ClearAllDevicePasswords,
    /// 会话 S3：切换退出后自动锁屏。
    SessionAutoLockExitToggle,
    /// 会话 S2：自动锁屏开关拨动。
    SessionSecAutoLockToggled(bool),
    /// 会话 S3：切换被控端静音运行。
    SessionHostMuteToggle,
    /// 会话 S2：被控静音开关拨动。
    SessionSecHostMuteToggled(bool),
    /// 会话 S3：切换退出后恢复被控端声音设置。
    SessionHostRestoreAudioToggle,
    /// 会话 S3：设置被控端防窥模式（`"off"` | `"privacy"` | `"black"`）。
    SessionPrivacyModePicked(String),
    /// 会话 S2：防窥模式下拉框切换。
    SessionSecPrivacyComboChanged,
    /// 打开隐私屏保设置弹窗。
    SessionPrivacyOpenModal,
    /// 关闭隐私屏保设置弹窗。
    SessionPrivacyCloseModal,
    /// 选中隐私屏保内置预设或自定义项。
    SessionPrivacySelectPreset(String),
    /// 选择本地自定义隐私屏保图片。
    SessionPrivacyPickCustom,
    /// 点击自定义隐私屏保卡片（有图时切换选中 `custom`，无图时触发选图）。
    SessionPrivacyCustomCardClick,
    /// 打开隐私屏保效果全屏预览浮层。
    SessionPrivacyOpenPreview,
    /// 关闭隐私屏保效果全屏预览浮层。
    SessionPrivacyClosePreview,
    /// 确认保存并启用隐私屏保。
    SessionPrivacyConfirm,
    /// 会话 S3：切换发送系统快捷键到被控端。
    SessionSendSysShortcutsToggle,
    /// 打开系统快捷键例外弹窗。
    SessionShortcutsOpenModal,
    /// 关闭系统快捷键例外弹窗。
    SessionShortcutsCloseModal,
    /// 重置系统快捷键例外列表为默认。
    SessionShortcutsReset,
    /// 保存系统快捷键例外列表。
    SessionShortcutsSave,
    /// 会话 S3：发送快捷组合键（索引对应 `sess::QUICK_COMBOS`）。
    SessionSendCombo(usize),
    /// 会话 S3：切换剪贴板双向同步。
    SessionToggleClipboard,
    /// 会话 S3：切换性能 HUD 显示状态。
    SessionToggleHud,
    /// 会话 S3：手动请求关键帧 (IDR)。
    SessionRequestIdr,
    /// 会话 S3：从工具菜单打开对应 Tab（0 终端 / 1 文件 / 2 端口）。
    SessionOpenToolPanelTab(u8),
    /// 会话舞台：连接中取消等待（发送 `ConnectCancel`）。
    SessionCancelConnect,
    /// 会话舞台：重连中立即重试。
    SessionRetryNow,
    /// 会话舞台：从纯工具模式原地热升级为完整远程桌面。
    SessionUpgradeToDesktop,
    /// 会话顶栏：打开单应用无缝窗口选择器并刷新远端应用列表。
    SessionWindowModeOpen,
    /// 单应用选择器：点击顶栏安全盾按钮打开统一安全状态气泡。
    AppPickerShieldToggle,
    /// 单应用选择器：刷新应用列表。
    AppPickerRefresh,
    /// 单应用选择器：关闭弹窗。
    AppPickerClose,
    /// 单应用选择器：按关键字过滤应用。
    AppPickerSearch(String),
    /// 单应用选择器：窗口采集显示方案下拉变更（按设备持久化，core v0.2.66）。
    AppPickerSchemeChanged,
    /// 单应用选择器：将虚拟屏上的所有共享窗口一键撤回主物理屏。
    AppPickerRescueToMain,
    /// 单应用选择器：开关单应用远程音频推送（`WindowAudioControl`）。
    AppPickerAudioToggled(bool),
    /// 单应用选择器：取消全部在途窗口文件拖放传输。
    AppPickerCancelDrops,
    /// 单应用选择器：打开指定远端应用窗口。
    AppPickerOpenApp(String),
    /// 单应用选择器：停止共享（`quit_app=false`）或退出（`quit_app=true`）指定远端应用。
    AppPickerCloseApp(String, bool),
    /// 设置页：默认画质偏好变更。
    DefaultCodecPrefChanged,
    /// 设置页：编码显卡选择变更。
    EncodeGpuChanged,
    /// 设置页：解码显卡选择变更。
    DecodeGpuChanged,
    /// 设置页：保持唤醒时长模式变更。
    KeepAwakeChanged,
    /// 设置页：关闭主窗口策略变更（隐藏托盘 / 退出应用）。
    CloseWindowPolicyChanged,
    /// 设置页：选择文件传输保存目录。
    ChooseFileTransferDir,
    /// 设置页：恢复默认文件传输保存目录。
    ResetFileTransferDir,
    /// 设置页：默认连接模式变更。
    DefaultConnModeChanged,
    /// 设置页：UPnP / NAT-PMP 自动端口映射开关。
    UpnpToggled(bool),
    /// 设置页：保存更新镜像加速前缀。
    UpdateMirrorSave,
    /// 设置页：重新检测本机虚拟显示器驱动（Parsec VDD）状态。
    VddRefreshStatus,
    /// 设置页：弹出「安装官方虚拟显示器驱动」显式确认弹窗。
    VddInstallAsk,
    /// 设置页：弹出「卸载虚拟显示器驱动」显式确认弹窗。
    VddUninstallAsk,
    /// 虚拟显示器驱动确认弹窗：用户显式点击确认提交。
    VddConfirmSubmit,
    /// 虚拟显示器驱动确认弹窗：取消关闭。
    VddConfirmCancel,
    /// 设置页：取消在途的虚拟显示器驱动安装包下载。
    VddCancelDownload,
    /// 设置页：通过默认浏览器手动下载 Parsec VDD 官方驱动安装包（离线兜底）。
    VddOpenManualDownload,
    /// 菜单/设置页：完全退出整套应用（含后台托管进程）。
    QuitApp,
    /// 占位按钮统一轻提示。
    PlaceholderToast(&'static str),
    /// 更多工具弹层：进入 / 退出「调整顺序」模式。
    MoreToolsReorderToggle,
    /// 更多工具弹层：把一个工具上移 / 下移一位（键见 MORE_TOOL_KEYS_DEFAULT）。
    MoreToolMove(String, bool),
    /// 更多工具弹层：关闭弹层。
    MoreToolsClose,
    /// 设备信息弹窗：复制设备信息纯文本。
    DeviceInfoCopy,
    /// 设备控制页标题菜单：打开当前详情设备的信息弹窗。
    P1DeviceInfo,
    /// 设备控制页标题菜单：修改当前详情设备的备注。
    P1DeviceRename,
    /// 设备控制页标题菜单：对当前详情设备发起移除确认。
    P1DeviceRemoveAsk,
    /// 设备控制页标题 ⋯ 菜单由 XAML Flyout 自动弹出；Click 仅满足引用检查。
    P1TitleMenu,
    /// 预览台工具条的通用槽位点击（i = 槽位序号；内容由排序前四名决定）。
    P1ToolbarSlot(usize),
    /// 文件传输冲突弹窗的决策（`0` 跳过 / `1` 自动重命名 / `2` 覆盖）。
    TransferConflictDecide(u8),
}

pub(crate) enum Event {
    Click(Action),
    RestoreFinished(std::result::Result<Option<AccountSession>, String>),
    LoginFinished(std::result::Result<AccountSession, String>),
    RegisterFinished(std::result::Result<AccountSession, String>),
    ForcePasswordChanged(std::result::Result<AccountSession, String>),
    LogoutFinished(std::result::Result<(), String>),
    SaveServerFinished(std::result::Result<bool, String>),
    GateProbeFinished(std::result::Result<crate::biz::settings::ProbePreview, String>),
    /// 设置页网络面板首次输入新服务器时的 CA 指纹预检结果（需用户核对后二次确认保存）。
    NetworkServerProbeFinished(std::result::Result<crate::biz::settings::ProbePreview, String>),
    AuthConfigFetched(std::result::Result<bool, String>),
    DevicesFinished(
        std::result::Result<Vec<MyDeviceInfo>, String>,
        u64,
        u64,
        u64,
    ),
    /// 静默刷新设备列表的结果（信令重新连上 / 回到前台时触发；不置忙碌，失败不打扰）。
    DevicesRefreshed(
        std::result::Result<Vec<MyDeviceInfo>, String>,
        u64,
        u64,
        u64,
    ),
    DeviceActionFinished(std::result::Result<(), String>),
    /// 移除设备完成（附目标设备 ID，便于成功后级联清理该设备的自动解锁偏好与 DPAPI 凭据）。
    DeviceRemoved(String, std::result::Result<(), String>),
    /// 「断开远程连接」请求发出去的结果（后台线程，附带本地递增序号用于抑制乱序晚到结果）。
    DeviceDisconnectFinished(String, u64, std::result::Result<(), String>),
    SessionLaunched(Box<SessionLaunchOutcome>, String, String),
    /// 会话窗口舞台布局或合成比例失效（按窗口代次去重，绕过 busy 与安全锁定过滤，§5.1）。
    StageLayoutInvalidated(u64),
    SessionPointer(SessionPointerEvent),
    SessionKey(SessionKeyEvent),
    /// 会话窗口 / 焦点宿主获得键盘焦点（FIFO 因果保序对齐键盘锁定态并同步钩子）。
    SessionFocusGained {
        window_gen: u64,
    },
    /// 会话窗口激活态或模态循环状态变化（供同步快捷键钩子与锁屏自愈）。
    SessionWindowActiveChanged {
        window_gen: u64,
        active: bool,
    },
    /// 本机 Windows 会话锁屏 / 解锁通知（`WM_WTSSESSION_CHANGE`，FIFO 因果保序）。
    OsScreenLockChanged(bool),
    /// 低级快捷键钩子延迟卸载完成触发器（最后一枚已吞按键抬起后在回调外执行 `UnhookWindowsHookEx`）。
    ShortcutHookSync,
    /// 沉浸全屏窗口统一 FIFO 事件（附带 `imm_gen` 过滤退役/旧窗过期事件，与钩子严格全序）。
    Immersive {
        imm_gen: u64,
        event: crate::ui::immersive_window::ImmersiveEvent,
    },
    Terminal(TerminalEvent),
    HostStarted(
        u64,
        std::result::Result<rc_appcore::host::StartedHost, String>,
    ),
    /// 启动期/登录态切换后探测到的守护服务状态（携带单调代次防乱序覆盖，不干扰 `busy` / `handoff_in_flight`）。
    AutoStartProbed(u64, crate::biz::autostart::AutoStartResult),
    /// 后台线程探测到的虚拟显示器驱动状态（携带单调代次防乱序覆写，零阻塞 UI 线程）。
    VddStatusProbed(u64, rc_vdd_win::types::VddStatusSnapshot),
    /// 虚拟显示器驱动下载/安装/卸载实时阶段提示（`cancellable = false` 时立即收起取消按钮）。
    VddOpProgress(u64, String, bool),
    /// 虚拟显示器驱动安装或卸载执行完毕结果。
    VddOpFinished(u64, VddOpKind, std::result::Result<VddOpOutcome, String>),
    AutoStartFinished(std::result::Result<crate::biz::autostart::AutoStartResult, (String, bool)>),
    /// 代理模式后台 500ms 同步线程投递的精简快照或离线事件（附带单调 `sync_gen` 过滤已停旧线程滞留消息）。
    AgentSync(u64, crate::biz::agent_proxy::AgentSyncUpdate),
    /// 守护观察者或本地维护线程同步/续签了最新设备证书（附可选最新守护 `auth_epoch`）。
    DaemonCertSynced(Option<u64>),
    /// 代理模式下刷新 8 位临时验证码结果。
    HostTempCodeRotated(std::result::Result<String, String>),
    /// 代理模式下断开本机被控会话的异步结果。
    LocalHostDisconnectFinished(u64, std::result::Result<(), String>),
    UpdateCheckFinished(std::result::Result<crate::biz::update_check::UpdateCheck, String>),
    /// 后台静默定期检查更新的结果（不改 busy 状态，失败静默退避重试）。
    SilentUpdateFinished(std::result::Result<crate::biz::update_check::UpdateCheck, String>),
    /// 本机自更新的下载与安装实时进度快照。
    UpdateProgress(rc_client_core::updater::UpdateProgress),
    /// 本机自更新执行完毕结果（拉起安装程序或打开便携包目录）。
    UpdateInstallFinished(std::result::Result<crate::biz::update_check::InstallOutcome, String>),
    /// 后台线程完成隐私屏保自定义图片压缩与校验后的异步回调（携带单调序号淘汰过期操作）。
    PrivacyImageProcessed {
        seq: u64,
        result: std::result::Result<Vec<u8>, String>,
    },
    /// 后台工作线程消费并落盘 `WindowDropUpdateEvent::InboundCompleted` 临时文件的结果。
    WindowDropSaved(String, std::result::Result<std::path::PathBuf, String>),
    /// 后台检查被控端平台最新 Release 结果（附 `(check_gen, attempt_id)` 防 ABA）。
    RemoteHostReleaseChecked {
        check_gen: u64,
        attempt_id: u64,
        platform: rc_appcore::updater::UpdateTargetPlatform,
        user_initiated: bool,
        result: std::result::Result<Option<rc_client_core::updater::ReleaseInfo>, String>,
    },
    /// 远程更新即将重启前通知 UI 线程向控制端发送 `ByeReason::SessionSwitching`。
    PrepareRemoteUpdateRestart,
    /// 修改密码的结果（后台线程；纳管态附带最新 `auth_epoch`）。
    PasswordChanged(std::result::Result<Option<u64>, String>),
    /// 安全密钥的校验值算好了（后台线程：PBKDF2 要算一会儿）。
    LockKeyReady(std::result::Result<rc_appcore::client_lock::Verifier, String>),
    /// 解锁校验的结果（后台线程）：密钥对不对。
    LockVerified(bool),
    WolFinished(String, std::result::Result<String, String>),
    /// 发起远程重启 / 关机指令的异步结果。
    PowerActionFinished {
        target_id: String,
        device_name: String,
        action: rc_client_core::platform::PowerActionKind,
        result: std::result::Result<
            rc_client_core::signal_client::PowerActionAckResult,
            Box<rc_client_core::ui_error::UiError>,
        >,
    },
    /// 控制端取消在途远程电源倒计时的异步结果。
    PowerCancelFinished {
        request_id: String,
        result: std::result::Result<(), String>,
    },
    /// 设备证书续签结果（后台线程）。
    CertRenewFinished(std::result::Result<String, String>),
    /// P2 更换本机设备 ID 结果（后台线程，返回新设备码与刷新后的设备列表）。
    AssistRefreshIdFinished(
        std::result::Result<(String, Vec<MyDeviceInfo>), String>,
        u64,
        u64,
        u64,
    ),
    /// 剪贴板文本读回来了（终端粘贴用；携带会话代次与目标 `term_id` 防跨会话/切标签串贴）。
    ClipboardRead {
        attempt_id: u64,
        term_id: Option<u32>,
        result: std::result::Result<String, String>,
    },
    /// 异步检查 DPAPI 是否已保存当前设备终端锁屏密码的结果。
    TerminalCredChecked {
        session_gen: u64,
        unlock_seq: u64,
        has_saved: bool,
    },
    /// 异步从 DPAPI 解密终端锁屏密码用于静默自动解锁的结果。
    TerminalCredLoaded {
        session_gen: u64,
        unlock_seq: u64,
        device_key: String,
        result: std::result::Result<Option<zeroize::Zeroizing<String>>, String>,
    },
    /// 异步写入 DPAPI 终端锁屏密码的结果。
    TerminalCredSaved {
        session_gen: u64,
        result: std::result::Result<(), String>,
    },
    /// 异步删除 DPAPI 已保存终端锁屏密码的结果。
    TerminalCredDeleted {
        session_gen: u64,
        result: std::result::Result<(), String>,
    },
    /// 桌面自动解锁与已保存系统密码后台 DPAPI 回调事件。
    AutoUnlock(AutoUnlockEvent),
    /// 异步扫描本机系统字体目录的结果。
    TerminalLocalFontsLoaded(std::result::Result<Vec<rc_tools::fonts::TerminalFontInfo>, String>),
    /// 异步检查远程字体本地 LRU 磁盘缓存的结果（零阻塞 UI 线程）。
    TerminalRemoteFontCacheChecked {
        seq: u64,
        font_id: String,
        family: String,
        cached: Option<std::path::PathBuf>,
    },
    /// 异步将远端拉取的字体落盘校验完成的结果（UI 线程据此注册私有字体并刷新画布）。
    TerminalRemoteFontPrepared {
        seq: u64,
        font_id: String,
        family: String,
        result: std::result::Result<std::path::PathBuf, String>,
    },
    /// 工具面板分隔条：按下 / 拖动（相对按下点的横向位移，逻辑像素）/ 松开。
    ToolSplitter(Option<f64>),
    /// 系统网络接口 / 路由变化（`NotifyIpInterfaceChange`，切网快恢复用）。
    NetworkChanged,
    /// 轻提示淡出完了，可以收起来（见 `motion.rs`）。
    ToastFaded,
}

/// 虚拟显示器驱动显式操作类型（安装或卸载）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VddOpKind {
    Install,
    Uninstall,
}

/// 桌面自动解锁与已保存设备密码的异步 DPAPI 回调事件。
pub(crate) enum AutoUnlockEvent {
    CredChecked {
        session_gen: u64,
        clear_epoch: u64,
        has_saved: bool,
    },
    CredLoaded {
        session_gen: u64,
        load_seq: u64,
        manual_trigger: bool,
        result: std::result::Result<Option<zeroize::Zeroizing<String>>, String>,
    },
    CredSaved {
        device_key: String,
        enable_pref: bool,
        clear_epoch: u64,
        from_device_info_seq: Option<u64>,
        result: std::result::Result<(), String>,
    },
    CredDeleted {
        device_key: String,
        from_device_info_seq: Option<u64>,
        result: std::result::Result<(), String>,
    },
    DeviceInfoCredChecked {
        seq: u64,
        clear_epoch: u64,
        device_key: String,
        has_saved: bool,
    },
    AllCredsCleared {
        user_triggered: bool,
        result: std::result::Result<(), String>,
    },
}

/// 虚拟显示器驱动安装/卸载结果摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VddOpOutcome {
    pub(crate) reboot_required: bool,
    pub(crate) detail: Option<String>,
}

/// 会话启动结果（Box 降低 Event 枚举整体尺寸）。
pub(crate) struct SessionLaunchOutcome {
    pub(crate) result: std::result::Result<SessionHandle, String>,
    pub(crate) target_id: String,
    pub(crate) target_name: String,
    /// 发起这次连接时带没带「接管」。
    pub(crate) takeover: bool,
    /// 发起连接时的本地代次，用于丢弃已被取消或过期的回调。
    pub(crate) attempt_id: u64,
    /// 本次连接是否为仅工具模式（不启动桌面视频流）。
    pub(crate) tools_only: bool,
    /// 本次连接期望打开的 UI 宿主目标。
    pub(crate) launch_target: LaunchUiTarget,
    /// 本次连接是否处于仅观看模式。
    pub(crate) watch_only: bool,
    /// 本次连接初始传入 `UiSessionConfig` 的静止画面无损文字锐化开关状态。
    pub(crate) still_refinement_enabled: bool,
}

/// 会话舞台鼠标事件（纯值，入队时携带目标代次、已显示几何快照与按压序号，§4.2 / R02 / R06）。
#[derive(Debug, Clone)]
pub(crate) enum SessionPointerEvent {
    Move {
        stamp: Option<super::session_pointer::InputStamp>,
        x: f64,
        y: f64,
    },
    ButtonDown {
        stamp: Option<super::session_pointer::InputStamp>,
        press_seq: u64,
        x: f64,
        y: f64,
        button: u8,
    },
    ButtonUp {
        stamp: Option<super::session_pointer::InputStamp>,
        press_seq: Option<u64>,
        x: f64,
        y: f64,
        button: u8,
    },
    Wheel {
        stamp: Option<super::session_pointer::InputStamp>,
        delta: i32,
    },
    /// 指针捕获丢失 / 取消：按 `press_seq` 与内置目标代次精确释放剩余未松开按键（不动键盘修饰键）。
    CancelPresses {
        presses: Vec<super::session_pointer::CanceledPress>,
    },
    /// 舞台/焦点宿主失焦：按入队目标代次释放当前会话的键鼠与修饰键（新会话/新屏拒收旧失焦）。
    ReleaseAll {
        target: super::session_pointer::InputTargetStamp,
    },
}

/// 会话键盘事件（纯值，入队时绑定目标代次与硬件归一化扫描码，防跨会话串键与左右修饰键折叠）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct SessionKeyEvent {
    pub(crate) key: VirtualKey,
    pub(crate) scancode: u16,
    pub(crate) was_key_down: bool,
    pub(crate) pressed: bool,
    #[allow(dead_code)] // Item 3 快捷键钩子标记来源
    pub(crate) from_hook: bool,
    pub(crate) target: super::session_pointer::InputTargetStamp,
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
            Action::LockOnExitToggled(_) => Some(Action::LockOnExitToggled(on)),
            Action::HostToggle(_) => Some(Action::HostToggle(on)),
            Action::AutoStartToggled(_) => Some(Action::AutoStartToggled(on)),
            Action::WolToggled(_) => Some(Action::WolToggled(on)),
            Action::RemotePowerToggled(_) => Some(Action::RemotePowerToggled(on)),
            Action::RemotePowerConfirmToggled(_) => Some(Action::RemotePowerConfirmToggled(on)),
            Action::LogToggled(_) => Some(Action::LogToggled(on)),
            Action::DebugLogToggled(_) => Some(Action::DebugLogToggled(on)),
            Action::FileTransferToggled(_) => Some(Action::FileTransferToggled(on)),
            Action::AssistToggled(_) => Some(Action::AssistToggled(on)),
            Action::UpdateAutoCheckToggled(_) => Some(Action::UpdateAutoCheckToggled(on)),
            Action::LockAutoAssistToggled(_) => Some(Action::LockAutoAssistToggled(on)),
            Action::LockAutoStartToggled(_) => Some(Action::LockAutoStartToggled(on)),
            Action::SessionSecHostMuteToggled(_) => Some(Action::SessionSecHostMuteToggled(on)),
            Action::SessionSecAutoLockToggled(_) => Some(Action::SessionSecAutoLockToggled(on)),
            Action::UpnpToggled(_) => Some(Action::UpnpToggled(on)),
            Action::DeviceAutoUnlockToggled(_) => Some(Action::DeviceAutoUnlockToggled(on)),
            Action::AppPickerAudioToggled(_) => Some(Action::AppPickerAudioToggled(on)),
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
                | Action::LockOnExitToggled(_)
                | Action::AssistToggled(_)
                | Action::FileTransferToggled(_)
                | Action::UpdateAutoCheckToggled(_)
                | Action::WolToggled(_)
                | Action::RemotePowerToggled(_)
                | Action::RemotePowerConfirmToggled(_)
                | Action::LogToggled(_)
                | Action::DebugLogToggled(_)
                | Action::SessionSecHostMuteToggled(_)
                | Action::SessionSecAutoLockToggled(_)
                | Action::UpnpToggled(_)
                | Action::DeviceAutoUnlockToggled(_)
                | Action::AppPickerAudioToggled(_)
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
                | Action::AutoStartToggled(_)
                | Action::QualityChanged
                | Action::DefaultCodecPrefChanged
                | Action::EncodeGpuChanged
                | Action::DecodeGpuChanged
                | Action::KeepAwakeChanged
                | Action::CloseWindowPolicyChanged
                | Action::ChooseFileTransferDir
                | Action::ResetFileTransferDir
                | Action::DefaultConnModeChanged
                | Action::UpnpToggled(_)
                | Action::UpdateMirrorSave
                | Action::VddInstallAsk
                | Action::VddUninstallAsk
                | Action::VddConfirmSubmit
                | Action::VddCancelDownload
                | Action::VddOpenManualDownload
                | Action::UpdateDownload
                | Action::UpdateCancel
                | Action::SessionRemoteUpdateTrigger
                | Action::SessionRemoteUpdateCancel
                | Action::QuitApp
                | Action::ProxyApply
                | Action::ProbeServer
                | Action::SaveServer
                | Action::OpenLockSettings
                | Action::LockAutoAssistToggled(_)
                | Action::LockAutoStartToggled(_)
                | Action::WolToggled(_)
                | Action::RemotePowerToggled(_)
                | Action::RemotePowerConfirmToggled(_)
                | Action::LogToggled(_)
                | Action::DebugLogToggled(_)
                | Action::LogLevelChanged
                | Action::LogRetentionChanged
                | Action::AssistRefreshId
                | Action::TermWinFontSave
                | Action::TermWinLockClearSaved
                | Action::SessionUnlockWithSavedPassword
                | Action::DeviceAutoUnlockToggled(_)
                | Action::DeviceAutoUnlockEditOpen
                | Action::DeviceAutoUnlockSave
                | Action::DeviceAutoUnlockClear
                | Action::ClearAllDevicePasswords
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
        assert!(Action::RemotePowerToggled(true).is_light_toggle());
        assert!(Action::RemotePowerToggled(true).is_protected_by_lock());
        assert!(Action::RemotePowerConfirmToggled(true).is_light_toggle());
        assert!(Action::RemotePowerConfirmToggled(true).is_protected_by_lock());
        assert!(matches!(
            Action::from_switch(&Action::RemotePowerToggled(false), true),
            Some(Action::RemotePowerToggled(true))
        ));
        assert!(matches!(
            Action::from_switch(&Action::RemotePowerConfirmToggled(false), true),
            Some(Action::RemotePowerConfirmToggled(true))
        ));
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
            Action::VddInstallAsk,
            Action::VddUninstallAsk,
            Action::VddConfirmSubmit,
            Action::VddCancelDownload,
            Action::VddOpenManualDownload,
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
