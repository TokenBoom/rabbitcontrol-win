//! 应用装配核心：App 结构、事件循环、动作调度与全局辅助。

//! UI 线程应用壳：路由、页面装配与事件分发。
//!
//! 线程模型：仅向 UI 线程传递纯值消息（XAML 控件始终停留在 STA 线程
//! 内）；后台线程经 [`Events`] 回投 [`Event`]，由 50ms 定时器与显式通知
//! 共同驱动 `dispatch` 排空。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::app::actions::HostVerifyUiMode;
use rc_client_core::app_prefs::{self, AppPrefs};
use rc_client_core::auth_client::MyDeviceInfo;

use windows::{
    core::{Interface, Result, HSTRING},
    System::VirtualKey,
    Win32::UI::HiDpi::GetDpiForWindow,
    UI::Xaml::{
        Application,
        Controls::Primitives::{ButtonBase, ToggleButton},
        Controls::{ComboBox, Control, PasswordBox, StackPanel, TextBlock, TextBox, ToggleSwitch},
        FrameworkElement,
        Input::KeyEventHandler,
        Markup::XamlReader,
        RoutedEventHandler, UIElement, Visibility,
    },
};

use rc_client_core::session_bridge::{SessionHandle, SessionUpdate};
use windows::Win32::UI::WindowsAndMessaging::{SC_MAXIMIZE, SC_MINIMIZE, SC_RESTORE};
use windows::UI::Xaml::Controls::{SwapChainPanel, ToolTipService};

/// 全局禁用控件清单（busy 态）；缺失的条目自动跳过。
const BUSY_CONTROLS: &[&str] = &[
    "SignIn",
    "Email",
    "Password",
    "Origin",
    "GateApiPort",
    "SignalPort",
    "RelayPort",
    "GateProbeBtn",
    "GateTabLogin",
    "GateTabRegister",
    "RegEmail",
    "RegName",
    "RegPassword",
    "RegConfirm",
    "RegSubmit",
    "GateCpCurrent",
    "GateCpNew",
    "GateCpConfirm",
    "GateCpSubmitBtn",
    "GateCpLogoutBtn",
    "SaveServer",
    "RefreshDevices",
    "ConnectPeerButton",
    "PeerCodeBox",
    "LogoutButton",
    "ProbeServer",
    "NetworkOrigin",
    "NetworkSignalPort",
    "NetworkRelayPort",
    // 这两个开关会发起耗时流程（启动被控服务 / 提权安装服务），忙碌期间必须禁用，
    // 否则开关拨过去了操作却被拦下，显示的状态和实际对不上
    "HostSwitch",
    "AutoStartToggle",
];

struct ActiveSession {
    handle: SessionHandle,
    video: Option<(u32, u32)>,
    watch_only: bool,
    /// 当前是否处于仅开启工具通道、暂不传输音视频的后台模式。
    tools_only: bool,
    target_name: String,
    target_id: String,
    /// 「自适应」码率最近一次下发的值（0 = 这次会话还没下发过）：和推荐值一样就不重复下发。
    auto_bitrate_sent_bps: u32,
    /// 当前会话生效的静止画面无损文字锐化状态（自适应高码率联动时可与全局偏好独立）。
    still_refinement_enabled: bool,
}

/// 独立模式下的统一保序信令增量（用于 REST 回包后按严格递增 `seq` 重放）。
pub(crate) enum StandaloneSignalDelta {
    DeviceStatus {
        device_id: String,
        online: bool,
        allow_remote_control: bool,
    },
    ControlState {
        device_id: String,
        controllers: Vec<rc_client_core::signal_client::ActiveControllerSummary>,
    },
    WolCapability {
        device_id: String,
        wol_capable: bool,
    },
    PowerCapability {
        device_id: String,
        power_control_capable: bool,
    },
}

pub struct App {
    /// 界面的最外层容器：底色与侧栏相同。小屏上内容等比缩小时，缩出来的地方露出的是它。
    canvas: windows::UI::Xaml::Controls::Grid,
    root: FrameworkElement,
    hwnd: windows::Win32::Foundation::HWND,
    last_dpi: u32,
    /// 小屏适配系数（1.0 = 按设计尺寸原样显示）：工作区装不下 1000×660 时窗口和内容一起等比缩小。
    fit: f64,
    events: Events,
    /// 系统网络接口 / 路由变化监听器（活着就行，事件经 events 通道进来）。
    net_monitor: Option<rc_win32core::net_monitor::NetworkChangeMonitor>,
    /// 网络变化的合并窗口（断网不触发、恢复立即触发、抖动 3 秒冷却）。
    net_debounce: rc_appcore::net_debounce::NetworkDebounce,
    inbox: Receiver<Event>,
    auth: AuthRuntime,
    runtime: Arc<SignalRuntime>,
    history: Mutex<TargetHistory>,
    prefs: Mutex<AppPrefs>,
    busy: bool,
    logged_in: bool,
    /// 设备列表正在后台拉取（忙碌的与静默的共用一个在途标记，避免重复请求）。
    devices_refreshing: bool,
    /// 上次拿到设备列表的 tick：回到前台时按冷却时间决定要不要再刷。
    devices_refreshed_tick: Option<u64>,
    /// 上次看到的信令在线状态与本机设备码：两者之一变了就重新拉设备列表。
    signal_online: bool,
    signal_device_id: Option<String>,
    page: Page,
    devices: Vec<MyDeviceInfo>,
    online_override: std::collections::HashMap<String, bool>,
    /// 独立模式下的单调实时事件序号及统一保序有界增量缓冲（供 REST 返回后按 `seq > base_seq` 重放）。
    standalone_events_seq: u64,
    standalone_deltas: std::collections::VecDeque<(u64, StandaloneSignalDelta)>,
    /// 设备列表 REST 刷新单调代次（抑制乱序晚到或登出前在途响应覆写新状态）。
    devices_refresh_gen: u64,
    last_applied_devices_gen: u64,
    /// 各设备此刻的活跃控制端（设备码 → 名单）；只记有人在控制的设备。
    /// 来源：拉设备列表时的快照，以及信令实时推送的变更。
    controlled: std::collections::HashMap<
        String,
        Vec<rc_client_core::signal_client::ActiveControllerSummary>,
    >,
    /// 「接管设备」确认框要连的设备码。
    takeover_target: Option<String>,
    takeover_watch_only: Option<bool>,
    lan_codes: Vec<String>,
    history_tab_fav: bool,
    tick: u64,
    session: Option<ActiveSession>,
    session_view: SessionView,
    session_hud: Option<rc_client_core::hud::HudSnapshot>,
    /// 低频网络与 NAT 诊断快照（独立缓存，不写入 `session_view`，重连或结束会话时清空）。
    session_net_diag: Option<rc_client_core::session_bridge::NetworkDiagnostics>,
    /// 被控端锁屏 / 采集挂起提示状态机（未锁屏瞬态挂起 1 秒防抖 + 活跃帧过期兜底自愈）。
    host_screen_hint: sess::HostScreenHintTracker,
    /// 被控端的桌面远程解锁能力快照（控 macOS 被控端时才有意义；会话结束清空）。
    host_unlock_caps: Option<sess::HostUnlockCaps>,
    /// 桌面解锁请求在途标记（防重复提交；结果回执到达后清除）。
    desktop_unlock_in_flight: bool,
    /// 单线程串行 FIFO 设备系统密码 DPAPI 工作线程（W3 终端与 S1 桌面自动解锁共享）。
    device_cred: crate::biz::device_cred_worker::DeviceCredWorker,
    /// 桌面自动解锁与已保存密码 UI 状态（实现见 `pages/desktop_auto_unlock.rs`）。
    auto_unlock: pages::desktop_auto_unlock::DesktopAutoUnlockUiState,
    /// 设置页「被控验证方式」当前记着的模式；用来区分用户操作与载入设置时的拨动。
    host_verify_mode: Option<HostVerifyUiMode>,
    quality: sess::QualityState,
    quality_fps_options: Vec<u32>,
    /// 当前连接尝试序号（用于屏蔽已取消/过期连接请求的异步回传）。
    connect_attempt_id: u64,
    /// 正在进行的信令连接取消开关。
    connect_cancel_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// 最近一次会话连接参数 `(目标标识, 是否仅观看)`，供舞台重连与接管复用。
    last_connect_target: Option<(String, bool)>,
    /// 最近一次发起会话是否为纯工具模式。
    last_connect_tools_only: bool,
    /// 「保持电脑唤醒状态」系统电源请求守卫与截止时刻。
    keep_awake_guard: Option<rc_win32core::PowerRequest>,
    keep_awake_until: Option<std::time::Instant>,
    /// 会话窗内底部 Toast 自动消失的 tick 截止时刻。
    session_toast_until: Option<u64>,
    /// 会话进入流畅传输时的起始 tick（HUD 缺省时推算计时器）。
    session_started_tick: u64,
    /// 会话结束原因是否属于目标正在被其它设备控制（舞台按钮切换为「接管设备」）。
    session_ended_busy_controlled: bool,
    /// 本次会话是否曾经成功协商进入过已连接状态（区分从未建连即失败与连上后断线）。
    session_seen_connected: bool,
    /// 算力自适应降档提示去重签名。
    session_adaptive_notice_key: String,
    /// `codec_choice_v1` 两阶段终态提示去重签名。
    session_codec_feedback_key: String,
    /// 当前会话已生效的防窥模式（`"off"` | `"privacy"` | `"black"`）。
    session_privacy_mode: String,
    /// 当前防窥屏保预设 ID。
    session_privacy_preset: String,
    /// 隐私屏保配置弹窗内的暂存预设选择。
    session_privacy_draft_preset: String,
    /// 当前被控端是否支持物理防窥幕布（收到 `PrivacyState { supported }` 后刷新）。
    session_privacy_supported: bool,
    /// 当前会话是否已完成首次持久化防窥偏好自动补发（重连/结束/新会话复位）。
    initial_session_prefs_applied: bool,
    /// 自定义屏保图片后台压缩序号（防乱序/关窗后旧回调回写）。
    privacy_image_op_seq: u64,
    /// 当前会话远程解锁卡片是否已按持久化偏好初始化过「解锁后开启防窥」默认勾选。
    unlock_privacy_default_init: bool,
    /// 当前会话被控端静音状态。
    session_host_muted: bool,
    /// 退出远控时是否自动恢复被控端声音设置。
    session_host_restore_audio: bool,
    /// 当前会话剪贴板双向同步开关状态。
    session_clipboard_enabled: bool,
    /// 控制中心当前选中的左侧分类（0 显示 / 1 画质 / 2 窗口与声音 / 3 安全 / 4 外设 / 5 工具与更多）。
    ctrl_center_tab: u8,
    /// S2 安全气泡控件编程同步 RAII 抑制标记（在 WinRT 回调同步触发瞬间屏蔽回声，杜绝 mpsc 异步队列残留回声）。
    session_security_ui_suppress: Arc<std::sync::atomic::AtomicBool>,
    /// 系统快捷键例外弹窗内的复选框引用列表。
    session_shortcut_checks: Vec<(String, windows::UI::Xaml::Controls::CheckBox)>,
    /// 被控端最近一次推来的光标形状状态（「智能跟踪」用；旧版被控端不推，为 `None`）。
    remote_cursor: Option<sess::RemoteCursor>,
    /// M3.7 自动重连：待触发的 tick / 目标设备 / 已尝试次数。
    pending_reconnect_tick: Option<u64>,
    reconnect_target: Option<String>,
    reconnect_attempts: u32,
    /// 当前是否正处于 8 阶常规自动重连的在途拨号阶段（用于区分瞬态重连失败 vs 人工连接失败）。
    auto_reconnect_in_flight: bool,
    /// `SessionSwitching` 专用 8 次 25 秒全路径自动重连上下文（不消耗 `reconnect_attempts`）。
    session_switch_reconnect: Option<crate::biz::reconnect::SessionSwitchReconnect>,
    /// 用户主动断开 → 不自动重连。
    manual_disconnect: bool,
    /// 这次会话是被别的设备接管（顶掉）的：不自动重连，重连按钮改成「重新接管」。
    session_preempted: bool,
    /// M3.6 独立会话窗口宿主。
    session_host: Option<crate::ui::session_window::SessionWindow>,
    /// 全屏独立顶层 HWND 沉浸窗口（绕过 XAML 合成层以触发 Independent Flip）。
    immersive_window: Option<crate::ui::immersive_window::ImmersiveWindow>,
    /// 已停用输入与隐藏、正等待渲染端确认释放最后交换链引用的退役独立全屏窗口（§5.4）。
    retiring_immersive: Option<session_geometry::immersive::RetiringImmersive>,
    /// 独立全屏两阶段退役与异步退出协调器。
    immersive_coord: session_geometry::immersive::ImmersiveCoordinator,
    /// 会话窗口面板的原始交换链 COM 指针，用于退出沉浸全屏时切回。
    session_panel_raw: Option<usize>,
    /// UI 线程持有的当前桌面会话受管表面句柄（用于重绑 `SetSwapChain` 与读取已提交几何）。
    ui_panel_surface: Option<crate::media::graphics::UiPanelSurfaceHandle>,
    /// 会话舞台尺寸/DPI 单一同步控制器与单调重试调度器。
    stage_sync: session_geometry::sync::StageSyncController,
    /// 会话面板布局失效事件令牌（销毁会话窗口时撤销）。
    panel_layout_subs: Option<session_geometry::sync::PanelLayoutSubscriptions>,
    /// 会话面板指针/焦点事件令牌（销毁会话窗口时撤销）。
    panel_pointer_subs: Option<session_pointer::PanelPointerSubscriptions>,
    /// 面板事件回调与 App 共享的 UI 线程输入上下文与捕获账本。
    pointer_bridge: session_pointer::SessionPointerBridge,
    /// 消费端已转发鼠标按压账本与代次过滤器。
    consumer_pointer: session_pointer::ConsumerInputLedger,
    /// 单应用无缝窗口模式控制器（状态缓存、独立原生多窗口、多流解码渲染）。
    window_mode: window_mode::WindowModeController,
    /// 会话窗口是否处于全屏（Esc 退出用）。
    fullscreen: bool,
    /// 全屏退出悬浮按钮当前是否可见。
    fullscreen_exit_visible: bool,
    /// 全屏退出悬浮按钮自动隐藏的到期 tick。
    fullscreen_exit_hide_until: Option<u64>,
    /// 状态条上一次同步时的（是否最大化，是否全屏）：变了才去改图标和可用状态。
    session_window_state: (bool, bool),
    /// M4 工具面板状态。
    tool_panel_visible: bool,
    tool_tab: u8,
    /// 对端通告的工具权限（文件互传 / 终端 / 端口映射）；会话刚建、还没收到通告时按全开。
    tool_perms: rc_session::proto::ToolPermissions,
    /// 通道被拒时对端给的说法（文件 / 端口映射），比通用原因更具体；权限恢复时清掉。
    tool_denied_notes: [Option<String>; 2],
    terminal: crate::biz::terminal::Terminal,
    terminal_view: pages::terminal_view::TerminalView,
    terminal_blink: crate::biz::terminal::Blink,
    /// 输入框（终端的键盘焦点）是否持有焦点：没有就不画光标。
    terminal_focused: bool,
    /// 输入法正在组合输入：期间输入框里的字是拼到一半的，不能发走。
    terminal_composing: bool,
    /// 对方是否允许本会话使用终端（被控端通告；旧版本对端默认允许）。
    terminal_allowed: bool,
    /// W3 独立远程终端窗口的聚合状态（会话管理器、输入队列、锁屏门禁、字体管理与窗口宿主）。
    term: pages::terminal::TerminalUiState,
    terminal_dirty: bool,
    /// 画面尺寸停稳后要把新行列数告诉远端的 tick。
    terminal_resize_due: Option<u64>,
    /// 设备搜索框的内容（小写），空 = 不过滤。
    device_filter: String,
    /// 标题栏、弹窗、轻提示这一层「外壳」的状态。
    chrome: pages::chrome::Chrome,
    /// 客户端安全锁定（当前登录的账号）。
    client_lock: pages::client_lock::ClientLock,
    /// 工具面板各 tab 的宽度（逻辑像素）；拖分隔条时改。
    tool_widths: [f64; 3],
    /// 分隔条拖动中：按下时的面板宽度。
    tool_splitter_drag: Option<f64>,
    /// 调试：`--demo-terminal` 的演示状态（仅调试构建）。
    #[cfg(debug_assertions)]
    terminal_demo: Option<crate::biz::terminal_demo::Demo>,
    transfers: Vec<rc_tools::file_transfer::TransferItem>,
    transfers_dirty: bool,
    /// 文件冲突与启动调用的乱序对账状态机（纯逻辑在 `biz::file_transfer`）。
    conflict_intake: crate::biz::file_transfer::ConflictIntake,
    /// 待确认的同名冲突队列（弹窗逐个处理；「对其余应用」整批出队）。
    conflict_queue: Vec<crate::biz::file_transfer::FileConflict>,
    /// 已跳过 / 已重试的原失败占位记录：传输队列不再显示。
    transfer_suppressed: std::collections::HashSet<u64>,
    /// 传输队列的行元素缓存（id → 根）：进度高频更新走原地增量，不整表重建。
    transfer_row_cache: Vec<(u64, FrameworkElement)>,
    /// 远端目录浏览面板状态（含路径、条目、删除确认与输入浮层模式）。
    file_browser: pages::tools_files::RemoteFileBrowserState,
    portmaps: Vec<rc_tools::portmap::PortMapRuleSnapshot>,
    /// 已完成持久化端口映射自动恢复的会话代次（防同会话重复恢复风暴）。
    portmaps_restored_session_gen: Option<u64>,
    /// M5 被控端运行时。
    host_rt: rc_appcore::host::HostRuntime,
    /// 「允许文件互传」开关的期望值：启动被控服务时生效，运行中可热切换。
    allow_file_transfer: bool,
    /// 在途审批代次（None = 无弹窗）。
    approval_generation: Option<u64>,
    /// 被控会话起始 tick（Banner 计时）。
    host_session_start_tick: u64,
    /// 重命名浮层目标设备。
    rename_target: Option<String>,
    peer_watch_only: bool,
    held_keys: held_input::DesktopHeldInputState,
    pressed_buttons: Vec<u8>,
    os_screen_locked: bool,
    /// 记录最近一次进入 `os_screen_locked = true` 的单调时刻（100ms 宽限窗 > 50ms 安全桌面缓存，防止锁屏瞬间被陈旧缓存误自愈）。
    os_screen_locked_at: Option<std::time::Instant>,
    swallow_escape_keyup: bool,
    /// 门禁 1 高级端口展开态。
    gate_adv_open: bool,
    /// 门禁 2 当前处于注册选项卡。
    gate_register_mode: bool,
    /// 当前服务器是否开放自助注册。
    gate_allow_registration: bool,
    /// 门禁 1 最近一次连通性预检结果（供确认保存时校验 CA 指纹）。
    gate_last_probe: Option<crate::biz::settings::ProbePreview>,
    /// 设置页「网络」面板最近一次新服务器预检结果（需用户核对 CA 指纹后二次点击确认保存）。
    network_last_probe: Option<crate::biz::settings::ProbePreview>,
    /// 独立模式被控服务启动单调代次（防登出/重触发后晚到旧句柄倒灌）。
    host_start_gen: u64,
    /// 独立模式当前在途被控服务启动的取消标志（登出/退出立即打断 9901 绑定重试）。
    host_start_cancel: Option<Arc<AtomicBool>>,
    /// 独立模式信令快照单调修订号追踪（按 generation 分域防旧快照倒退）。
    standalone_signal_gen: u64,
    standalone_signal_revision: u64,
    standalone_signal_status_seen: bool,
    /// 侧栏「我的设备」分组是否展开。
    sidebar_devices_expanded: bool,
    /// 侧栏「远程协助」分组是否展开。
    sidebar_assist_expanded: bool,
    /// 侧栏当前高亮的设备 ID（为空表示选在全部设备或其他页面）。
    sidebar_selected_device: Option<String>,
    /// 全局被控横幅详情抽屉是否展开。
    host_banner_expanded: bool,
    /// 断开远控请求在途，按钮暂时置为不可点击。
    host_banner_disconnect_busy: bool,
    /// 断开请求 1.5 秒兜底复原 tick。
    controller_fallback_tick: Option<u64>,
    /// 全局被控抽屉内的会话时长文本框引用（用于每秒就地刷新）。
    host_banner_timers: Vec<(u64, String, windows::UI::Xaml::Controls::TextBlock)>,
    /// P1 当前聚焦的控制目标设备 ID。
    p1_device_id: Option<String>,
    /// P1 被控折叠面板是否展开。
    p1_banner_expanded: bool,
    /// P1 断开控制端请求在途标志。
    p1_disconnect_busy: bool,
    /// P1 当前已解码展示的壁纸缓存键，避免每拍重复解码。
    p1_wallpaper_key: Option<(String, String)>,
    /// 正在发送 WoL 请求的设备集合。
    wol_inflight: std::collections::HashSet<String>,
    /// P3 电脑分组展开状态。
    p3_desktop_expanded: bool,
    /// P3 手机平板分组展开状态。
    p3_mobile_expanded: bool,
    /// 「设备信息」弹窗当前关联的设备 ID。
    device_info_target: Option<String>,
    /// 「移除设备」二次确认弹窗目标设备 ID。
    remove_target: Option<String>,
    /// O1 「更多工具」弹窗目标设备 ID。
    more_tools_target: Option<String>,
    /// 建连完成后的待打开目标 UI（桌面 / 侧栏工具 Tab / 独立无头终端窗）。
    pending_launch_target: Option<actions::LaunchUiTarget>,
    /// 登录首屏列表未命中远端计算机时，全量列表到位后再补一次 P1 落点判定。
    pending_auto_p1_route: bool,
    /// 断开控制端请求本地递增序号，防止后台乱序回调覆写状态。
    host_banner_disconnect_seq: u64,
    /// 更换设备 ID 前的被控开关状态，刷新完成后自动恢复。
    assist_refresh_restore_host: bool,
    /// 当前是否运行在用户态代理模式（信令与被控由常驻 `rc-host-agent` 持有，托盘开/关 GUI 0 重连）。
    proxy_mode: bool,
    /// 后台代理精简状态镜像（代理模式下唯一状态源）。
    proxy_view: crate::biz::agent_proxy::AgentProxyView,
    /// 主控端远程更新被控端会话状态机。
    remote_update: pages::remote_update::RemoteUpdateState,
    /// 代理模式 500ms 后台同步线程句柄。
    agent_sync: Option<crate::biz::agent_proxy::AgentSyncHandle>,
    /// 后台代理同步线程单调代次（停机/重登递增，丢弃已入队旧同步消息）。
    agent_sync_gen: u64,
    /// 两阶段停服交还期间共享暂停开关（暂停 `AgentSyncHandle` 与 `DaemonAuthWatcher`）。
    handoff_paused: Arc<std::sync::atomic::AtomicBool>,
    /// 守护服务当前已知运行态（用于过滤 `AutoStartToggle` 程序回填触发的 `Toggled` 回声，防 UAC 循环）。
    autostart_running: bool,
    /// 后台守护状态探测单调代次（防旧探测晚到覆盖登录/切换后的最新状态）。
    autostart_probe_gen: u64,
    /// 后台虚拟显示器驱动状态探测单调代次（防旧探测乱序覆盖最新状态）。
    vdd_probe_gen: std::cell::Cell<u64>,
    /// 后台虚拟显示器驱动状态探测在途标记（防连续点击「重新检测」或反复切页引发线程风暴）。
    vdd_probe_in_flight: std::cell::Cell<bool>,
    /// 最近一次探测到的虚拟显示器驱动状态快照（驱动按钮显隐与卸载入口判定）。
    vdd_last_status: Option<rc_vdd_win::types::VddStatusSnapshot>,
    /// 虚拟显示器驱动下载/安装/卸载单飞状态机（13 项关窗守卫之一）。
    vdd_op_state: pages::settings_page::VddOpState,
    /// 虚拟显示器驱动安装/卸载操作单调代次（淘汰过期后台事件）。
    vdd_op_gen: u64,
    /// 当前确认弹窗待执行的驱动操作类型（安装或卸载；关弹窗或切弹窗必清空）。
    vdd_confirm_mode: Option<actions::VddOpKind>,
    /// 当前登录用户是否处于守护服务单点纳管态（由后台线程更新，供 UI 线程零阻塞读取）。
    daemon_managed_cached: bool,
    /// 当前已知的最新守护认证代次（用于屏蔽改密瞬间旧连接的自踢线）。
    known_auth_epoch: u64,
    /// 停服交还在途标记（12 项关窗守卫之一）。
    handoff_in_flight: bool,
    /// 修改密码在途标记（12 项关窗守卫之一）。
    password_change_in_flight: bool,
    /// 本机改密成功后的短暂宽限截止 tick（~3s，用于忽略便携模式下改密前旧信令连接晚到的 `password_changed` 自踢线）。
    password_change_grace_until_tick: Option<u64>,
    /// 设备证书续签在途标记（12 项关窗守卫之一）。
    cert_renew_in_flight: bool,
    /// 开启「启动时自动锁定」且本次会话用户已手动解锁（12 项关窗守卫之一：点 × 降级隐藏避免重开重锁）。
    auto_lock_on_start_unlocked_this_session: bool,
    /// 远程电源控制（二次确认 / 倒计时横幅 / 独立模式被控协调器）。
    power_ctrl: pages::power_ctrl::PowerCtrlState,
    /// 走查用的视觉状态预览（仅调试构建，见 `preview.rs`）：命令文件上一次的修改时间。
    #[cfg(debug_assertions)]
    preview_stamp: Option<std::time::SystemTime>,
    #[cfg(debug_assertions)]
    preview_states: Vec<(String, bool, Option<bool>)>,
    #[cfg(debug_assertions)]
    preview_rows: Vec<usize>,
}

/// 给 XAML 调用的错误补上「在哪个元素上做了什么」。
///
/// 这些接口的错误常常只有一句误导性的系统文案（例如把成功当成失败的
/// 「操作成功完成。」）；没有上下文时，界面流程中断了也看不出断在哪里。
pub(crate) trait WithContext<T> {
    /// 失败时把 `what()` 拼在原始错误前面（保留原始错误码）。
    fn ctx(self, what: impl FnOnce() -> String) -> Self;
}

impl<T> WithContext<T> for windows::core::Result<T> {
    fn ctx(self, what: impl FnOnce() -> String) -> Self {
        self.map_err(|err| {
            let what = what();
            // 错误码为 S_OK 的「假错误」带不上自定义说明（Display 只按错误码取系统文案），
            // 所以这里另外写一行运行日志，保证看得出是哪一步。
            tracing::warn!(
                "[ui] {what} 失败：{err}（code {:#010X}）",
                err.code().0 as u32
            );
            windows::core::Error::new(err.code(), format!("{what}：{err}").into())
        })
    }
}

pub(crate) mod actions;
pub(crate) mod held_input;
mod motion;
#[cfg(test)]
mod names_test;
mod pages;
#[cfg(debug_assertions)]
mod preview;
mod session_geometry;
pub(crate) mod session_pointer;
#[cfg(test)]
mod types_test;
mod window_mode;

use actions::SessionKeyEvent;
pub(crate) use actions::{Action, Event, Events, Page};

use rc_appcore::signal_runtime::SignalRuntime;

use crate::biz::{
    auth::{self, AuthRuntime},
    history::{self, TargetHistory},
    local_prefs,
    session::{self as sess, SessionView},
};
use crate::ui::{shell, Shell, DESIGN_HEIGHT, DESIGN_WIDTH};

impl App {
    pub fn new(
        shell: &Shell,
        proxy_mode: bool,
        startup_daemon_managed: bool,
    ) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        install_styles()?;
        let root: FrameworkElement =
            XamlReader::Load(include_str!("../ui/assets/view.xaml"))?.cast()?;
        // 最外层容器：底色与侧栏相同。小屏上内容等比缩小时，缩出来的地方露出的是它
        let canvas = {
            use windows::UI::Xaml::Controls::Panel;
            use windows::UI::Xaml::Media::SolidColorBrush;
            let grid = windows::UI::Xaml::Controls::Grid::new()?;
            let brush = SolidColorBrush::new()?;
            brush.SetColor(windows::UI::Color {
                A: 255,
                R: 0xF0,
                G: 0xF4,
                B: 0xF8,
            })?;
            // 0.37 投影不把基类方法挂到派生类型上：底色、子元素集合都在 Panel 上
            let panel: Panel = grid.clone().cast()?;
            panel.SetBackground(&brush)?;
            let root_element: UIElement = root.clone().cast()?;
            panel.Children()?.Append(&root_element)?;
            grid
        };
        let (tx, inbox) = mpsc::channel();
        let notifier = shell.notifier();
        let handoff_paused = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let auth = AuthRuntime::new(proxy_mode, Arc::clone(&handoff_paused))
            .map_err(std::io::Error::other)?;
        let runtime = Arc::new(SignalRuntime::new(auth.manager()));
        let prefs_path = app_prefs::default_prefs_path();
        let prefs = app_prefs::load_from_path(&prefs_path);
        // 已保存的出站代理与帧级对账调试日志必须先于登录 / 信令 / 会话生效
        rc_client_core::proxy::set_global_proxy_config(prefs.proxy.clone());
        rc_client_core::debug_log::set_debug_log_enabled(prefs.debug_log_enabled);
        // 系统网络变化监听：切网后信令快重连、活跃会话快速复探（macOS v0.2.26 对齐）
        let events_for_net = Events {
            tx: tx.clone(),
            notifier,
        };
        let net_monitor = rc_win32core::net_monitor::NetworkChangeMonitor::spawn(move || {
            events_for_net.send(Event::NetworkChanged);
        })
        .ok();
        let allow_file_transfer = prefs.allow_assist_file_transfer;
        let session_privacy_mode = "off".to_string();
        let session_privacy_preset =
            sess::normalize_privacy_preset(&prefs.privacy_preset).to_string();
        let session_privacy_draft_preset = session_privacy_preset.clone();
        let session_host_muted = false;
        let session_host_restore_audio = prefs.host_restore_audio_on_exit;
        let local_prefs = local_prefs::LocalPrefs::load_from(&local_prefs::LocalPrefs::path());
        let history_store = TargetHistory::load_from(&history::default_history_path());
        let stage_sync = session_geometry::sync::StageSyncController::new();
        let pointer_bridge = session_pointer::SessionPointerBridge::new(
            stage_sync.layout_dirty(),
            stage_sync.invalidation_seq(),
        );
        let mut app = Self {
            canvas,
            root,
            hwnd: shell.hwnd(),
            last_dpi: unsafe { GetDpiForWindow(shell.hwnd()) },
            fit: 1.0,
            events: Events { tx, notifier },
            net_monitor,
            net_debounce: rc_appcore::net_debounce::NetworkDebounce::new(),
            inbox,
            auth,
            runtime,
            history: Mutex::new(history_store),
            prefs: Mutex::new(prefs),
            busy: false,
            logged_in: false,
            devices_refreshing: false,
            devices_refreshed_tick: None,
            signal_online: false,
            signal_device_id: None,
            page: Page::Devices,
            devices: Vec::new(),
            online_override: std::collections::HashMap::new(),
            standalone_events_seq: 0,
            standalone_deltas: std::collections::VecDeque::new(),
            devices_refresh_gen: 0,
            last_applied_devices_gen: 0,
            controlled: std::collections::HashMap::new(),
            takeover_target: None,
            takeover_watch_only: None,
            lan_codes: Vec::new(),
            history_tab_fav: false,
            tick: 0,
            session: None,
            session_view: SessionView::Idle,
            session_hud: None,
            session_net_diag: None,
            host_screen_hint: sess::HostScreenHintTracker::default(),
            host_unlock_caps: None,
            desktop_unlock_in_flight: false,
            device_cred: crate::biz::device_cred_worker::DeviceCredWorker::spawn_default(),
            auto_unlock: pages::desktop_auto_unlock::DesktopAutoUnlockUiState::default(),
            host_verify_mode: None,
            quality: sess::QualityState::default(),
            quality_fps_options: Vec::new(),
            connect_attempt_id: 0,
            connect_cancel_flag: None,
            last_connect_target: None,
            last_connect_tools_only: false,
            keep_awake_guard: None,
            keep_awake_until: None,
            session_toast_until: None,
            session_started_tick: 0,
            session_ended_busy_controlled: false,
            session_seen_connected: false,
            session_adaptive_notice_key: String::new(),
            session_codec_feedback_key: String::new(),
            session_privacy_mode,
            session_privacy_preset,
            session_privacy_draft_preset,
            session_privacy_supported: true,
            initial_session_prefs_applied: false,
            privacy_image_op_seq: 0,
            unlock_privacy_default_init: false,
            session_host_muted,
            session_host_restore_audio,
            session_clipboard_enabled: true,
            ctrl_center_tab: 1,
            session_security_ui_suppress: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            session_shortcut_checks: Vec::new(),
            remote_cursor: None,
            pending_reconnect_tick: None,
            reconnect_target: None,
            reconnect_attempts: 0,
            auto_reconnect_in_flight: false,
            session_switch_reconnect: None,
            manual_disconnect: false,
            session_preempted: false,
            session_host: None,
            immersive_window: None,
            retiring_immersive: None,
            immersive_coord: session_geometry::immersive::ImmersiveCoordinator::default(),
            session_panel_raw: None,
            ui_panel_surface: None,
            stage_sync,
            panel_layout_subs: None,
            panel_pointer_subs: None,
            pointer_bridge,
            consumer_pointer: session_pointer::ConsumerInputLedger::default(),
            window_mode: window_mode::WindowModeController::new(),
            fullscreen: false,
            fullscreen_exit_visible: false,
            fullscreen_exit_hide_until: None,
            session_window_state: (false, false),
            tool_panel_visible: false,
            tool_tab: 1,
            tool_perms: rc_session::proto::ToolPermissions::default(),
            tool_denied_notes: [None, None],
            terminal: crate::biz::terminal::Terminal::new(
                pages::tools::FALLBACK_COLS,
                pages::tools::FALLBACK_ROWS,
            ),
            terminal_view: pages::terminal_view::TerminalView::default(),
            terminal_blink: crate::biz::terminal::Blink::default(),
            terminal_focused: false,
            terminal_composing: false,
            terminal_allowed: true,
            term: pages::terminal::TerminalUiState::default(),
            terminal_dirty: false,
            terminal_resize_due: None,
            device_filter: String::new(),
            chrome: pages::chrome::Chrome {
                local_prefs,
                ..Default::default()
            },
            client_lock: pages::client_lock::ClientLock::default(),
            tool_widths: pages::tools::DEFAULT_TOOL_WIDTHS,
            tool_splitter_drag: None,
            #[cfg(debug_assertions)]
            terminal_demo: None,
            transfers: Vec::new(),
            transfers_dirty: false,
            conflict_intake: crate::biz::file_transfer::ConflictIntake::default(),
            conflict_queue: Vec::new(),
            transfer_suppressed: std::collections::HashSet::new(),
            transfer_row_cache: Vec::new(),
            file_browser: pages::tools_files::RemoteFileBrowserState::default(),
            portmaps: Vec::new(),
            portmaps_restored_session_gen: None,
            host_rt: rc_appcore::host::HostRuntime::new(),
            allow_file_transfer,
            approval_generation: None,
            host_session_start_tick: 0,
            rename_target: None,
            peer_watch_only: false,
            held_keys: held_input::DesktopHeldInputState::default(),
            pressed_buttons: Vec::new(),
            os_screen_locked: false,
            os_screen_locked_at: None,
            swallow_escape_keyup: false,
            gate_adv_open: false,
            gate_register_mode: false,
            gate_allow_registration: true,
            gate_last_probe: None,
            network_last_probe: None,
            host_start_gen: 0,
            host_start_cancel: None,
            standalone_signal_gen: 0,
            standalone_signal_revision: 0,
            standalone_signal_status_seen: false,
            sidebar_devices_expanded: true,
            sidebar_assist_expanded: true,
            sidebar_selected_device: None,
            host_banner_expanded: false,
            host_banner_disconnect_busy: false,
            controller_fallback_tick: None,
            host_banner_timers: Vec::new(),
            p1_device_id: None,
            p1_banner_expanded: false,
            p1_disconnect_busy: false,
            p1_wallpaper_key: None,
            wol_inflight: std::collections::HashSet::new(),
            p3_desktop_expanded: true,
            p3_mobile_expanded: true,
            device_info_target: None,
            remove_target: None,
            more_tools_target: None,
            pending_launch_target: None,
            pending_auto_p1_route: false,
            host_banner_disconnect_seq: 0,
            assist_refresh_restore_host: false,
            proxy_mode,
            proxy_view: crate::biz::agent_proxy::AgentProxyView::default(),
            remote_update: pages::remote_update::RemoteUpdateState::default(),
            agent_sync: None,
            agent_sync_gen: 0,
            handoff_paused,
            autostart_running: false,
            autostart_probe_gen: 0,
            vdd_probe_gen: std::cell::Cell::new(0),
            vdd_probe_in_flight: std::cell::Cell::new(false),
            vdd_last_status: None,
            vdd_op_state: pages::settings_page::VddOpState::Idle,
            vdd_op_gen: 0,
            vdd_confirm_mode: None,
            daemon_managed_cached: startup_daemon_managed,
            known_auth_epoch: 0,
            handoff_in_flight: false,
            password_change_in_flight: false,
            password_change_grace_until_tick: None,
            cert_renew_in_flight: false,
            auto_lock_on_start_unlocked_this_session: false,
            power_ctrl: pages::power_ctrl::PowerCtrlState::default(),
            #[cfg(debug_assertions)]
            preview_stamp: None,
            #[cfg(debug_assertions)]
            preview_states: Vec::new(),
            #[cfg(debug_assertions)]
            preview_rows: Vec::new(),
        };
        tracing::debug!("[App::new] pre-wire");
        app.terminal_view.metrics = pages::terminal_view::measure_metrics();
        app.wire().map_err(|e| {
            tracing::error!("[App::new] wire FAIL: {e}");
            e
        })?;
        tracing::debug!("[App::new] wire OK");
        app.apply_brand();
        // 登录浮层覆盖全窗：标题栏整个收起来（沉浸式）
        let _ = app.set_title_bar_visible(false);
        crate::ui::session_window::set_main_hwnd(shell.hwnd());
        crate::ui::terminal_window::set_main_hwnd(shell.hwnd());
        crate::ui::shell::register_wts_bridge(app.sender(), app.pointer_bridge.clone());
        crate::ui::shortcut_hook::attach_events(app.sender());
        app.sync_shortcut_policy_from_prefs();
        window_mode::set_main_hwnd_for_remote_windows(shell.hwnd().0);
        app.spawn_autostart_probe();
        // 启动时触发一次后台静默更新检查（后续由回前台与定时 tick 按 10 分钟 TTL 复查）。
        app.maybe_silent_update_check();
        {
            let events = Mutex::new(app.sender());
            rc_appcore::updater::register_pre_restart_hook(Arc::new(move || {
                if let Ok(tx) = events.lock() {
                    tx.send(Event::PrepareRemoteUpdateRestart);
                }
            }));
        }
        app.update_caption()?;
        app.apply_scale()?;
        if !app.auth.server_config().is_configured() {
            // 门禁 1：首次启动未锚定服务器时强制停留在服务器连接页
            app.open_gate_server_view(false)?;
        } else if app.auth.has_saved_session(startup_daemon_managed) {
            app.set_busy(true)?;
            // 恢复登录要等网络：这段时间显示「正在启动」，不露登录表单（以前每次启动都先闪一下表单）。
            // 必须赶在下面 set_content 之前切，窗口一出来看到的就是启动视图
            app.set_visible("StartupView", true)?;
            app.set_visible("LoginView", false)?;
            app.play_named("StartupSpinnerPulse");
            let manager = app.auth.manager();
            let server_path = app.auth.server_path();
            let events = app.events.clone();
            thread::spawn(move || {
                events.send(Event::RestoreFinished(auth::restore_session(
                    &manager,
                    &server_path,
                    proxy_mode,
                )));
            });
        } else {
            app.show_login_form("")?;
            app.refresh_auth_config_async();
        }
        tracing::debug!("[App::new] pre-set_content");
        let canvas_root: FrameworkElement = app.canvas.clone().cast()?;
        shell.set_content(&canvas_root, &app.root).map_err(|e| {
            tracing::error!("[App::new] set_content FAIL: {e}");
            e
        })?;
        // 启动伊始即同步 12 项关窗守卫（覆盖启动恢复 busy 窗口）
        app.sync_close_ui_only_guard();
        tracing::debug!("[App::new] set_content OK");
        Ok(app)
    }

    fn sender(&self) -> Events {
        self.events.clone()
    }

    /// 界面框架的未处理异常：不接的话进程直接退出、什么都留不下（没有 panic、没有错误日志，
    /// 只在系统事件日志里留一条 `0xc000027b`）。这里只把原因写到 stderr，不改变它的结果；
    /// 调试构建里设 `RC_XAML_HANDLE=1` 可以把它拦下来，让进程接着跑好继续排查。
    fn hook_unhandled_xaml(&self) {
        use windows::UI::Xaml::{UnhandledExceptionEventArgs, UnhandledExceptionEventHandler};
        let Ok(app) = Application::Current() else {
            return;
        };
        let swallow = cfg!(debug_assertions)
            && std::env::var_os("RC_XAML_HANDLE").is_some_and(|v| !v.is_empty());
        let hooked = app.UnhandledException(UnhandledExceptionEventHandler::new(
            move |_, e: &Option<UnhandledExceptionEventArgs>| {
                let Some(e) = e else { return Ok(()) };
                let message = e.Message().map(|m| m.to_string()).unwrap_or_default();
                tracing::error!(
                    "[ui] 界面框架未处理异常：{message}（HRESULT {:08X}）",
                    e.Exception().unwrap_or(windows::core::HRESULT(0)).0 as u32
                );
                if swallow {
                    e.SetHandled(true)?;
                }
                Ok(())
            },
        ));
        if let Err(err) = hooked {
            tracing::warn!("[ui] 未处理异常钩子没挂上：{err}");
        }
    }

    fn wire(&mut self) -> Result<()> {
        self.hook_unhandled_xaml();
        // 导航
        for (name, page) in [
            ("NavDevices", Page::Devices),
            ("NavAssist", Page::Assist),
            ("NavFavorites", Page::Favorites),
        ] {
            let sender = self.sender();
            // 0.37 投影下继承成员经 ButtonBase 接口访问。
            let button: ButtonBase = self.find(name)?;
            button.Click(RoutedEventHandler::new(move |_, _| {
                sender.send(Event::Click(Action::Nav(page)));
                Ok(())
            }))?;
        }
        self.click("SidebarDevicesToggle", Action::SidebarGroupToggle(false))?;
        self.click("SidebarAssistToggle", Action::SidebarGroupToggle(true))?;
        self.click("BannerExpand", Action::BannerExpandToggle)?;
        // 门禁与登录流
        self.click("SignIn", Action::Login)?;
        self.click("ServerLink", Action::OpenServerSettings)?;
        self.click("SaveServer", Action::SaveServer)?;
        self.click("GateProbeBtn", Action::GateProbe)?;
        self.click("GateAdvToggle", Action::GateAdvToggle)?;
        self.click("GateTabLogin", Action::GateAuthTab(false))?;
        self.click("GateTabRegister", Action::GateAuthTab(true))?;
        self.click("RegSubmit", Action::GateRegister)?;
        self.click("GateCpSubmitBtn", Action::GateForcePasswordSubmit)?;
        self.click("GateCpLogoutBtn", Action::GateForcePasswordLogout)?;
        self.key_enter("Password", Action::Login)?;
        self.key_enter("RegConfirm", Action::GateRegister)?;
        self.key_enter("GateCpConfirm", Action::GateForcePasswordSubmit)?;
        self.key_enter("Origin", Action::SaveServer)?;
        self.key_enter("GateApiPort", Action::SaveServer)?;
        self.key_enter("SignalPort", Action::SaveServer)?;
        self.key_enter("RelayPort", Action::SaveServer)?;
        for input_name in ["Origin", "GateApiPort", "SignalPort", "RelayPort"] {
            let sender = self.sender();
            let box_: TextBox = self.find(input_name)?;
            box_.TextChanged(windows::UI::Xaml::Controls::TextChangedEventHandler::new(
                move |_, _| {
                    sender.send(Event::Click(Action::GateInputChanged));
                    Ok(())
                },
            ))?;
        }
        // 主壳与标题栏
        self.click("LogoutButton", Action::Logout)?;
        self.click("RefreshDevices", Action::RefreshDevices)?;
        // ⋯ 的下拉菜单由 XAML Flyout 自动弹出；Click 空转（保住 names_test
        // 的「控件必须有代码引用」）。
        self.click("P1TitleMore", Action::P1TitleMenu)?;
        // P1 单设备控制页
        self.click("P1BannerToggle", Action::P1BannerToggle)?;
        self.click("P1BannerDisconnectAll", Action::P1DisconnectAll)?;
        self.click("P1EnterDesktopBtn", Action::P1EnterDesktop)?;
        self.click("P1FocusSessionBtn", Action::FocusSessionWindow)?;
        self.click("P1WolBtn", Action::P1WolWake)?;
        // 槽位是通用的：内容由「更多工具」排序的前四名填充（见 Toolbar::sync）
        self.click("P1ToolSlot0", Action::P1ToolbarSlot(0))?;
        self.click("P1ToolSlot1", Action::P1ToolbarSlot(1))?;
        self.click("P1ToolSlot2", Action::P1ToolbarSlot(2))?;
        self.click("P1ToolSlot3", Action::P1ToolbarSlot(3))?;
        self.click("P1ToolMore", Action::OpenMoreTools)?;
        // P3 全部设备分组折叠
        self.click("P3DesktopToggle", Action::P3GroupToggle(false))?;
        self.click("P3MobileToggle", Action::P3GroupToggle(true))?;
        // 开始协助
        self.click("CopyIdButton", Action::CopyId)?;
        // 协助页上刷新临时验证码（与设置页的按钮是同一件事）
        self.click("AssistRotateCode", Action::HostRotateCode)?;
        self.click("AssistRefreshIdBtn", Action::AssistRefreshId)?;
        self.click("P2BarFilesBtn", Action::P2SessionTool(1))?;
        self.click("P2BarTerminalBtn", Action::P2SessionTool(0))?;
        self.click("P2BarPortmapBtn", Action::P2SessionTool(2))?;
        self.click("P2BarFocusBtn", Action::FocusSessionWindow)?;
        self.click("P2BarDisconnectBtn", Action::SessionDisconnect)?;
        self.click("ConnectPeerButton", Action::ConnectSubmit)?;
        self.click("PeerAdvancedButton", Action::AdvancedToggle)?;
        self.click("HistoryTabRecent", Action::HistoryTabFav(false))?;
        self.click("HistoryTabFav", Action::HistoryTabFav(true))?;
        {
            let sender = self.sender();
            let toggle: ToggleSwitch = self.root.FindName("AssistToggle")?.cast()?;
            let toggle_ref = toggle.clone();
            toggle.Toggled(RoutedEventHandler::new(move |_, _| {
                let on = toggle_ref.IsOn().unwrap_or(false);
                sender.send(Event::Click(Action::AssistToggled(on)));
                Ok(())
            }))?;
        }
        {
            // 输入框：仅接受 9 位设备码；回车统一提交连接。
            let sender = self.sender();
            let box_: TextBox = self.root.FindName("PeerCodeBox")?.cast()?;
            let connect: Control = self.root.FindName("ConnectPeerButton")?.cast()?;
            let connect_ref = connect.clone();
            let box_for_changed = box_.clone();
            box_.TextChanged(windows::UI::Xaml::Controls::TextChangedEventHandler::new(
                move |_, _| {
                    let text = box_for_changed.Text().unwrap_or_default().to_string();
                    let valid = matches!(
                        rc_client_core::model::parse_connect_input(&text),
                        Ok(rc_client_core::model::ConnectTarget::DeviceId(_))
                    );
                    let _ = connect_ref.SetIsEnabled(valid);
                    Ok(())
                },
            ))?;
            let box_for_key = box_.clone();
            let box_element: UIElement = box_.cast()?;
            box_element.KeyDown(KeyEventHandler::new(move |_, args| {
                if let Some(args) = args {
                    if args.Key()? == VirtualKey::Enter {
                        let text = box_for_key.Text().unwrap_or_default().to_string();
                        if !text.trim().is_empty() {
                            args.SetHandled(true)?;
                            let sender = sender.clone();
                            sender.send(Event::Click(Action::ConnectSubmit));
                        }
                    }
                }
                Ok(())
            }))?;
        }
        {
            // 设备搜索框：边打边过滤
            let box_: TextBox = self.find("DeviceSearch")?;
            let sender = self.sender();
            let watched = box_.clone();
            box_.TextChanged(windows::UI::Xaml::Controls::TextChangedEventHandler::new(
                move |_, _| {
                    let text = watched.Text().unwrap_or_default().to_string();
                    sender.send(Event::Click(Action::DeviceSearch(text)));
                    Ok(())
                },
            ))?;
        }
        // 设置
        self.settings_tab("TabGeneral", 0)?;
        self.settings_tab("TabSecurity", 1)?;
        self.settings_tab("TabNetwork", 2)?;
        self.combo_changed_suppressed(
            "QualityBox",
            Action::QualityChanged,
            std::sync::Arc::clone(&self.chrome.quality_combo_suppress),
        )?;
        // 设置：日志（开关 / 帧级调试日志 / 级别 / 保留时间 / 打开目录 / 导出 / 清空）
        self.switch_toggled("LogToggle", Action::LogToggled(true))?;
        self.switch_toggled("DebugLogToggle", Action::DebugLogToggled(true))?;
        self.combo_changed("LogLevelBox", Action::LogLevelChanged)?;
        self.combo_changed("LogRetentionBox", Action::LogRetentionChanged)?;
        self.click("OpenLogDirButton", Action::OpenLogDir)?;
        self.click("ExportLogButton", Action::ExportLog)?;
        self.click("ClearLogButton", Action::ClearLog)?;
        self.switch_toggled("HudToggle", Action::HudToggled(true))?;
        self.switch_toggled_suppressed(
            "RefineToggle",
            Action::RefineToggled(true),
            std::sync::Arc::clone(&self.chrome.refine_toggle_suppress),
        )?;
        self.switch_toggled("LockOnExitToggle", Action::LockOnExitToggled(true))?;
        self.switch_toggled("HostSwitch", Action::HostToggle(true))?;
        self.switch_toggled("AutoStartToggle", Action::AutoStartToggled(true))?;
        self.switch_toggled("WolToggle", Action::WolToggled(true))?;
        self.switch_toggled("RemotePowerToggle", Action::RemotePowerToggled(true))?;
        self.switch_toggled(
            "RemotePowerConfirmToggle",
            Action::RemotePowerConfirmToggled(true),
        )?;
        self.switch_toggled("FileTransferToggle", Action::FileTransferToggled(true))?;
        self.click("HostVerifySaveButton", Action::HostVerifySave)?;
        self.click("HostRotateCodeButton", Action::HostRotateCode)?;
        self.click("CertRenewButton", Action::CertRenew)?;
        self.click(
            "ClearAllDevicePasswordsBtn",
            Action::ClearAllDevicePasswords,
        )?;
        self.combo_changed("HostVerifyMode", Action::HostVerifyModeChanged)?;
        self.click("ProxyApplyButton", Action::ProxyApply)?;
        for (name, action) in [
            ("ProxyModeBox", Action::ProxyModeChanged),
            ("DefaultCodecPrefBox", Action::DefaultCodecPrefChanged),
            ("KeepAwakeBox", Action::KeepAwakeChanged),
            ("CloseWindowBox", Action::CloseWindowPolicyChanged),
            ("DefaultConnModeBox", Action::DefaultConnModeChanged),
        ] {
            self.combo_changed(name, action)?;
        }
        for (name, action) in [
            ("EncodeGpuBox", Action::EncodeGpuChanged),
            ("DecodeGpuBox", Action::DecodeGpuChanged),
        ] {
            self.combo_changed_suppressed(
                name,
                action,
                std::sync::Arc::clone(&self.chrome.gpu_combo_suppress),
            )?;
        }
        self.click("ChooseFileTransferDirBtn", Action::ChooseFileTransferDir)?;
        self.click("ResetFileTransferDirBtn", Action::ResetFileTransferDir)?;
        self.click("VddInstallBtn", Action::VddInstallAsk)?;
        self.click("VddManualDownloadBtn", Action::VddOpenManualDownload)?;
        self.click("VddUninstallBtn", Action::VddUninstallAsk)?;
        self.click("VddCancelBtn", Action::VddCancelDownload)?;
        self.click("VddRefreshBtn", Action::VddRefreshStatus)?;
        self.click("VddConfirmCancelBtn", Action::VddConfirmCancel)?;
        self.click("VddConfirmSubmitBtn", Action::VddConfirmSubmit)?;
        self.click("SettingsQuitAppBtn", Action::QuitApp)?;
        self.switch_toggled("UpnpToggle", Action::UpnpToggled(true))?;
        self.click("UpdateMirrorSaveBtn", Action::UpdateMirrorSave)?;
        self.key_enter("UpdateMirrorUrlBox", Action::UpdateMirrorSave)?;
        self.click("BackToLogin", Action::BackToLogin)?;
        self.click("HostApprove", Action::HostApprove)?;
        self.click("RenamePromptOk", Action::RenamePromptOk)?;
        self.click("RenamePromptCancel", Action::RenamePromptCancel)?;
        self.click("HostReject", Action::HostReject)?;
        self.click("ProbeServer", Action::ProbeServer)?;
        self.key_enter("NetworkOrigin", Action::ProbeServer)?;
        {
            let box_: TextBox = self.find("NetworkOrigin")?;
            let sender = self.sender();
            box_.TextChanged(windows::UI::Xaml::Controls::TextChangedEventHandler::new(
                move |_, _| {
                    sender.send(Event::Click(Action::NetworkOriginEdited));
                    Ok(())
                },
            ))?;
        }
        self.key_enter("NetworkSignalPort", Action::ProbeServer)?;
        self.key_enter("NetworkRelayPort", Action::ProbeServer)?;
        self.click("BannerDisconnect", Action::BannerDisconnect)?;
        self.wire_chrome()?;
        self.wire_motion()
    }

    /// M3.6：会话窗口创建后的专属接线（元素全部位于会话窗口根；
    /// wire() 在 App::new 时执行，彼时会话窗口尚不存在，故独立于此绑定）。
    fn wire_session_window(&mut self) -> Result<()> {
        if self.session_host.is_none() {
            return Err(windows::core::Error::from_win32());
        }
        // 顶部状态条与控制中心接线（元素位于会话窗口根，find() 自动路由）。
        self.click("SessionShieldBtn", Action::SessionShieldToggle)?;
        self.click("SecRemoteUpdateBtn", Action::SessionRemoteUpdateTrigger)?;
        self.click(
            "SecRemoteUpdateCancelBtn",
            Action::SessionRemoteUpdateCancel,
        )?;
        self.click("SecLockNowBtn", Action::SessionLockRemoteNow)?;
        self.click("SecUnlockSubmit", Action::SessionUnlockDesktopSubmit)?;
        self.click(
            "SecUnlockUseSavedBtn",
            Action::SessionUnlockWithSavedPassword,
        )?;
        self.click("StageAutoUnlockCancelBtn", Action::SessionCancelAutoUnlock)?;
        self.click("SessionAddScreenBtn", Action::SessionAddVirtualDisplay)?;
        self.click("SessionWindowModeBtn", Action::SessionWindowModeOpen)?;
        self.click(
            "SessionControlCenterBtn",
            Action::SessionControlCenterToggle,
        )?;
        self.click("CtrlCenterBackdropCloseBtn", Action::SessionPopoversDismiss)?;
        self.click("CtrlCenterQuickFullscreenBtn", Action::SessionFullscreen)?;
        self.click("CtrlCenterQuickDisconnectBtn", Action::SessionDisconnect)?;
        self.click("AppPickerShieldBtn", Action::AppPickerShieldToggle)?;
        self.click("AppPickerRefreshBtn", Action::AppPickerRefresh)?;
        self.click("AppPickerRescueBtn", Action::AppPickerRescueToMain)?;
        self.click("AppPickerCancelDropBtn", Action::AppPickerCancelDrops)?;
        self.switch_toggled("AppPickerAudioToggle", Action::AppPickerAudioToggled(true))?;
        self.click("AppPickerModalClose", Action::AppPickerClose)?;
        self.click("AppPickerCloseBtn", Action::AppPickerClose)?;
        {
            // 显示方案下拉（core v0.2.66：按设备持久化，win#31）
            let sender = self.sender();
            let combo: windows::UI::Xaml::Controls::Primitives::Selector =
                self.find("AppPickerSchemeCombo")?;
            combo.SelectionChanged(
                windows::UI::Xaml::Controls::SelectionChangedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::AppPickerSchemeChanged));
                    Ok(())
                }),
            )?;
        }
        {
            let box_: TextBox = self.find("AppPickerSearchBox")?;
            let sender = self.sender();
            let watched = box_.clone();
            box_.TextChanged(windows::UI::Xaml::Controls::TextChangedEventHandler::new(
                move |_, _| {
                    let text = watched.Text().unwrap_or_default().to_string();
                    sender.send(Event::Click(Action::AppPickerSearch(text)));
                    Ok(())
                },
            ))?;
        }
        self.click("SessionNetBtn", Action::SessionNetToggle)?;
        self.click("SessionDisconnect", Action::SessionDisconnect)?;
        self.click("SessionReconnect", Action::SessionReconnect)?;
        self.click("SessionFullscreen", Action::SessionFullscreen)?;
        self.click("SessionExitFullscreenBtn", Action::SessionFullscreen)?;
        // 远端声音静音（ToggleButton：选中 = 静音；点了之后状态由处理函数读）
        self.click("SessionMute", Action::SessionMuteClicked)?;
        self.sync_mute_button()?;
        // 舞台常驻等待/重连/结束区按钮
        self.click("StageCancelConnectBtn", Action::SessionCancelConnect)?;
        self.click("StageRetryNowBtn", Action::SessionRetryNow)?;
        self.click("StageDisconnectBtn", Action::SessionDisconnect)?;
        self.click("StageUpgradeDesktopBtn", Action::SessionUpgradeToDesktop)?;
        self.click("StageDisconnectToolsBtn", Action::SessionDisconnect)?;
        // S2 安全气泡与网络详情浮层
        self.click("SecBackdropCloseBtn", Action::SessionPopoversDismiss)?;
        self.click("NetBackdropCloseBtn", Action::SessionPopoversDismiss)?;
        self.click("SecPrivacyCustomizeBtn", Action::SessionPrivacyOpenModal)?;
        self.switch_toggled_suppressed(
            "SecHostMuteToggle",
            Action::SessionSecHostMuteToggled(false),
            Arc::clone(&self.session_security_ui_suppress),
        )?;
        self.switch_toggled_suppressed(
            "SecAutoLockToggle",
            Action::SessionSecAutoLockToggled(false),
            Arc::clone(&self.session_security_ui_suppress),
        )?;
        self.combo_changed_suppressed(
            "SecPrivacyCombo",
            Action::SessionSecPrivacyComboChanged,
            Arc::clone(&self.session_security_ui_suppress),
        )?;
        // 隐私屏保配置弹窗与全屏预览层
        self.click("PrivacyModalClose", Action::SessionPrivacyCloseModal)?;
        self.click("PrivacyPickCustomBtn", Action::SessionPrivacyPickCustom)?;
        self.click(
            "PrivacyCustomCardBtn",
            Action::SessionPrivacyCustomCardClick,
        )?;
        self.click("PrivacyPreviewBtn", Action::SessionPrivacyOpenPreview)?;
        self.click("PrivacyCancelBtn", Action::SessionPrivacyCloseModal)?;
        self.click("PrivacyConfirmBtn", Action::SessionPrivacyConfirm)?;
        self.click(
            "PrivacyPreviewBackdropBtn",
            Action::SessionPrivacyClosePreview,
        )?;
        self.click("PrivacyPreviewCloseBtn", Action::SessionPrivacyClosePreview)?;
        // 系统快捷键例外弹窗
        self.click("ShortcutsModalClose", Action::SessionShortcutsCloseModal)?;
        self.click("ShortcutsResetBtn", Action::SessionShortcutsReset)?;
        self.click("ShortcutsCancelBtn", Action::SessionShortcutsCloseModal)?;
        self.click("ShortcutsSaveBtn", Action::SessionShortcutsSave)?;
        // 状态条就是标题栏（窗口没有系统标题栏）：整条可拖、双击最大化；右端是最小化 / 最大化 · 还原 / 关闭
        {
            let root = self
                .session_host
                .as_ref()
                .map(|host| host.root.clone())
                .ok_or_else(windows::core::Error::from_win32)?;
            self.session_host
                .as_ref()
                .ok_or_else(windows::core::Error::from_win32)?
                .bind_title_bar(&root, "SessionDragRegion")?;
        }
        self.click("SessionMinimize", Action::SessionMinimize)?;
        self.click("SessionMaximize", Action::SessionToggleMaximize)?;
        self.click("SessionClose", Action::SessionWindowClose)?;
        self.sync_session_window_buttons()?;
        // M4 工具面板（文件互传 / 端口映射；终端位于独立窗口）
        self.click("ToolToggle", Action::ToolToggle)?;
        for (name, tab) in [("ToolTabFiles", 1u8), ("ToolTabPortmap", 2)] {
            let sender = self.sender();
            let toggle: windows::UI::Xaml::Controls::Primitives::ToggleButton = self.find(name)?;
            let sender_on = sender.clone();
            let tab_on = tab;
            toggle.Checked(windows::UI::Xaml::RoutedEventHandler::new(move |_, _| {
                let sender = sender_on.clone();
                sender.send(Event::Click(Action::ToolTab(tab_on)));
                Ok(())
            }))?;
            let sender_off = sender;
            let tab_off = tab;
            toggle.Unchecked(windows::UI::Xaml::RoutedEventHandler::new(move |_, _| {
                // 点了已经选中的 tab：交给 App 判断要不要把选中态补回来
                sender_off.send(Event::Click(Action::ToolTabUnchecked(tab_off)));
                Ok(())
            }))?;
        }
        self.click("FileMkdirBtn", Action::FileMkdirOpen)?;
        self.click("FileUploadPick", Action::FileUploadPick)?;
        self.click("FileDownloadPick", Action::FileDownloadPick)?;
        self.click("FileDirUpBtn", Action::FileDirUp)?;
        self.click("FileDirRefreshBtn", Action::FileDirRefresh)?;
        self.click("FileDeleteConfirmOk", Action::FileDeleteConfirm)?;
        self.click("FileDeleteConfirmCancel", Action::FileDeleteCancel)?;
        self.click("FileClearFinishedBtn", Action::FileClearFinished)?;
        self.click("PortmapAdd", Action::PortmapAdd)?;
        self.click("PromptOk", Action::PromptOk)?;
        self.click("PromptCancel", Action::PromptCancel)?;
        self.wire_tool_splitter()?;
        // 会话舞台布局失效订阅（SizeChanged + CompositionScaleChanged + Loaded）与指针/焦点接线
        {
            let window_gen = self
                .session_host
                .as_ref()
                .map(|host| host.window_gen())
                .unwrap_or(0);
            self.stage_sync.attach_window(window_gen);
            let panel: SwapChainPanel = self.find("SessionPanel")?;
            let key_host: Control = self.find("SessionKeyHost")?;
            let mut layout_subs = session_geometry::sync::PanelLayoutSubscriptions::subscribe(
                &panel,
                window_gen,
                self.stage_sync.layout_dirty(),
                self.stage_sync.invalidation_seq(),
                self.sender(),
            )?;
            let pointer_subs = match session_pointer::subscribe_panel_pointer(
                &panel,
                &key_host,
                self.sender(),
                self.pointer_bridge.clone(),
            ) {
                Ok(subs) => subs,
                Err(err) => {
                    layout_subs.revoke();
                    return Err(err);
                }
            };
            self.panel_layout_subs = Some(layout_subs);
            self.panel_pointer_subs = Some(pointer_subs);
            crate::ui::session_window::attach_input_bridge(
                self.sender(),
                self.pointer_bridge.clone(),
                window_gen,
            );
            crate::ui::shortcut_hook::set_overlay_open(false);
            self.sync_pointer_context();
        }
        {
            // 键盘：挂在 SessionStage（焦点宿主 `SessionKeyHost` 拿到焦点后才生效）。
            let sender = self.sender();
            let bridge_down = self.pointer_bridge.clone();
            let stage: UIElement = self.find("SessionStage")?;
            let sender_down = sender.clone();
            stage.KeyDown(KeyEventHandler::new(move |_, args| {
                if let Some(args) = args {
                    let key = args.Key()?;
                    let status = args.KeyStatus().ok();
                    let was_key_down = status.as_ref().map(|s| s.WasKeyDown).unwrap_or(false);
                    let raw_scan = status.as_ref().map(|s| s.ScanCode as u16).unwrap_or(0);
                    let is_extended = status.as_ref().map(|s| s.IsExtendedKey).unwrap_or(false);
                    let alt_down = status.as_ref().map(|s| s.IsMenuKeyDown).unwrap_or(false);
                    // 例外放行的纯本地 Alt+F4（不误拦 Ctrl+Alt+F4 / Shift+Alt+F4）：
                    // 不调用 SetHandled(true)，允许窗口按原生系统行为关闭。
                    if key == VirtualKey::F4 && alt_down && held_input::is_alt_f4_local_by_policy()
                    {
                        let (ctrl_down, shift_down) = unsafe {
                            use windows58::Win32::UI::Input::KeyboardAndMouse::{
                                GetKeyState, VK_CONTROL, VK_SHIFT,
                            };
                            (
                                (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0,
                                (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0,
                            )
                        };
                        if !ctrl_down && !shift_down {
                            return Ok(());
                        }
                    }
                    // CapsLock 是跨平台「边沿翻转脉冲」协议（core v0.2.76）：按住时
                    // 系统连发的 KeyDown（WasKeyDown）全部丢弃，被控端按边沿只翻
                    // 一次；其余键的自动重复是想要的（长按出字符），不过滤。
                    if was_key_down && key == VirtualKey::CapitalLock {
                        args.SetHandled(true)?;
                        return Ok(());
                    }
                    args.SetHandled(true)?;
                    let scancode =
                        held_input::normalize_win_scancode(key.0 as u16, raw_scan, is_extended);
                    let target = bridge_down.snapshot().target;
                    let sender = sender_down.clone();
                    sender.send(Event::SessionKey(SessionKeyEvent {
                        key,
                        scancode,
                        was_key_down,
                        pressed: true,
                        from_hook: false,
                        target,
                    }));
                }
                Ok(())
            }))?;
            let sender_up = sender;
            let bridge_up = self.pointer_bridge.clone();
            stage.KeyUp(KeyEventHandler::new(move |_, args| {
                if let Some(args) = args {
                    let key = args.Key()?;
                    let status = args.KeyStatus().ok();
                    let was_key_down = status.as_ref().map(|s| s.WasKeyDown).unwrap_or(false);
                    let raw_scan = status.as_ref().map(|s| s.ScanCode as u16).unwrap_or(0);
                    let is_extended = status.as_ref().map(|s| s.IsExtendedKey).unwrap_or(false);
                    args.SetHandled(true)?;
                    let scancode =
                        held_input::normalize_win_scancode(key.0 as u16, raw_scan, is_extended);
                    let target = bridge_up.snapshot().target;
                    let sender = sender_up.clone();
                    sender.send(Event::SessionKey(SessionKeyEvent {
                        key,
                        scancode,
                        was_key_down,
                        pressed: false,
                        from_hook: false,
                        target,
                    }));
                }
                Ok(())
            }))?;
        }
        Ok(())
    }

    /// 绑定按钮点击。必须走 [`Self::find`]（主窗口 + 会话窗口双根）：会话窗口里的按钮
    /// 不在主窗口的名称作用域里，直接在主窗口根上按名字找会得到「操作成功完成。」假错误。
    fn click(&self, name: &str, action: Action) -> Result<()> {
        let sender = self.sender();
        let button: ButtonBase = self.find(name)?;
        button.Click(RoutedEventHandler::new(move |_, _| {
            sender.send(Event::Click(action.clone()));
            Ok(())
        }))?;
        Ok(())
    }

    fn key_enter(&self, name: &str, action: Action) -> Result<()> {
        let sender = self.sender();
        let element: UIElement = self.find(name)?;
        element.KeyDown(KeyEventHandler::new(move |_, args| {
            if let Some(args) = args {
                if args.Key()? == VirtualKey::Enter {
                    args.SetHandled(true)?;
                    sender.send(Event::Click(action.clone()));
                }
            }
            Ok(())
        }))?;
        Ok(())
    }

    fn switch_toggled(&self, name: &str, action: Action) -> Result<()> {
        let sender = self.sender();
        let toggle: ToggleSwitch = self.find(name)?;
        let toggle_ref = toggle.clone();
        // `Toggled` 事件只带「开关现在开没开」，要按原操作的种类带上这个布尔值再派发。
        // 不是开关类操作就在接线时报错——这里不允许兜底。
        if Action::from_switch(&action, false).is_none() {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_INVALIDARG,
                format!("switch_toggled({name})：传入的 Action 不是开关类操作").into(),
            ));
        }
        toggle.Toggled(RoutedEventHandler::new(move |_, _| {
            let on = toggle_ref.IsOn().unwrap_or(false);
            if let Some(event_action) = Action::from_switch(&action, on) {
                sender.send(Event::Click(event_action));
            }
            Ok(())
        }))?;
        Ok(())
    }

    fn switch_toggled_suppressed(
        &self,
        name: &str,
        action: Action,
        suppress: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<()> {
        let sender = self.sender();
        let toggle: ToggleSwitch = self.find(name)?;
        let toggle_ref = toggle.clone();
        if Action::from_switch(&action, false).is_none() {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_INVALIDARG,
                format!("switch_toggled_suppressed({name})：传入的 Action 不是开关类操作").into(),
            ));
        }
        toggle.Toggled(RoutedEventHandler::new(move |_, _| {
            if !suppress.load(std::sync::atomic::Ordering::Acquire) {
                let on = toggle_ref.IsOn().unwrap_or(false);
                if let Some(event_action) = Action::from_switch(&action, on) {
                    sender.send(Event::Click(event_action));
                }
            }
            Ok(())
        }))?;
        Ok(())
    }

    /// 统一解析新会话/升级桌面时的初始静止画面无损文字锐化状态（`build_connect_params` /
    /// `Event::SessionLaunched` / `upgrade_current_session_to_desktop` 共用同一口径）。
    pub(crate) fn resolve_initial_still_refinement(prefs: &AppPrefs) -> bool {
        if prefs.still_refinement_user_override {
            prefs.still_refinement_enabled
        } else {
            let bitrate_bps = sess::bitrate_preset_to_bps(&prefs.bitrate_preset);
            rc_client_core::app_prefs::default_still_refinement_for_bitrate(bitrate_bps)
        }
    }

    /// 静默回填设置页「静止画面无损文字锐化」开关：值未变直接跳过，变化时以 RAII 抑制标记
    /// 屏蔽同步 `Toggled` 回声，避免快速切码率误置 `user_override` 或在锁屏态误弹解锁窗。
    pub(crate) fn set_refine_toggle_silently(&self, on: bool) -> Result<()> {
        struct Guard<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        if let Some(toggle) = self.find_opt::<ToggleSwitch>("RefineToggle") {
            if toggle.IsOn().ok() == Some(on) {
                return Ok(());
            }
            self.chrome
                .refine_toggle_suppress
                .store(true, std::sync::atomic::Ordering::Release);
            let _guard = Guard(&self.chrome.refine_toggle_suppress);
            toggle.SetIsOn(on)?;
        }
        Ok(())
    }

    /// 静默回填设置页「画质偏好」下拉框：下标未变直接跳过，变化时以 RAII 抑制标记屏蔽同步回声。
    pub(crate) fn set_quality_box_silently(&self, index: i32) -> Result<()> {
        struct Guard<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        if let Some(combo) = self.find_opt::<ComboBox>("QualityBox") {
            let selector: windows::UI::Xaml::Controls::Primitives::Selector = combo.cast()?;
            if selector.SelectedIndex().ok() == Some(index) {
                return Ok(());
            }
            self.chrome
                .quality_combo_suppress
                .store(true, std::sync::atomic::Ordering::Release);
            let _guard = Guard(&self.chrome.quality_combo_suppress);
            selector.SetSelectedIndex(index)?;
        }
        Ok(())
    }

    fn settings_tab(&self, name: &str, index: u8) -> Result<()> {
        let sender = self.sender();
        let tab: ToggleButton = self.find(name)?;
        tab.Checked(RoutedEventHandler::new(move |_, _| {
            sender.send(Event::Click(Action::SettingsTab(index)));
            Ok(())
        }))?;
        let sender = self.sender();
        tab.Unchecked(RoutedEventHandler::new(move |_, _| {
            let _ = sender; // Unchecked 仅用于视觉归一，不触发切换
            Ok(())
        }))?;
        Ok(())
    }

    fn combo_changed(&self, name: &str, action: Action) -> Result<()> {
        let sender = self.sender();
        let selector: windows::UI::Xaml::Controls::Primitives::Selector =
            self.find::<ComboBox>(name)?.cast()?;
        selector.SelectionChanged(
            windows::UI::Xaml::Controls::SelectionChangedEventHandler::new(move |_, _| {
                sender.send(Event::Click(action.clone()));
                Ok(())
            }),
        )?;
        Ok(())
    }

    fn combo_changed_suppressed(
        &self,
        name: &str,
        action: Action,
        suppress: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<()> {
        let sender = self.sender();
        let selector: windows::UI::Xaml::Controls::Primitives::Selector =
            self.find::<ComboBox>(name)?.cast()?;
        selector.SelectionChanged(
            windows::UI::Xaml::Controls::SelectionChangedEventHandler::new(move |_, _| {
                if !suppress.load(std::sync::atomic::Ordering::Acquire) {
                    sender.send(Event::Click(action.clone()));
                }
                Ok(())
            }),
        )?;
        Ok(())
    }

    pub(crate) fn combo_index(&self, name: &str) -> Option<usize> {
        let combo = self.find_opt::<ComboBox>(name)?;
        let selector: windows::UI::Xaml::Controls::Primitives::Selector = combo.cast().ok()?;
        let index = selector.SelectedIndex().ok()?;
        usize::try_from(index).ok()
    }

    pub(crate) fn set_combo_index(&self, name: &str, index: i32) -> Result<()> {
        if let Some(combo) = self.find_opt::<ComboBox>(name) {
            let selector: windows::UI::Xaml::Controls::Primitives::Selector = combo.cast()?;
            selector.SetSelectedIndex(index)?;
        }
        Ok(())
    }

    pub(crate) fn text_of(&self, name: &str) -> String {
        self.find_opt::<TextBox>(name)
            .and_then(|b| b.Text().ok())
            .map(|s| s.to_string())
            .unwrap_or_default()
    }

    pub(crate) fn finish_disconnect_ui(&mut self) -> Result<()> {
        self.host_banner_disconnect_busy = false;
        self.p1_disconnect_busy = false;
        self.controller_fallback_tick = None;
        self.render_host_banner()?;
        if self.page == Page::DeviceDetail {
            self.render_p1()?;
        }
        Ok(())
    }

    fn find_opt<T: Interface>(&self, name: &str) -> Option<T> {
        self.find_in(&self.root, name).or_else(|| {
            self.session_host
                .as_ref()
                .and_then(|host| self.find_in(&host.root, name))
        })
    }

    /// M3.6：主窗口与独立会话窗口双根查找（会话 UI 元素迁入会话窗口）。
    fn find<T: Interface>(&self, name: &str) -> Result<T> {
        if let Some(found) = self.find_in(&self.root, name) {
            return Ok(found);
        }
        if let Some(host) = &self.session_host {
            if let Some(found) = self.find_in(&host.root, name) {
                return Ok(found);
            }
        }
        // 上面的 `find_in` 对「找不到」和「类型不符」都返回 None，这里重新取一次把两种情况分开
        let element = self
            .root
            .FindName(name)
            .ctx(|| format!("查找元素 {name}"))?;
        element
            .cast()
            .ctx(|| format!("元素 {name} 存在，但不是代码期望的类型"))
    }

    fn find_in<T: Interface>(&self, root: &FrameworkElement, name: &str) -> Option<T> {
        root.FindName(name).ok().and_then(|e| e.cast().ok())
    }

    /// 主窗口、会话窗口与独立终端窗口三棵树里按名字换图标（`ui::icon` 负责几何与样式）。
    pub(crate) fn set_icon(&self, element: &str, name: &str) -> Result<()> {
        let mut roots = vec![&self.root];
        if let Some(host) = self.session_host.as_ref() {
            roots.push(&host.root);
        }
        if let Some(host) = self.term.host.as_ref() {
            roots.push(&host.root);
        }
        crate::ui::icon::set_icon_in(&roots, element, name)
    }

    /// 换图标。实心品牌标和线性图标都在同一套按尺寸预缩放的样式里。
    pub(crate) fn set_icon_styled(&self, element: &str, name: &str) -> Result<()> {
        self.set_icon(element, name)
    }

    fn label(&self, name: &str, value: &str) -> Result<()> {
        let text: TextBlock = self.find(name)?;
        text.SetText(HSTRING::from(value))
            .ctx(|| format!("设置文本 {name}"))
    }

    /// 显示出来时带一段入场的元素 → 它的动效叫什么。两个横幅走「淡入 + 上移」；连接审批 /
    /// 重命名只播在卡片上（整层遮罩跟着缩放的话，边缘会露底）。
    const ENTER_ON_SHOW: [(&str, &str); 4] = [
        ("LockBanner", "LockBannerIn"),
        ("HostBanner", "HostBannerIn"),
        ("HostApprovalOverlay", "ApprovalCardIn"),
        ("RenamePromptOverlay", "RenameCardIn"),
    ];

    fn set_visible(&self, name: &str, visible: bool) -> Result<()> {
        let element: UIElement = self.find(name)?;
        element
            .SetVisibility(if visible {
                Visibility::Visible
            } else {
                Visibility::Collapsed
            })
            .ctx(|| format!("设置 {name} {}", if visible { "可见" } else { "折叠" }))?;
        if visible {
            if let Some((_, animation)) = Self::ENTER_ON_SHOW.iter().find(|(n, _)| *n == name) {
                self.play_named(animation);
            }
        }
        if held_input::SESSION_OVERLAY_NAMES.contains(&name) {
            if visible {
                crate::ui::shortcut_hook::clear_swallowed_remote_keys();
            }
            crate::ui::shortcut_hook::set_overlay_open(self.any_session_overlay_open());
            self.sync_shortcut_hook();
        }
        Ok(())
    }

    /// 给元素挂悬停提示：给会省略的文字（长邮箱、长错误信息）留一个看全的地方；空文本时清除提示。
    pub(crate) fn tooltip(&self, name: &str, text: &str) -> Result<()> {
        let element: UIElement = self.find(name)?;
        if text.is_empty() {
            ToolTipService::SetToolTip(&element, None).ctx(|| format!("清除 {name} 提示"))
        } else {
            ToolTipService::SetToolTip(
                &element,
                windows::Foundation::PropertyValue::CreateString(HSTRING::from(text))?,
            )
            .ctx(|| format!("设置 {name} 提示"))
        }
    }

    fn set_busy(&mut self, busy: bool) -> Result<()> {
        self.busy = busy;
        for name in BUSY_CONTROLS {
            if let Some(control) = self.find_opt::<Control>(name) {
                control
                    .SetIsEnabled(!busy)
                    .ctx(|| format!("设置 {name} {}", if busy { "禁用" } else { "启用" }))?;
            }
        }
        // 锁定优先于忙碌：忙碌时本来就该禁用的控件，不能在解锁时被顺手启用
        self.apply_client_lock_ui()
    }

    pub fn dispatch(&mut self, is_timer: bool) -> Result<()> {
        if let Err(err) = self.dispatch_inner(is_timer) {
            // 界面流程某一步失败不应拖垮整个消息循环；记下错误码，方便对照日志定位
            tracing::warn!(
                "[dispatch] non-fatal error (continuing): {err} (code {:#010X})",
                err.code().0 as u32
            );
        }
        // 无论 dispatch_inner 是否中途出错，均无条件同步 12 项关窗守卫
        self.sync_close_ui_only_guard();
        Ok(())
    }

    fn dispatch_inner(&mut self, is_timer: bool) -> Result<()> {
        // DPI 变化：window_proc 已重设窗口尺寸，这里同步根布局缩放。
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        if dpi != self.last_dpi {
            self.last_dpi = dpi;
            self.apply_scale()?;
        }
        // 主窗口回到前台：设备列表超过冷却时间没刷过就静默刷一遍，并按 TTL 复查软件更新
        if crate::ui::shell::take_foreground_gained() && self.logged_in {
            self.refresh_devices_if_stale()?;
            self.maybe_silent_update_check();
        }
        // 客户端安全锁定中有人点了关窗：不退出，改成弹解锁框
        if crate::ui::shell::take_close_blocked() && self.client_lock.locked {
            self.explain_lock()?;
        }
        // M3.6：会话窗口系统关闭请求 → 若独立终端窗仍开则降级为无头纯工具会话，否则断开并销毁窗口
        if crate::ui::session_window::take_close_request() {
            if self.should_downgrade_session_to_headless() {
                self.downgrade_session_to_headless()?;
            } else {
                self.stage_close_action(true)?;
            }
        }
        // W3：独立终端窗口系统关闭请求 → 仅 Detach 保留远端后台 PTY，无桌面/单应用窗时断开无头会话
        if crate::ui::terminal_window::take_close_request() {
            self.handle_terminal_window_close_request()?;
        }
        self.handle_pending_quit_request();
        self.poll_immersive_retirement()?;
        self.poll_session_stage_sync();
        while let Ok(event) = self.inbox.try_recv() {
            match event {
                // 轻量开关类操作在忙碌时也照常生效：它们的控件此刻并未禁用，拦下来只会让
                // 开关显示的状态和实际对不上。耗时流程的控件已被禁用，不会走到这里。
                Event::Click(action) if self.busy && !action.is_light_toggle() => {}
                // 程序回填开关时开关自己也会发事件（延迟到动画之后才到）：锁定状态下
                // 这类回声在 login 后的一小段时间里静默丢弃，不该当成「有人想改设置」
                Event::Click(action) if self.client_lock.silences(&action, self.tick) => {}
                // 设备信息弹窗的自动解锁开关程序回填在 WinUI 延迟回声到达时，若与当前生效态一致直接忽略，
                // 避免锁定态仅打开设备信息就误弹解锁框
                Event::Click(Action::DeviceAutoUnlockToggled(on))
                    if self.is_device_auto_unlock_toggle_noop(on) => {}
                // 客户端安全锁定：会改动设置的操作一律拦下，弹解锁框说明原因
                Event::Click(action)
                    if self.client_lock.locked && action.is_protected_by_lock() =>
                {
                    self.explain_lock()?
                }
                Event::Click(action) => self.on_click(action)?,
                Event::RestoreFinished(result) => {
                    self.set_busy(false)?;
                    match result {
                        Ok(Some(account)) => self.complete_auth_gate(account)?,
                        // 没恢复出登录态 / 恢复失败：这才露出登录表单
                        Ok(None) => {
                            self.show_login_form("")?;
                            self.refresh_auth_config_async();
                        }
                        Err(message) => {
                            self.show_login_form(&message)?;
                            self.refresh_auth_config_async();
                        }
                    }
                }
                Event::LoginFinished(result) => {
                    self.set_busy(false)?;
                    match result {
                        Err(message) => self.label("LoginError", &message)?,
                        Ok(account) => self.complete_auth_gate(account)?,
                    }
                }
                Event::RegisterFinished(result) => {
                    self.set_busy(false)?;
                    match result {
                        Err(message) => self.label("RegError", &message)?,
                        Ok(account) => self.complete_auth_gate(account)?,
                    }
                }
                Event::ForcePasswordChanged(result) => {
                    self.set_busy(false)?;
                    match result {
                        Err(message) => self.label("GateCpError", &message)?,
                        Ok(account) => {
                            self.complete_auth_gate(account)?;
                            self.show_toast("密码修改成功，欢迎使用 RabbitControl")?;
                        }
                    }
                }
                Event::GateProbeFinished(result) => self.apply_gate_probe_result(result)?,
                Event::NetworkServerProbeFinished(result) => {
                    self.apply_network_server_probe_result(result)?;
                }
                Event::AuthConfigFetched(result) => {
                    if let Ok(allow) = result {
                        self.sync_gate_registration(allow)?;
                    }
                }
                Event::LogoutFinished(result) => {
                    self.set_busy(false)?;
                    self.return_to_login(result.err().unwrap_or_default())?;
                }
                Event::SaveServerFinished(result) => {
                    self.set_busy(false)?;
                    match result {
                        Err(message) => {
                            self.label("SettingsError", &message)?;
                            self.label("NetworkError", &message)?;
                        }
                        Ok(allow_reg) => {
                            self.gate_last_probe = None;
                            self.network_last_probe = None;
                            self.find::<PasswordBox>("Password")?.SetPassword("")?;
                            self.update_caption()?;
                            self.label("SettingsError", "")?;
                            self.label("LoginError", "")?;
                            self.label("NetworkError", "服务器已保存并通过校验。")?;
                            self.sync_gate_registration(allow_reg)?;
                            if !self.logged_in {
                                self.clear_all_device_auto_unlock_and_creds(false);
                                self.show_login_form("")?;
                            } else if !self.auth.is_logged_in() {
                                self.return_to_login("服务器地址已变更，请重新登录。".to_string())?;
                            } else {
                                self.settings_tab_current()?;
                                // 独立模式下按新端口重建信令；代理模式已在 probe_and_save_server 中发 ReloadAuthAndCerts
                                if !self.proxy_mode {
                                    self.sync_signal_from_prefs();
                                }
                            }
                        }
                    }
                }
                Event::DevicesRefreshed(result, req_gen, base_signal_epoch, base_events_seq) => {
                    if self.logged_in && req_gen >= self.last_applied_devices_gen {
                        if req_gen == self.devices_refresh_gen {
                            self.devices_refreshing = false;
                        }
                        if let Ok(devices) = result {
                            self.last_applied_devices_gen = req_gen;
                            self.install_devices_with_base_seq(
                                devices,
                                base_signal_epoch,
                                base_events_seq,
                            )?;
                        }
                    }
                }
                Event::DevicesFinished(result, req_gen, base_signal_epoch, base_events_seq) => {
                    if !self.logged_in || req_gen < self.last_applied_devices_gen {
                        // 忽略登出前遗留或已被更新代次超越的乱序设备列表响应，绝不误清 busy/状态。
                    } else {
                        if req_gen == self.devices_refresh_gen {
                            self.devices_refreshing = false;
                        }
                        self.set_busy(false)?;
                        match result {
                            Ok(devices) => {
                                self.last_applied_devices_gen = req_gen;
                                self.install_devices_with_base_seq(
                                    devices,
                                    base_signal_epoch,
                                    base_events_seq,
                                )?;
                            }
                            Err(message) => {
                                if !self.auth.is_logged_in() {
                                    self.return_to_login(message)?;
                                } else {
                                    self.label(
                                        "AssistError",
                                        &format!("刷新设备列表失败：{message}"),
                                    )?;
                                }
                            }
                        }
                    }
                }
                Event::DeviceActionFinished(result) => {
                    self.set_busy(false)?;
                    match result {
                        Ok(()) => self.on_click(Action::RefreshDevices)?,
                        Err(message) => self.label("AssistError", &message)?,
                    }
                }
                Event::DeviceRemoved(device_id, result) => {
                    self.set_busy(false)?;
                    match result {
                        Ok(()) => {
                            self.clear_single_device_saved_password_and_pref(&device_id, None);
                            self.on_click(Action::RefreshDevices)?;
                        }
                        Err(message) => self.label("AssistError", &message)?,
                    }
                }
                Event::SessionLaunched(launch, _t, _n) => {
                    if launch.attempt_id != self.connect_attempt_id {
                        if let Ok(handle) = launch.result {
                            handle.detach_and_abort(std::time::Duration::ZERO);
                        }
                        return Ok(());
                    }
                    self.connect_cancel_flag = None;
                    if self.proxy_mode {
                        self.proxy_view.active_connect_request_id = None;
                    }
                    let (target_id, target_name) =
                        (launch.target_id.clone(), launch.target_name.clone());
                    match launch.result {
                        Ok(handle) => {
                            self.pending_reconnect_tick = None;
                            let watch_only = self.peer_watch_only;
                            // 对端的工具权限在握手时就定了：先取一份，之后以通告为准
                            let tool_perms = handle.tool_permissions();
                            let headless =
                                launch.launch_target == actions::LaunchUiTarget::HeadlessTerminal;
                            if headless {
                                self.ensure_terminal_window(&target_name)?;
                            } else {
                                self.ensure_session_window(&target_name)?;
                            }
                            // 先挂载会话（同目标自动重连保留 desired_open_apps，否则 reset），再按设备/全局偏好加载显示方案
                            self.window_mode
                                .on_session_attached(&handle, watch_only, &target_id);
                            let current_prefs_still = {
                                let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
                                self.window_mode
                                    .load_display_scheme_for_device(&prefs, &target_id);
                                Self::resolve_initial_still_refinement(&prefs)
                            };
                            let initial_still_refinement =
                                if current_prefs_still != launch.still_refinement_enabled {
                                    if !launch.tools_only {
                                        handle.set_still_refinement_enabled(current_prefs_still);
                                    }
                                    current_prefs_still
                                } else {
                                    launch.still_refinement_enabled
                                };
                            self.session = Some(ActiveSession {
                                handle,
                                video: None,
                                watch_only,
                                tools_only: launch.tools_only,
                                target_name,
                                target_id: target_id.clone(),
                                auto_bitrate_sent_bps: 0,
                                still_refinement_enabled: initial_still_refinement,
                            });
                            self.on_auto_unlock_session_started(&target_id);
                            self.tool_perms = tool_perms;
                            self.term.last_session_running = true;
                            self.session_view = SessionView::Connecting(if launch.tools_only {
                                "正在建立纯工具通道…".to_string()
                            } else {
                                "正在建立媒体通道…".to_string()
                            });
                            self.session_hud = None;
                            self.session_net_diag = None;
                            self.session_started_tick = self.tick;
                            self.session_ended_busy_controlled = false;
                            self.session_preempted = false;
                            // 上次连完要是静着音走的，这次接着静音（core 的会话默认是出声的）
                            if self.chrome.local_prefs.audio_muted && !launch.tools_only {
                                self.set_audio_muted(true)?;
                            }
                            self.apply_session_view();
                            self.sync_quality_menu()?;
                            self.sync_session_timer()?;
                            self.sync_terminal_allowed();
                            if self.term.host.is_some() {
                                self.sync_terminal_window_ui()?;
                                self.sync_terminal_lock_ui()?;
                            }
                            self.render_p2_session_bar()?;
                            // 会话窗口是这一次调用里才建好的：此前触发的 SizeChanged 早于
                            // self.session 就绪被丢掉，按舞台此刻的实际尺寸补发一次
                            if !launch.tools_only && self.session_host.is_some() {
                                self.sync_stage_rect();
                            }
                            if self.page == Page::DeviceDetail {
                                self.render_p1()?;
                            }
                        }
                        Err(message) => {
                            self.on_session_launch_error(
                                launch.takeover,
                                launch.watch_only,
                                launch.tools_only,
                                &target_id,
                                message,
                            )?;
                        }
                    }
                }
                Event::DeviceDisconnectFinished(target, seq, result) => {
                    if seq == self.host_banner_disconnect_seq {
                        self.finish_disconnect_ui()?;
                    }
                    let name = self
                        .devices
                        .iter()
                        .find(|d| d.device_id == target)
                        .map(|d| self.device_name_of(d))
                        .unwrap_or(target);
                    match result {
                        // 请求发出去了；那台设备的名单清空由信令推送回来，这里不抢先改
                        Ok(()) => {
                            let msg = format!("已请求断开 {name} 上的远程连接");
                            self.label("DevicesStatus", &msg)?;
                            self.set_visible("DevicesStatus", true)?;
                            self.show_toast(&msg)?;
                            let _ = self.refresh_devices_silently();
                        }
                        Err(err) => {
                            let ui = rc_appcore::auth_text::classify_session_or_signal_error(&err);
                            let detail = rc_appcore::auth_text::ui_error_text(&ui);
                            let msg = format!("断开 {name} 的远程连接失败：{detail}");
                            self.label("DevicesStatus", &msg)?;
                            self.set_visible("DevicesStatus", true)?;
                            self.show_toast(&msg)?;
                        }
                    }
                }
                Event::StageLayoutInvalidated(window_gen) => {
                    self.on_stage_layout_invalidated(window_gen);
                }
                Event::SessionPointer(pointer) => self.on_session_pointer(pointer)?,
                Event::SessionKey(key) => self.on_session_key(key)?,
                Event::SessionFocusGained { window_gen } => {
                    if self
                        .session_host
                        .as_ref()
                        .is_some_and(|h| h.window_gen() == window_gen)
                    {
                        self.self_heal_os_screen_lock();
                        self.sync_lock_state_to_session();
                        self.sync_clipboard_now_to_session();
                        self.sync_shortcut_hook();
                    }
                }
                Event::SessionWindowActiveChanged { window_gen, active } => {
                    if active
                        && self
                            .session_host
                            .as_ref()
                            .is_some_and(|h| h.window_gen() == window_gen)
                    {
                        self.self_heal_os_screen_lock();
                    }
                    self.sync_shortcut_hook();
                }
                Event::OsScreenLockChanged(locked) => {
                    if locked {
                        tracing::info!(
                            "[session] 本机锁屏（WM_WTSSESSION_CHANGE）：先释放按住键鼠再关写门控"
                        );
                        // 捕获账本与钩子状态已在 shell.rs 入队 WTS 锁屏事件时同步结清，避免此处误清极速解锁后的新一轮捕获；
                        // 沉浸窗口与单应用镜像窗额外复位光标隐藏/相对锁/捕获并释放按压态（安全桌面不发 WM_ACTIVATE）。
                        if let Some(imm) = self.immersive_window.as_ref() {
                            imm.reset_input_state_on_os_lock();
                        }
                        self.window_mode
                            .on_os_screen_lock(self.session.as_ref().map(|a| &a.handle));
                        self.release_pressed_input_keep_capture();
                        self.os_screen_locked = true;
                        self.os_screen_locked_at = Some(std::time::Instant::now());
                        self.sync_pointer_context();
                    } else {
                        tracing::info!(
                            "[session] 本机解锁（WM_WTSSESSION_CHANGE）：恢复写门控并对齐锁定键"
                        );
                        self.os_screen_locked = false;
                        self.os_screen_locked_at = None;
                        self.sync_pointer_context();
                        self.sync_lock_state_to_session();
                    }
                }
                Event::ShortcutHookSync => {
                    self.sync_shortcut_hook();
                }
                Event::Immersive { imm_gen, event } => {
                    self.on_immersive_event(imm_gen, event);
                }
                Event::NetworkChanged => self.on_network_changed()?,
                Event::Terminal(event) => self.on_terminal_event(event)?,
                Event::ClipboardRead {
                    attempt_id,
                    term_id,
                    result,
                } => self.on_clipboard_read(attempt_id, term_id, result)?,
                Event::TerminalCredChecked {
                    session_gen,
                    unlock_seq,
                    has_saved,
                } => self.on_terminal_cred_checked(session_gen, unlock_seq, has_saved)?,
                Event::TerminalCredLoaded {
                    session_gen,
                    unlock_seq,
                    device_key,
                    result,
                } => self.on_terminal_cred_loaded(session_gen, unlock_seq, device_key, result)?,
                Event::TerminalCredSaved {
                    session_gen,
                    result,
                } => self.on_terminal_cred_saved(session_gen, result)?,
                Event::TerminalCredDeleted {
                    session_gen,
                    result,
                } => self.on_terminal_cred_deleted(session_gen, result)?,
                Event::AutoUnlock(ev) => self.handle_auto_unlock_event(ev)?,
                Event::TerminalLocalFontsLoaded(result) => {
                    self.on_terminal_local_fonts_loaded(result)?;
                }
                Event::TerminalRemoteFontCacheChecked {
                    seq,
                    font_id,
                    family,
                    cached,
                } => self.on_terminal_remote_font_cache_checked(seq, font_id, family, cached)?,
                Event::TerminalRemoteFontPrepared {
                    seq,
                    font_id,
                    family,
                    result,
                } => self.on_terminal_remote_font_prepared(seq, font_id, family, result)?,
                Event::ToolSplitter(delta) => self.on_tool_splitter(delta)?,
                Event::ToastFaded => self.on_toast_faded()?,
                Event::CertRenewFinished(result) => self.on_cert_renew_finished(result)?,
                Event::AssistRefreshIdFinished(
                    result,
                    req_gen,
                    base_signal_epoch,
                    base_events_seq,
                ) => {
                    if !self.logged_in || req_gen < self.last_applied_devices_gen {
                        // 忽略登出/重登前遗留或已被更新代次超越的在途刷新结果，杜绝任何副作用泄漏。
                    } else {
                        if req_gen == self.devices_refresh_gen {
                            self.devices_refreshing = false;
                        }
                        self.set_busy(false)?;
                        let restore_host = std::mem::take(&mut self.assist_refresh_restore_host);
                        if !self.proxy_mode {
                            self.sync_signal_from_prefs();
                        }
                        match result {
                            Ok((new_id, devices)) => {
                                let _ = self.label(
                                    "LocalIdText",
                                    &rc_client_core::server_config::format_device_id(&new_id),
                                );
                                if !self.proxy_mode {
                                    self.host_rt.clear_allow_owner_control_override();
                                    self.runtime.set_lan_local_device_id(Some(new_id.clone()));
                                }
                                self.last_applied_devices_gen = req_gen;
                                self.install_devices_with_base_seq(
                                    devices,
                                    base_signal_epoch,
                                    base_events_seq,
                                )?;
                                if !self.proxy_mode && restore_host {
                                    let _ = self.start_host_service();
                                }
                                let _ = self.refresh_cert_status();
                                self.refresh_host_code()?;
                                self.render_p2_lan_sub()?;
                                self.show_toast("已生成新设备 ID")?;
                            }
                            Err(err) => {
                                self.label("AssistError", &format!("更换设备 ID 失败：{err}"))?;
                                self.show_toast(&format!("更换设备 ID 失败：{err}"))?;
                            }
                        }
                    }
                }
                Event::WolFinished(target, result) => {
                    self.wol_inflight.remove(&target);
                    let name = self
                        .devices
                        .iter()
                        .find(|d| d.device_id == target)
                        .map(|d| self.device_name_of(d))
                        .unwrap_or(target);
                    let text = match result {
                        Ok(text) => format!("{name}：{text}"),
                        Err(err) => format!("{name} 唤醒失败：{err}"),
                    };
                    self.label("DevicesStatus", &text)?;
                    self.show_toast(&text)?;
                    if self.page == Page::DeviceDetail {
                        self.render_p1()?;
                    }
                }
                Event::PowerActionFinished {
                    target_id,
                    device_name,
                    action,
                    result,
                } => {
                    self.on_power_action_finished(target_id, device_name, action, result)?;
                }
                Event::PowerCancelFinished { request_id, result } => {
                    self.on_power_cancel_finished(request_id, result)?;
                }
                Event::SilentUpdateFinished(result) => self.on_silent_update_finished(result)?,
                Event::UpdateCheckFinished(result) => self.on_update_check_finished(result)?,
                Event::UpdateProgress(progress) => self.on_update_progress(progress)?,
                Event::UpdateInstallFinished(result) => self.on_update_install_finished(result)?,
                Event::WindowDropSaved(filename, result) => match result {
                    Ok(saved_path) => {
                        let _ = self.show_session_toast(&format!(
                            "已保存拖出文件 {filename}（{}）",
                            saved_path.display()
                        ));
                    }
                    Err(err) => {
                        let _ = self.show_session_toast(&format!("保存拖出文件失败：{err}"));
                    }
                },
                Event::RemoteHostReleaseChecked {
                    check_gen,
                    attempt_id,
                    platform,
                    user_initiated,
                    result,
                } => {
                    self.on_remote_host_release_checked(
                        check_gen,
                        attempt_id,
                        platform,
                        user_initiated,
                        result,
                    )?;
                }
                Event::PrepareRemoteUpdateRestart => {
                    if self.proxy_mode {
                        thread::spawn(|| {
                            crate::biz::agent_proxy::proxy_prepare_update_restart();
                        });
                    } else {
                        self.host_rt
                            .stop_with_reason(rc_session::proto::ByeReason::SessionSwitching);
                    }
                }
                Event::PasswordChanged(result) => self.on_password_changed(result)?,
                Event::LockKeyReady(result) => self.on_lock_key_ready(result)?,
                Event::LockVerified(ok) => self.on_lock_verified(ok)?,
                Event::AutoStartProbed(probe_gen, state) => {
                    self.on_autostart_probed(probe_gen, state);
                }
                Event::VddStatusProbed(probe_gen, snap) => {
                    self.on_vdd_status_probed(probe_gen, snap);
                }
                Event::VddOpProgress(op_gen, msg, cancellable) => {
                    self.on_vdd_op_progress(op_gen, msg, cancellable)?;
                }
                Event::VddOpFinished(op_gen, kind, result) => {
                    self.on_vdd_op_finished(op_gen, kind, result)?;
                }
                Event::AutoStartFinished(result) => self.on_autostart_finished(result)?,
                Event::AgentSync(sync_gen, update) => {
                    self.on_agent_sync_update(sync_gen, update)?
                }
                Event::DaemonCertSynced(epoch) => self.on_daemon_cert_synced(epoch),
                Event::HostTempCodeRotated(result) => self.on_host_temp_code_rotated(result)?,
                Event::LocalHostDisconnectFinished(seq, result) => {
                    self.on_local_host_disconnect_finished(seq, result)?;
                }
                Event::PrivacyImageProcessed { seq, result } => {
                    self.on_privacy_image_processed(seq, result)?;
                }
                Event::HostStarted(req_gen, result) => {
                    if req_gen != self.host_start_gen || !self.logged_in {
                        if let Ok(mut started) = result {
                            // 避免在 UI 线程同步阻塞最多 3s 等待 HostHandle::stop()
                            let _ = thread::Builder::new()
                                .name("rc-ui-reap-host".to_string())
                                .spawn(move || {
                                    started.handle.stop();
                                });
                        }
                    } else {
                        self.host_start_cancel = None;
                        self.set_busy(false)?;
                        match result {
                            Ok(started) => {
                                self.host_rt.install(started);
                                self.sync_lan_advertising();
                                self.set_host_error("")?;
                                self.render_p2_lan_sub()?;
                            }
                            Err(err) => {
                                // 启动失败时回滚运行态与信令上报，不误改「允许他人远程协助」偏好开关
                                persist_host_enabled(false);
                                let _ = self.runtime.set_allow_remote_control(false);
                                self.set_host_error(&format!("启动失败：{err}"))?;
                            }
                        }
                    }
                }
            }
        }
        let allow_lock_heal = self.can_self_heal_os_screen_lock();
        let (wm_focus_gained, wm_lock_healed) = if let Some(active) = self.session.as_ref() {
            let clipboard_wake_allowed = !self.client_lock.locked
                && !active.tools_only
                && self.session_clipboard_enabled
                && matches!(self.session_view, SessionView::Negotiated { .. });
            self.window_mode.poll_actions(
                &active.handle,
                &mut self.os_screen_locked,
                allow_lock_heal,
                clipboard_wake_allowed,
            )
        } else {
            (false, false)
        };
        if wm_lock_healed {
            self.os_screen_locked_at = None;
            self.sync_pointer_context();
        }
        if wm_focus_gained {
            self.sync_lock_state_to_session();
        }
        if is_timer {
            self.on_tick()?;
        } else {
            if self.terminal_dirty && self.term.host.is_some() {
                self.render_terminal()?;
            }
            if self.session.is_some() && self.transfers_dirty {
                self.finish_tools_render()?;
            }
        }
        self.sync_close_ui_only_guard();
        Ok(())
    }

    /// M5：被控事件归纳 → UI（码/审批/横幅计时）。
    fn poll_host(&mut self) -> Result<()> {
        if !self.proxy_mode {
            let updates = self.host_rt.poll();
            for update in updates {
                match update {
                    rc_client_core::host_bridge::HostUpdate::Listening { .. }
                    | rc_client_core::host_bridge::HostUpdate::PasswordRotated { .. } => {
                        // 监听状态变更或临时码轮换时同步刷新界面与局域网广播载荷
                        self.sync_lan_advertising();
                        self.refresh_host_code()?;
                    }
                    rc_client_core::host_bridge::HostUpdate::ApprovalRequested(prompt) => {
                        self.approval_generation = Some(prompt.generation);
                        let _ = self.label(
                            "ApprovalPeer",
                            &format!(
                                "设备 {}（{}）请求连接本机",
                                prompt.remote_addr, prompt.remote_addr
                            ),
                        );
                        let pw = if prompt.password_verified {
                            "密码已验证"
                        } else {
                            "未验证密码"
                        };
                        let _ = self.label(
                            "ApprovalDetail",
                            &format!(
                                "分辨率 {} @ {} fps · {} · 代次 {}，超时自动拒绝",
                                prompt.requested_res, prompt.requested_fps, pw, prompt.generation
                            ),
                        );
                        self.set_visible("HostApprovalOverlay", true)?;
                    }
                    rc_client_core::host_bridge::HostUpdate::ApprovalCancelled { .. } => {
                        self.approval_generation = None;
                        self.set_visible("HostApprovalOverlay", false)?;
                    }
                    rc_client_core::host_bridge::HostUpdate::ClientConnected { .. }
                    | rc_client_core::host_bridge::HostUpdate::OwnerConnected { .. } => {
                        self.approval_generation = None;
                        self.set_visible("HostApprovalOverlay", false)?;
                        self.host_session_start_tick = self.tick;
                        self.render_host_banner()?;
                        self.on_host_assist_active(true)?;
                    }
                    rc_client_core::host_bridge::HostUpdate::ClientDisconnected { .. } => {
                        // core 收尾时先清名单、后报断开：走到这里名单一定已经空了
                        self.finish_disconnect_ui()?;
                        self.on_host_assist_active(false)?;
                    }
                    // core 的权威名单：横幅上「是谁在控制」与控制端详情抽屉按它来
                    rc_client_core::host_bridge::HostUpdate::ActiveControllersChanged {
                        ..
                    } => {
                        self.finish_disconnect_ui()?;
                    }
                    rc_client_core::host_bridge::HostUpdate::Error { message, ui_error } => {
                        // 被控服务报的错（DXGI 输出重置、证书、超时…）：按错误目录建议的形式显示，
                        // 本设备卡片下面同时留一行具体原因
                        let ui = rc_appcore::auth_text::host_error(
                            &message,
                            ui_error,
                            rc_client_core::ui_error::ErrorPlatform::Windows,
                        );
                        self.set_host_error(&message)?;
                        self.show_ui_error(&ui, "HostError")?;
                    }
                    rc_client_core::host_bridge::HostUpdate::Stopped => {
                        self.sync_lan_advertising();
                        self.finish_disconnect_ui()?;
                        self.render_p2_lan_sub()?;
                        self.on_host_assist_active(false)?;
                        self.refresh_host_code()?;
                    }
                }
            }
        }
        // 断开操作 1.5 秒兜底复原：防止底层无回调时按钮长期处于忙碌禁用态
        if (self.host_banner_disconnect_busy || self.p1_disconnect_busy)
            && self
                .controller_fallback_tick
                .is_some_and(|due| self.tick >= due)
        {
            self.finish_disconnect_ui()?;
            let _ = self.refresh_devices_silently();
            let _ = self.render_host_banner();
            self.show_toast("断开远控超时，请检查被控状态或重试")?;
        }
        // 横幅与抽屉计时（每 ~1s 刷新一次）
        if self.effective_host_session_active()
            && (self.tick == self.host_session_start_tick || self.tick.is_multiple_of(20))
        {
            self.tick_host_banner_timers();
        }
        Ok(())
    }

    /// 「自适应」码率：流的尺寸或帧率变了，按像素率重算推荐码率并下发（与 macOS 的
    /// `maybeSyncAutoBitrate` 同一语义，用的是 core 里同一张表）。固定档位不动。
    fn sync_auto_bitrate(&mut self) -> Result<()> {
        let (preset, user_override) = {
            let p = self.prefs.lock().unwrap();
            (p.bitrate_preset.clone(), p.still_refinement_user_override)
        };
        let mut still_changed = false;
        {
            let Some(active) = self.session.as_mut() else {
                return Ok(());
            };
            if preset != "auto" || active.watch_only {
                return Ok(());
            }
            let (width, height, fps) = (self.quality.width, self.quality.height, self.quality.fps);
            if width == 0 || height == 0 || fps == 0 {
                return Ok(());
            }
            let bps = sess::recommended_auto_bitrate(width, height, fps);
            if bps != active.auto_bitrate_sent_bps {
                active.auto_bitrate_sent_bps = bps;
                tracing::info!(
                    "[session] 自适应码率：{width}×{height}@{fps} → SetBitrate {{ bps: {bps} }}"
                );
                active
                    .handle
                    .send(rc_client_core::session_bridge::SessionCommand::SetBitrate { bps });
            }
            if !user_override {
                let next_still =
                    rc_client_core::app_prefs::default_still_refinement_for_bitrate(bps);
                if active.still_refinement_enabled != next_still {
                    active.still_refinement_enabled = next_still;
                    tracing::info!(
                        "[session] 自适应码率联动文字锐化：{bps} bps → SetStillRefinementEnabled {{ enabled: {next_still} }}"
                    );
                    active.handle.set_still_refinement_enabled(next_still);
                    still_changed = true;
                }
            }
        }
        if still_changed {
            self.sync_quality_menu()?;
        }
        Ok(())
    }

    /// 信令客户端换了一个（重建 / 停止）后同步给被控服务（core v0.2.6+）。
    fn sync_host_signal_client(&mut self) {
        let signal_client = self.runtime.signal_client();
        self.host_rt.set_signal_client(signal_client);
    }

    /// 退出登录（或被顶下线）时停掉被控服务，并把信令句柄从被控服务手里收回。
    ///
    /// 「允许被控」的落盘状态不动：下次登录时 `open_main` 自动续上。
    /// 将当前被控监听状态与密码需求同步到局域网 mDNS / 信标广播。
    pub(crate) fn sync_lan_advertising(&self) {
        self.runtime
            .set_lan_advertising(self.host_rt.advertising_target());
    }

    /// 取消当前在途的独立模式被控服务启动（递增代次并置位 `startup_cancel` 打断绑定重试）。
    pub(crate) fn cancel_host_start_if_any(&mut self) {
        self.host_start_gen = self.host_start_gen.wrapping_add(1);
        if let Some(cancel) = self.host_start_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
    }

    pub(crate) fn stop_host_for_logout(&mut self) {
        self.cancel_host_start_if_any();
        self.host_rt.set_signal_client(None);
        self.host_rt.stop_for_logout();
        self.sync_lan_advertising();
        self.approval_generation = None;
        let _ = self.set_visible("HostBanner", false);
        let _ = self.refresh_host_code();
        let _ = self.set_visible("HostApprovalOverlay", false);
    }

    /// 启动被控服务（后台线程启动，避免阻塞 UI；常驻承接同账号免密自控）。
    ///
    /// 开关状态落盘：主界面关掉后，后台被控进程按同一状态接管；重启后也保持。
    pub(crate) fn start_host_service(&mut self) -> Result<()> {
        persist_host_enabled(true);
        let _ = self.runtime.set_allow_remote_control(true);
        self.host_rt.set_allow_owner_control(true);
        if self.host_rt.handle.is_some() {
            return Ok(());
        }
        // 按设置页三档验证方式决定启动被控服务时传递的访问凭据：
        // None = 临时验证码，Some("") = 无密码（仅机主审批），Some(nonempty) = 自定义密码。
        let password = match self.host_verify_mode {
            Some(HostVerifyUiMode::CustomPassword) => self
                .prefs
                .lock()
                .unwrap()
                .custom_host_password
                .clone()
                .filter(|custom| !custom.is_empty()),
            Some(HostVerifyUiMode::ApprovalOnly) => Some(String::new()),
            Some(HostVerifyUiMode::TempCode) | None => None,
        };
        let manager = self.auth.manager();
        let events = self.sender();
        let signal_client = self.runtime.signal_client();
        // 先把两个值读出来：结构体字面量里的临时锁要活到整条语句结束，锁两次非重入互斥量会自己把自己锁死
        let (allow_remote_assist, file_transfer_dir) = {
            let prefs = self.prefs.lock().unwrap();
            (
                prefs.allow_remote_assist,
                prefs
                    .file_transfer_dir
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(std::path::PathBuf::from),
            )
        };
        let options = rc_appcore::host::HostOptions {
            password,
            allow_file_transfer: self.allow_file_transfer,
            allow_remote_assist,
            file_transfer_dir,
            signal_client,
            prelogin_mode: false,
        };
        self.cancel_host_start_if_any();
        let req_gen = self.host_start_gen;
        let cancel = Arc::new(AtomicBool::new(false));
        self.host_start_cancel = Some(Arc::clone(&cancel));
        self.set_busy(true)?;
        thread::spawn(move || {
            let result =
                rc_appcore::host::HostRuntime::start_cancelable(&manager, options, Some(cancel));
            events.send(Event::HostStarted(req_gen, result));
        });
        Ok(())
    }

    /// 统一切换「允许他人远程协助」（P2 卡片 `HostSwitch` 与设置页 `AssistToggle` 共用）。
    ///
    /// 关闭时仅拒绝外来远程协助并通知信令，不停止 `HostRuntime`，保留同账号免密自控通道。
    fn set_allow_remote_assist_enabled(&mut self, on: bool) -> Result<()> {
        if on == self.prefs.lock().unwrap().allow_remote_assist {
            // 仍保证 P2 与设置页两个开关状态同步；相等时不会引发递归 Toggled
            let _ = self.set_switch_on("HostSwitch", on);
            let _ = self.set_switch_on("AssistToggle", on);
            return Ok(());
        }
        let _ = self.set_switch_on("HostSwitch", on);
        let _ = self.set_switch_on("AssistToggle", on);
        if self.proxy_mode {
            // 开启他人远程协助且后台被控总开关为关时，补发 SetHostEnabled(true) 拉起被控
            if on && !self.proxy_view.snapshot.host_enabled {
                persist_host_enabled(true);
                crate::biz::agent_proxy::proxy_set_host_enabled_async(true);
            }
        } else {
            let sent = self.runtime.set_allow_remote_assist(on);
            // 信令没在线时发送会失败，但门控已经记进客户端、重连后的注册帧会带上，
            // 不值得打扰用户
            if self.signal_online {
                if let Err(err) = sent {
                    self.label("AssistError", &err)?;
                }
            }
            // 被控服务在跑：门控同步热切换（只对之后的新连接生效）；未跑且开启时兜底拉起
            self.host_rt.set_allow_remote_assist(on);
            self.sync_lan_advertising();
            if on && self.host_rt.handle.is_none() {
                self.start_host_service()?;
            }
        }
        self.save_prefs_patch(|prefs| {
            prefs.apply_security_patch(rc_client_core::app_prefs::SecurityPrefsPatch {
                allow_remote_assist: Some(on),
                ..Default::default()
            })
        })
    }

    /// M5：P2「允许他人远程协助」开关，统一转发至 `allow_remote_assist` 门控。
    fn on_host_toggle(&mut self, on: bool) -> Result<()> {
        self.set_allow_remote_assist_enabled(on)
    }

    /// M5：审批应答（过期代次静默丢弃）。
    fn on_host_approval(&mut self, accepted: bool) -> Result<()> {
        if let Some(generation) = self.approval_generation.take() {
            if let Some(handle) = self.host_rt.handle.as_ref() {
                let _ = handle.respond_approval(generation, accepted);
            }
        }
        self.set_visible("HostApprovalOverlay", false)
    }

    fn on_tick(&mut self) -> Result<()> {
        // M5：被控端事件泵
        self.poll_host()?;
        #[cfg(debug_assertions)]
        {
            self.pump_terminal_demo()?;
            self.pump_preview();
        }
        if !self.logged_in {
            return Ok(());
        }
        self.tick += 1;
        self.tick_desktop_auto_unlock();
        // 日志按保留时间清理：跨了天清一次（内部每 10 秒才看一眼日期）
        self.daily_log_cleanup();
        self.tick_toast()?;
        self.tick_power_countdown_banner()?;
        if self.session_toast_until.is_some_and(|due| self.tick >= due) {
            self.session_toast_until = None;
            let _ = self.set_visible("SessionToastBorder", false);
        }
        if self
            .fullscreen_exit_hide_until
            .is_some_and(|due| self.tick >= due)
        {
            self.fullscreen_exit_hide_until = None;
            self.fullscreen_exit_visible = false;
            let _ = self.set_visible("SessionExitFullscreenBtn", false);
        }
        // 会话窗口开着：状态条上的「最大化 / 还原」图标跟着窗口的实际状态走
        self.sync_session_window_buttons()?;
        // 若 WTS 解锁通知丢失且 50ms 安全桌面探测缓存当时尚未过期，在锁屏滞留态低频自愈
        if self.os_screen_locked
            && self.tick.is_multiple_of(5)
            && (crate::ui::session_window::is_session_window_active()
                || self.immersive_window.is_some()
                || self.window_mode.is_any_window_foreground())
        {
            self.self_heal_os_screen_lock();
        }
        if self.tick.is_multiple_of(20) {
            let _ = self.tick_keep_awake();
            let _ = self.tick_gpu_caps_caption();
            if !self.proxy_mode && self.page == Page::Settings {
                let _ = self.render_upnp_status();
            }
            if self.session_host.is_some() {
                let _ = self.sync_session_timer();
            }
            self.maybe_silent_update_check();
        }
        // 工具面板开着时每半秒按窗口的可用范围重夹一次面板宽度（窗口拉大 / 缩小后跟上）
        if self.session_host.is_some() && self.tool_panel_visible && self.tick.is_multiple_of(10) {
            self.apply_tool_width()?;
        }
        if !self.proxy_mode {
            let generation = self.runtime.generation();
            let events = self.runtime.poll();
            // M5：信令入站中继桥接（被控开关未开 → 快速拒绝）
            for incoming in events.host_incoming {
                rc_appcore::host::bridge_relay_incoming(
                    self.host_rt.handle.as_ref(),
                    incoming,
                    &self.auth.manager(),
                );
            }
            if let Some(reason) = events.kicked_reason {
                if self.is_stale_password_kick(Some(&reason), None) {
                    tracing::info!("[standalone] 忽略改密过渡期旧信令自踢线：{reason}");
                } else {
                    self.auth.stop_maintainer();
                    self.runtime.stop();
                    self.auth.manager().wipe_local_credentials();
                    if self.daemon_managed_cached {
                        self.spawn_revoke_daemon_on_kick(self.known_auth_epoch);
                    }
                    self.set_busy(false)?;
                    self.stop_host_for_logout();
                    self.return_to_login(format!("已退出登录：{reason}"))?;
                    return Ok(());
                }
            }
            // 先消费本批实时增量事件并推进 `standalone_events_seq`，再执行 `apply_status`（其中可能触发
            // `refresh_devices_silently`），避免同批到达的旧事件获得 `seq > base_events_seq` 倒灌覆盖新 REST 快照。
            let local_norm = events
                .status
                .as_ref()
                .and_then(|s| s.device_id.clone())
                .or_else(|| self.effective_signal_device_id())
                .as_deref()
                .and_then(rc_client_core::server_config::parse_device_id_input);
            let mut list_dirty = false;
            let mut went_offline = false;
            if !events.device_events.is_empty() {
                for event in events.device_events {
                    let prev_online = self
                        .online_override
                        .insert(event.device_id.clone(), event.online)
                        .or_else(|| {
                            self.devices
                                .iter()
                                .find(|d| d.device_id == event.device_id)
                                .map(|d| d.online)
                        })
                        .unwrap_or(false);
                    // 设备掉线后不可能还有人控制着它（服务端在它掉线时清空名单）
                    if !event.online {
                        self.controlled.remove(&event.device_id);
                        if prev_online {
                            went_offline = true;
                        }
                    }
                    self.record_standalone_delta(StandaloneSignalDelta::DeviceStatus {
                        device_id: event.device_id.clone(),
                        online: event.online,
                        allow_remote_control: event.allow_remote_control,
                    });
                    if let Some(dev) = self
                        .devices
                        .iter_mut()
                        .find(|d| d.device_id == event.device_id)
                    {
                        dev.online = event.online;
                        if !event.online {
                            dev.active_controllers.clear();
                            dev.power_control_capable = false;
                            if matches!(
                                dev.wol_reachability_reason.as_str(),
                                "online" | "already_online"
                            ) {
                                dev.wol_reachable = None;
                                dev.wol_reachability_reason.clear();
                            }
                        }
                        dev.allow_remote_control = event.allow_remote_control;
                    }
                    let ev_norm =
                        rc_client_core::server_config::parse_device_id_input(&event.device_id);
                    if local_norm.is_some() && local_norm == ev_norm {
                        self.host_rt
                            .set_allow_owner_control(event.allow_remote_control);
                    }
                }
                list_dirty = true;
            }
            if !events.wol_events.is_empty() {
                for wol_ev in events.wol_events {
                    self.record_standalone_delta(StandaloneSignalDelta::WolCapability {
                        device_id: wol_ev.device_id.clone(),
                        wol_capable: wol_ev.wol_capable,
                    });
                    if let Some(dev) = self
                        .devices
                        .iter_mut()
                        .find(|d| d.device_id == wol_ev.device_id)
                    {
                        dev.wol_capable = wol_ev.wol_capable;
                    }
                }
                list_dirty = true;
            }
            if !events.power_events.is_empty() {
                for pwr_ev in events.power_events {
                    self.record_standalone_delta(StandaloneSignalDelta::PowerCapability {
                        device_id: pwr_ev.device_id.clone(),
                        power_control_capable: pwr_ev.power_control_capable,
                    });
                    if let Some(dev) = self
                        .devices
                        .iter_mut()
                        .find(|d| d.device_id == pwr_ev.device_id)
                    {
                        dev.power_control_capable = pwr_ev.power_control_capable;
                    }
                }
                list_dirty = true;
            }
            for st in events.power_statuses {
                self.on_power_status_event(st)?;
            }
            self.pump_standalone_power(events.power_actions, events.power_cancels)?;
            // 同账号设备的「正在被谁控制」变了：更新标记；正要连的设备没人控制了，撤掉接管确认
            if !events.control_states.is_empty() {
                for (device_id, controllers) in events.control_states {
                    self.record_standalone_delta(StandaloneSignalDelta::ControlState {
                        device_id: device_id.clone(),
                        controllers: controllers.clone(),
                    });
                    if let Some(dev) = self.devices.iter_mut().find(|d| d.device_id == device_id) {
                        dev.active_controllers = controllers.clone();
                    }
                    self.remember_controllers(&device_id, controllers);
                }
                if self
                    .takeover_target
                    .as_ref()
                    .is_some_and(|target| !self.controlled.contains_key(target))
                {
                    self.close_modal()?;
                }
                list_dirty = true;
            }
            if list_dirty {
                self.render_sidebar_devices()?;
                self.render_devices()?;
                if self.page == Page::DeviceDetail {
                    self.render_p1()?;
                }
                if self.page == Page::Favorites {
                    self.render_favorites()?;
                }
                if self.chrome.modal == Some(pages::chrome::Modal::MoreTools) {
                    if let Some(target_id) = self.more_tools_target.clone() {
                        if let Some(dev) = self
                            .devices
                            .iter()
                            .find(|d| d.device_id == target_id)
                            .cloned()
                        {
                            self.chrome.more_tools_ctx = Some(self.more_tools_ctx_for(&dev));
                            let _ = self.sync_more_tools_reorder_mode();
                        }
                    }
                }
            }
            if went_offline {
                let _ = self.refresh_devices_silently();
            }
            if let Some(status) = events.status {
                self.apply_status(&status, generation)?;
            }
        }
        // 会话更新排空（状态机 + HUD + 结束处理）。
        let mut session_updates = Vec::new();
        let mut session_running = false;
        let mut hud_dirty = false;
        let mut chrome_dirty = false;
        // 鼠标模式 / 远端光标状态变了：排空之后重算一次舞台光标的策略
        let mut cursor_dirty = false;
        let view_before = self.session_view.clone();
        if let Some(active) = self.session.as_ref() {
            session_running = active.handle.is_running();
            while let Some(update) = active.handle.try_recv_update() {
                session_updates.push(update);
            }
        }
        let mut window_mode_ui_dirty = false;
        let mut window_mode_toasts: Vec<String> = Vec::new();
        let mut should_try_apply_saved_privacy = false;
        let mut should_sync_tools_after_negotiated = false;
        let mut should_evaluate_auto_unlock = false;
        for update in session_updates {
            self.apply_terminal_update(&update)?;
            if let Some(active) = self.session.as_ref() {
                let (wm_dirty, wm_toast, inbound_drop) =
                    self.window_mode.on_update(&update, &active.handle);
                if wm_dirty {
                    window_mode_ui_dirty = true;
                }
                if let Some(msg) = wm_toast {
                    window_mode_toasts.push(msg);
                }
                if let Some((temp_path, filename)) = inbound_drop {
                    let dest_dir = {
                        let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
                        prefs
                            .file_transfer_dir
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .map(std::path::PathBuf::from)
                    }
                    .unwrap_or_else(|| {
                        std::env::var_os("USERPROFILE")
                            .map(|h| std::path::PathBuf::from(h).join("Downloads"))
                            .unwrap_or_else(std::env::temp_dir)
                    });
                    let events = self.sender();
                    window_mode::enqueue_inbound_drop_save(
                        std::path::PathBuf::from(temp_path),
                        filename,
                        dest_dir,
                        move |fname, res| {
                            events.send(Event::WindowDropSaved(fname, res));
                        },
                    );
                }
            }
            if let SessionUpdate::Hud(snap) = &update {
                self.session_hud = Some(snap.clone());
                self.host_screen_hint
                    .on_hud(snap.fps, std::time::Instant::now());
                hud_dirty = true;
                self.sync_net_signal_icon();
                self.sync_immersive_hud();
                let _ = self.sync_session_timer();
                if self
                    .find_opt::<windows::UI::Xaml::UIElement>("NetDetailPopoverOverlay")
                    .and_then(|e| e.Visibility().ok())
                    == Some(windows::UI::Xaml::Visibility::Visible)
                {
                    let _ = self.render_net_detail_popover();
                }
            }
            if let SessionUpdate::NetworkDiagnostics(diag) = &update {
                self.session_net_diag = Some(diag.clone());
                if self
                    .find_opt::<windows::UI::Xaml::UIElement>("NetDetailPopoverOverlay")
                    .and_then(|e| e.Visibility().ok())
                    == Some(windows::UI::Xaml::Visibility::Visible)
                {
                    let _ = self.render_net_detail_popover();
                }
            }
            if matches!(update, SessionUpdate::Reconnecting { .. }) {
                self.window_mode.on_reconnecting();
                self.on_tools_reconnecting();
                window_mode_ui_dirty = true;
                self.session_net_diag = None;
                self.host_screen_hint.reset();
                self.host_unlock_caps = None;
                self.desktop_unlock_in_flight = false;
                self.remote_update.reset_session();
                let _ = self.sync_remote_update_ui();
                self.on_auto_unlock_session_reconnecting();
                self.quality.codec_choice = None;
                self.quality.advisory = Default::default();
                self.session_codec_feedback_key.clear();
                self.initial_session_prefs_applied = false;
                self.session_privacy_mode = "off".to_string();
                self.session_privacy_supported = true;
                self.session_host_muted = false;
                self.quality.peer_supports_still_refinement = None;
                self.quality.peer_true_rgb_capture = None;
                self.unlock_privacy_default_init = false;
                self.privacy_image_op_seq = self.privacy_image_op_seq.wrapping_add(1);
                chrome_dirty = true;
                if self
                    .find_opt::<windows::UI::Xaml::UIElement>("NetDetailPopoverOverlay")
                    .and_then(|e| e.Visibility().ok())
                    == Some(windows::UI::Xaml::Visibility::Visible)
                {
                    let _ = self.render_net_detail_popover();
                }
            }
            if let SessionUpdate::Wallpaper { data_url } = &update {
                self.handle_session_wallpaper(data_url)?;
            }
            if let SessionUpdate::Negotiated { width, height, .. } = &update {
                self.session_seen_connected = true;
                self.quality.codec_choice = None;
                self.quality.advisory = Default::default();
                self.session_codec_feedback_key.clear();
                if let Some(active) = self.session.as_mut() {
                    active.video = Some((*width, *height));
                }
                self.session_started_tick = self.tick;
                should_try_apply_saved_privacy = true;
                chrome_dirty = true;
                self.sync_pointer_context();
                // 视频尺寸定了、渲染器也起来了：把舞台的实际尺寸补发给渲染器
                if !self.session.as_ref().is_some_and(|s| s.tools_only) {
                    self.sync_stage_rect();
                }
                // 连上就绪：键盘焦点给舞台，不用先点一下画面才收得到按键
                if !self.session.as_ref().is_some_and(|s| s.tools_only) {
                    self.focus_stage_keyboard();
                }
                // 会话就绪：把本机键盘锁定态对齐给被控端（core v0.2.76 SetLockState）
                self.sync_lock_state_to_session();
                should_evaluate_auto_unlock = true;
                self.render_p2_session_bar()?;
                if self.page == Page::DeviceDetail {
                    self.render_p1()?;
                }
                match self.pending_launch_target.take() {
                    Some(actions::LaunchUiTarget::ToolPanel(tab)) => {
                        if self.session_host.is_some() {
                            if !self.tool_panel_visible {
                                self.on_tool_toggle()?;
                            }
                            self.on_tool_tab(tab)?;
                        }
                    }
                    Some(actions::LaunchUiTarget::HeadlessTerminal) => {
                        if let Some(name) = self.session.as_ref().map(|s| s.target_name.clone()) {
                            self.ensure_terminal_window(&name)?;
                        }
                    }
                    Some(actions::LaunchUiTarget::Desktop) | None => {}
                }
                self.on_terminal_session_connected()?;
                should_sync_tools_after_negotiated = true;
            }
            // M3.2：被控端显示能力（首次入流与每次热切换后回传）→ 画质工具条
            if let SessionUpdate::DisplayConfig {
                width,
                height,
                fps,
                native_width,
                native_height,
                max_fps,
                presets,
                codec,
                supported_codecs,
                client_supports_hevc,
                advisory,
                display_width,
                display_height,
                display_hidpi,
                adaptive_reason,
                requested_width,
                requested_height,
                requested_fps,
                capture_backend,
                encoder_hardware,
                refinement_caps,
                ..
            } = &update
            {
                // 1× 非 HiDPI 被控端：未显式指定按设备方案时单次自动升至 2× 虚拟屏，否则选择器前置引导横幅
                let auto_upgraded = self
                    .window_mode
                    .set_display_hidpi(*display_hidpi, self.session.as_ref().map(|a| &a.handle));
                if auto_upgraded {
                    window_mode_ui_dirty = true;
                    window_mode_toasts.push(
                        "检测到远端为 1× 屏幕，窗口模式已自动切至 2× 虚拟屏以获得更清晰画面"
                            .to_string(),
                    );
                }
                tracing::info!(
                    "[session] DisplayConfig: {width}×{height}@{fps} codec={codec:?} supported={supported_codecs:?} client_supports_hevc={client_supports_hevc}"
                );
                let hold_rendered_codec = self
                    .quality
                    .codec_choice
                    .as_ref()
                    .filter(|c| {
                        c.v1_active
                            && c.switch_state
                                == rc_client_core::session_bridge::CodecChoiceUiState::PendingFrame
                    })
                    .and_then(|c| c.client_rendered_codec)
                    .map(|c| c.as_str().to_string());
                self.quality = sess::QualityState {
                    presets: presets.clone(),
                    width: *width,
                    height: *height,
                    fps: *fps,
                    max_fps: *max_fps,
                    native_width: *native_width,
                    native_height: *native_height,
                    // v0.2.9 Retina：预设是逻辑档位、流是物理像素；旧被控端这几项是 0
                    display_width: *display_width,
                    display_height: *display_height,
                    display_hidpi: *display_hidpi,
                    codec: hold_rendered_codec.or_else(|| codec.clone()),
                    supported_codecs: supported_codecs.clone(),
                    client_supports_hevc: *client_supports_hevc,
                    client_supports_av1: self.quality.client_supports_av1,
                    advisory: *advisory,
                    peer_supports_still_refinement: refinement_caps
                        .as_ref()
                        .map(|c| c.supported)
                        .or(self.quality.peer_supports_still_refinement),
                    peer_true_rgb_capture: refinement_caps
                        .as_ref()
                        .map(|c| c.true_rgb_capture)
                        .or(self.quality.peer_true_rgb_capture),
                    // DisplayConfig 不携带鼠标模式/显示器列表，保留现值
                    mouse_mode: self.quality.mouse_mode.clone(),
                    displays: self.quality.displays.clone(),
                    display_items: self.quality.display_items.clone(),
                    active_display_id: self.quality.active_display_id,
                    adaptive_reason: adaptive_reason.clone(),
                    requested_width: *requested_width,
                    requested_height: *requested_height,
                    requested_fps: *requested_fps,
                    capture_backend: capture_backend.clone(),
                    encoder_hardware: *encoder_hardware,
                    codec_choice: self.quality.codec_choice.clone(),
                };
                self.quality_fps_options = sess::fps_candidates(*max_fps);
                chrome_dirty = true;
                // 实际码流尺寸跟着 DisplayConfig 走：切屏或热切分辨率后输入映射不能再用旧值
                if *width > 0 && *height > 0 {
                    let video_changed =
                        self.session.as_ref().and_then(|s| s.video) != Some((*width, *height));
                    if video_changed {
                        self.release_pressed_input();
                        self.stage_sync.bump_stream_gen();
                    }
                    if let Some(active) = self.session.as_mut() {
                        active.video = Some((*width, *height));
                    }
                    self.sync_pointer_context();
                    self.sync_stage_rect();
                }
                if let Some(notice) = sess::adaptive_advisory_notice(&self.quality) {
                    if notice != self.session_adaptive_notice_key {
                        self.session_adaptive_notice_key = notice.clone();
                        let _ = self.show_session_toast(&notice);
                    }
                }
                // 流尺寸 / 帧率变了：自适应码率跟着重算
                self.sync_auto_bitrate()?;
                should_try_apply_saved_privacy = true;
            }
            // M3.3：鼠标模式回传 → 工具条选中态 + 舞台上的系统光标
            if let SessionUpdate::MouseModeState { mode } = &update {
                self.quality.mouse_mode = Some(mode.clone());
                chrome_dirty = true;
                cursor_dirty = true;
            }
            // 智能跟踪：被控端推来的光标形状（新形状才带位图）。先把它做成系统光标存着，
            // 指针换到那个形状时才拿得出来
            if let SessionUpdate::CursorShapeState { .. } = &update {
                self.remote_cursor = sess::RemoteCursor::from_update(&update);
                if let Some(cursor) = &self.remote_cursor {
                    crate::ui::cursor::remember_shape(cursor);
                }
                cursor_dirty = true;
            }
            // M3.8：显示器列表回传 → 顶部多屏选项卡与控制中心菜单
            if let SessionUpdate::DisplaysState {
                displays,
                active_display_id,
            } = &update
            {
                self.quality.displays = displays
                    .iter()
                    .map(|d| {
                        let tag = if d.is_virtual {
                            "（虚拟）"
                        } else if d.is_main {
                            "（主）"
                        } else {
                            ""
                        };
                        (d.id, format!("{} {}", d.name, tag))
                    })
                    .collect();
                self.quality.display_items = displays.clone();
                let display_changed = self.quality.active_display_id != 0
                    && *active_display_id != self.quality.active_display_id;
                self.quality.active_display_id = *active_display_id;
                chrome_dirty = true;
                if display_changed {
                    self.release_pressed_input();
                    self.stage_sync.bump_stream_gen();
                    self.sync_pointer_context();
                    self.sync_stage_rect();
                }
            }
            // S2 防窥模式回传状态（权威远端回执：仅刷新会话运行态，不反向覆盖本地 AppPrefs）
            if let SessionUpdate::PrivacyState {
                mode,
                preset,
                supported,
            } = &update
            {
                let norm_mode = sess::normalize_privacy_mode(mode);
                self.session_privacy_mode = norm_mode.to_string();
                if !preset.trim().is_empty() {
                    self.session_privacy_preset =
                        sess::normalize_privacy_preset(preset).to_string();
                }
                self.session_privacy_supported = *supported;
                chrome_dirty = true;
                if !*supported && norm_mode == "off" {
                    let _ = self.show_session_toast("被控端系统暂不支持物理防窥幕布");
                }
            }
            // S2 被控端静音状态回传
            if let SessionUpdate::HostMuteState { muted, supported } = &update {
                self.session_host_muted = *muted;
                chrome_dirty = true;
                if !*supported {
                    let _ = self.show_session_toast("被控端暂不支持远控静音控制");
                }
            }
            // 纯工具会话暂停状态 / 从纯工具原地热升级恢复桌面画面
            if let SessionUpdate::MediaState { paused } = &update {
                if let Some(active) = self.session.as_mut() {
                    active.tools_only = *paused;
                }
                if *paused {
                    self.host_screen_hint.reset();
                }
                chrome_dirty = true;
            }
            if let SessionUpdate::MediaResumed {
                backend,
                width,
                height,
                fps,
            } = &update
            {
                if let Some(active) = self.session.as_mut() {
                    active.tools_only = false;
                    active.video = Some((*width, *height));
                }
                if self.quality.width == 0 && *width > 0 {
                    self.quality.width = *width;
                }
                if self.quality.height == 0 && *height > 0 {
                    self.quality.height = *height;
                }
                if self.quality.fps == 0 && *fps > 0 {
                    self.quality.fps = *fps;
                }
                self.sync_auto_bitrate()?;
                self.stage_sync.bump_stream_gen();
                self.sync_pointer_context();
                // 纯工具会话原地热升级出画面：渲染器是这一刻新建的，舞台尺寸要补发
                self.sync_stage_rect();
                // 画面恢复：键盘锁定态再对齐一次（core v0.2.76），并按持久化静音偏好无条件恢复音频状态
                self.sync_lock_state_to_session();
                should_evaluate_auto_unlock = true;
                if let Some(active) = self.session.as_ref() {
                    active.handle.send(
                        rc_client_core::session_bridge::SessionCommand::SetAudioMuted {
                            muted: self.chrome.local_prefs.audio_muted,
                        },
                    );
                }
                let _ = self.sync_mute_button();
                let _ = self.sync_terminal_window_ui();
                let (
                    transport,
                    mtls_active,
                    watch_only,
                    local_ip,
                    remote_ip,
                    peer_cert_fingerprint,
                ) = match &self.session_view {
                    SessionView::Negotiated {
                        transport,
                        mtls_active,
                        watch_only,
                        local_ip,
                        remote_ip,
                        peer_cert_fingerprint,
                        ..
                    } => (
                        transport.clone(),
                        *mtls_active,
                        *watch_only,
                        local_ip.clone(),
                        remote_ip.clone(),
                        peer_cert_fingerprint.clone(),
                    ),
                    _ => (
                        "已连接".to_string(),
                        false,
                        self.session.as_ref().is_some_and(|s| s.watch_only),
                        None,
                        None,
                        None,
                    ),
                };
                self.session_view = SessionView::Negotiated {
                    width: *width,
                    height: *height,
                    fps: *fps,
                    backend: backend.clone(),
                    transport,
                    mtls_active,
                    watch_only,
                    local_ip,
                    remote_ip,
                    peer_cert_fingerprint,
                };
                should_try_apply_saved_privacy = true;
                chrome_dirty = true;
            }
            if let SessionUpdate::CodecChoiceState(snap) = &update {
                match snap.switch_state {
                    rc_client_core::session_bridge::CodecChoiceUiState::PendingHost => {
                        self.session_codec_feedback_key.clear();
                    }
                    rc_client_core::session_bridge::CodecChoiceUiState::PendingFrame => {
                        self.session_codec_feedback_key.clear();
                        // PendingFrame 仅在已有确认出画格式时保留已出画格式，不提前改为未出画的 host_actual_codec。
                        if let Some(rendered) = snap.client_rendered_codec {
                            self.quality.codec = Some(rendered.as_str().to_string());
                        }
                    }
                    _ => {
                        let effective =
                            snap.client_rendered_codec.unwrap_or(snap.host_actual_codec);
                        self.quality.codec = Some(effective.as_str().to_string());
                    }
                }
                self.quality.codec_choice = Some(snap.clone());
                chrome_dirty = true;
                if self
                    .find_opt::<windows::UI::Xaml::UIElement>("NetDetailPopoverOverlay")
                    .and_then(|e| e.Visibility().ok())
                    == Some(windows::UI::Xaml::Visibility::Visible)
                {
                    let _ = self.render_net_detail_popover();
                }
                if let Some((key, msg)) =
                    crate::biz::session_codec_choice::format_codec_choice_toast(snap)
                {
                    if key != self.session_codec_feedback_key {
                        self.session_codec_feedback_key = key;
                        let _ = self.show_session_toast(&msg);
                    }
                }
            }
            if let SessionUpdate::HostVersion(hv) = &update {
                self.on_remote_host_version(hv.clone())?;
            }
            if let SessionUpdate::RemoteUpdateStatus(prog) = &update {
                self.on_remote_update_status(prog.clone())?;
            }
            if matches!(update, SessionUpdate::Ended { .. }) {
                session_running = false;
                self.remote_update.reset_session();
                let _ = self.sync_remote_update_ui();
                self.host_screen_hint.reset();
                self.host_unlock_caps = None;
                self.desktop_unlock_in_flight = false;
                self.on_auto_unlock_session_ended();
                self.quality.codec_choice = None;
                self.quality.advisory = Default::default();
                self.session_codec_feedback_key.clear();
                self.initial_session_prefs_applied = false;
                self.session_privacy_mode = "off".to_string();
                self.session_privacy_supported = true;
                self.session_host_muted = false;
                self.quality.peer_supports_still_refinement = None;
                self.quality.peer_true_rgb_capture = None;
                self.unlock_privacy_default_init = false;
                self.privacy_image_op_seq = self.privacy_image_op_seq.wrapping_add(1);
                let _ = self.set_visible("PrivacyPreviewOverlay", false);
                let _ = self.set_visible("PrivacyModalOverlay", false);
                chrome_dirty = true;
            }
            // core 在 `Ended` 之前先给一条结构化的断开说明。被别的设备接管或被占用拒连的会话不自动重连
            if let SessionUpdate::Disconnected {
                preempted,
                busy_controlled,
                ..
            } = &update
            {
                self.session_preempted = *preempted;
                self.session_ended_busy_controlled = *busy_controlled;
                self.quality.codec_choice = None;
                self.quality.advisory = Default::default();
                self.session_codec_feedback_key.clear();
                chrome_dirty = true;
            }
            // 被控端锁屏 / 熄屏 / 无显示输出 → 采集挂起、没有画面，说明原因并同步 S2 安全盾锁屏解锁能力
            if let SessionUpdate::HostScreenState {
                locked,
                capture_suspended,
                login_window,
                username,
                supports_desktop_unlock,
                no_display_output,
                no_display_hint,
            } = &update
            {
                self.host_screen_hint.on_host_screen_state_detailed(
                    *locked,
                    *capture_suspended,
                    *no_display_output,
                    no_display_hint.as_deref(),
                    std::time::Instant::now(),
                );
                self.host_unlock_caps = Some(sess::HostUnlockCaps {
                    supports: *supports_desktop_unlock,
                    login_window: *login_window,
                    username: username.clone(),
                });
                self.record_auto_unlock_host_screen_state(
                    *locked,
                    *login_window,
                    *supports_desktop_unlock,
                    username.clone(),
                );
                should_evaluate_auto_unlock = true;
                if self
                    .find_opt::<UIElement>("SecurityPopoverOverlay")
                    .and_then(|e| e.Visibility().ok())
                    == Some(Visibility::Visible)
                {
                    let _ = self.sync_desktop_unlock_card();
                }
            }
            // core v0.2.66：远端虚拟屏创建 / 切换失败 → 仅当窗口模式处于虚拟屏方案时回退物理屏，其余全屏/无头场景直接展示原原因
            if let SessionUpdate::VirtualDisplayError { message } = &update {
                if self.window_mode.display_scheme()
                    == rc_client_core::display_ctrl::WindowDisplaySchemeMode::VirtualDisplay
                {
                    self.window_mode.mark_hidpi_auto_upgrade_done();
                    self.window_mode.set_display_scheme(
                        rc_client_core::display_ctrl::WindowDisplaySchemeMode::PhysicalScreen,
                    );
                    window_mode_ui_dirty = true;
                    self.show_session_toast(&format!(
                        "远端虚拟屏不可用，本次会话回退到物理屏：{message}"
                    ))?;
                } else {
                    self.show_session_toast(message)?;
                }
            }
            // core v0.2.63：远程密码解锁物理桌面的结果（被控端支持远程密码解锁时触发）
            if let SessionUpdate::DesktopUnlockResult {
                ok,
                already_unlocked,
                invalid_password,
                error,
                retry_after_secs,
            } = &update
            {
                self.on_desktop_unlock_result(
                    *ok,
                    *already_unlocked,
                    *invalid_password,
                    error.as_deref(),
                    *retry_after_secs,
                )?;
            }
            if let SessionUpdate::VerifySystemPasswordResult {
                ok,
                invalid_password,
                error,
                retry_after_secs,
            } = &update
            {
                self.on_verify_system_password_result(
                    *ok,
                    *invalid_password,
                    error.as_deref(),
                    *retry_after_secs,
                )?;
            }
            // M3.7 / S6：远端切换桌面 → 专用 8 次 25 秒全路径自动重连（不消耗常规 reconnect_attempts）
            if let SessionUpdate::SessionSwitching { reason } = &update {
                let target_id = self
                    .session
                    .as_ref()
                    .map(|s| s.target_id.clone())
                    .or_else(|| self.last_connect_target.as_ref().map(|(id, _)| id.clone()));
                if let Some(target_id) = target_id {
                    let watch_only = self
                        .session
                        .as_ref()
                        .map(|s| s.watch_only)
                        .or_else(|| self.last_connect_target.as_ref().map(|(_, w)| *w))
                        .unwrap_or(false);
                    let tools_only = self
                        .session
                        .as_ref()
                        .map(|s| s.tools_only)
                        .unwrap_or(self.last_connect_tools_only);
                    if let Some(sw) = self
                        .session_switch_reconnect
                        .as_mut()
                        .filter(|sw| sw.target_id == target_id)
                    {
                        sw.reason = reason.clone();
                    } else {
                        self.session_switch_reconnect =
                            Some(crate::biz::reconnect::SessionSwitchReconnect::begin(
                                target_id,
                                reason.clone(),
                                watch_only,
                                tools_only,
                            ));
                    }
                    if self.pending_reconnect_tick.is_none()
                        && !self.schedule_next_session_switch_attempt()
                    {
                        self.session_switch_reconnect = None;
                    }
                }
            }
            // M3.7 / S6：断线自动重连（优先走 SessionSwitching 8 次 25s 握手前重试，其余走常规 8 阶 ~49s 退避）
            if let SessionUpdate::Ended {
                reason,
                recoverable,
                ..
            } = &update
            {
                self.on_session_ended_reconnect(reason, *recoverable);
            }
            // 协商成功 → 重置常规与 SessionSwitching 重连计数并清空残留定时器
            if matches!(
                update,
                SessionUpdate::Negotiated { .. } | SessionUpdate::DisplayConfig { .. }
            ) {
                self.reconnect_attempts = 0;
                self.auto_reconnect_in_flight = false;
                self.reconnect_target = None;
                self.session_switch_reconnect = None;
                self.pending_reconnect_tick = None;
            }
            if matches!(update, SessionUpdate::TerminalLockState { .. }) {
                should_evaluate_auto_unlock = true;
            }
            // 若 SessionSwitching 重试已经安排了下一轮等待，保持 Connecting 视图不闪退成 Ended
            if !(matches!(update, SessionUpdate::Ended { .. })
                && self.session_switch_reconnect.is_some()
                && self.pending_reconnect_tick.is_some())
            {
                self.session_view = sess::view_state_of(&update, &self.session_view);
            }
        }
        // 在本拍所有 SessionUpdate 消费完毕并完成 session_view 迁移后，再判定是否自动补发已保存的防窥偏好与桌面自动解锁
        if should_try_apply_saved_privacy && session_running {
            self.apply_saved_session_prefs_if_ready()?;
        }
        if should_sync_tools_after_negotiated && session_running {
            let _ = self.sync_tool_actions();
            self.try_restore_saved_portmaps();
            if self.tool_panel_visible && self.tool_tab == 1 {
                self.maybe_fetch_initial_remote_dir();
            }
        }
        if should_evaluate_auto_unlock && session_running {
            self.evaluate_desktop_auto_unlock();
        }
        // 舞台上的系统光标：仅会话状态变化时才刷新顶栏与控制中心，避免高频光标推送打断菜单交互
        if cursor_dirty || self.session_view != view_before {
            self.sync_stage_cursor()?;
        }
        if self.session_view != view_before {
            chrome_dirty = true;
            if !should_sync_tools_after_negotiated {
                let _ = self.sync_tool_actions();
            }
        }
        if chrome_dirty || self.session_view != view_before {
            self.sync_pointer_context();
        }
        if chrome_dirty {
            self.sync_quality_menu()?;
            self.sync_session_timer()?;
            let _ = self.sync_window_mode_ui();
        } else if window_mode_ui_dirty {
            let _ = self.sync_window_mode_ui();
        }
        for msg in window_mode_toasts {
            let _ = self.show_session_toast(&msg);
        }

        // M3.7 / S6：到点触发自动重连（会话已结束且无在途拨号时启动新连接）。
        self.tick_pending_reconnect()?;
        // W3：会话运行态边沿跌落通知独立终端窗口（绝不销毁 TerminalWindow，保留画面与重连入口）
        let session_stopped_edge = self.term.last_session_running && !session_running;
        if session_stopped_edge {
            self.term.last_session_running = false;
            let will_reconnect = self.pending_reconnect_tick.is_some();
            let reason = match &self.session_view {
                SessionView::Ended(r) | SessionView::Connecting(r) => r.clone(),
                _ => "连接已断开".to_string(),
            };
            self.on_terminal_session_disconnected(&reason, will_reconnect)?;
        }
        // 断线且不再自动重连：直接断开会话并关掉会话窗口，不留「已断开 / 重新连接」面板。
        // 仍可恢复的断线走上面的自动重连，被占用或被接管这类不重连的会话同样直接退出。
        let close_ended_session = self.session.is_some()
            && !session_running
            && matches!(self.session_view, SessionView::Ended(_))
            && self.pending_reconnect_tick.is_none()
            && !self.manual_disconnect;
        if close_ended_session {
            self.stage_close_action(false)?;
        } else if self.session.is_some() {
            if !session_running
                && !matches!(self.session_view, SessionView::Ended(_))
                && self.pending_reconnect_tick.is_none()
            {
                self.session_view = SessionView::Ended("连接已结束".to_string());
            }
            self.apply_session_view();
            if hud_dirty {
                self.apply_hud();
            }
            // M4：仅会话仍在运行时排空工具通道事件，防止已结束会话的尾帧在边沿清理后倒灌。
            if session_running {
                self.drain_terminal_events();
                self.drain_file_events()?;
                self.finish_tools_render()?;
            }
            // 仅在 running → stopped 边沿执行一次清理，避免重连退避期每 50ms 重复重建 XAML 工具列表风暴。
            if session_stopped_edge {
                self.pending_launch_target = None;
                self.release_pressed_input();
                if self.pending_reconnect_tick.is_some() {
                    self.window_mode.on_reconnecting();
                } else {
                    self.window_mode.reset();
                }
                let _ = self.sync_window_mode_ui();
                self.sync_quality_menu()?;
                self.reset_tools_state();
                self.render_p2_session_bar()?;
                if self.page == Page::DeviceDetail {
                    self.render_p1()?;
                }
            }
        }
        // W3：独立终端窗口独立每拍驱动（不依赖 SessionWindow 或底层会话存活）
        self.terminal_tick()?;

        // 每约 1s 刷新一次 LAN 直连候选与 P2 局域网地址提示（代理模式 LAN 候选由 DrainSignalEvents 推送）。
        if self.tick.is_multiple_of(20) {
            if !self.proxy_mode {
                let codes = self
                    .runtime
                    .lan_peers()
                    .iter()
                    .filter_map(|peer| peer.device_id.clone())
                    .collect::<Vec<_>>();
                if codes != self.lan_codes {
                    self.lan_codes = codes;
                    self.render_devices()?;
                    if self.page == Page::DeviceDetail {
                        self.render_p1()?;
                    }
                    if self.page == Page::Favorites {
                        self.render_favorites()?;
                    }
                }
            }
            if self.page == Page::Assist {
                self.render_p2_lan_sub()?;
            }
        }
        Ok(())
    }

    /// 断开请求递增序号（用于抑制乱序返回的旧回调）。
    pub(crate) fn next_disconnect_seq(&mut self) -> u64 {
        self.host_banner_disconnect_seq = self.host_banner_disconnect_seq.wrapping_add(1).max(1);
        self.host_banner_disconnect_seq
    }

    fn handle_session_wallpaper(&mut self, data_url: &str) -> Result<()> {
        let Some((target_id, target_name)) = self
            .session
            .as_ref()
            .map(|s| (s.target_id.clone(), s.target_name.clone()))
            .filter(|(id, _)| !id.is_empty() && !id.contains(':'))
        else {
            return Ok(());
        };
        // 先在无锁路径完成图片解码与缩略图落盘，再用跨进程 RMW 合并写入 prefs.json，避免持锁阻塞或覆写并发变更
        let Some(bytes) = sess::parse_data_url_image(data_url) else {
            return Ok(());
        };
        let Ok(file) = app_prefs::save_device_wallpaper(
            &app_prefs::default_wallpapers_dir(),
            &target_id,
            &bytes,
        ) else {
            return Ok(());
        };
        let fallback = self.prefs.lock().unwrap().clone();
        match super::app::pages::settings_page::update_default_prefs_locked(&fallback, |disk| {
            sess::record_device_wallpaper_snapshot(disk, &target_id, Some(&target_name), &file);
        }) {
            Ok(merged) => {
                *self.prefs.lock().unwrap() = merged;
            }
            Err(err) => {
                tracing::warn!("[wallpaper] 保存设备壁纸偏好失败：{err}");
                let mut prefs = self.prefs.lock().unwrap();
                sess::record_device_wallpaper_snapshot(
                    &mut prefs,
                    &target_id,
                    Some(&target_name),
                    &file,
                );
            }
        }
        self.p1_wallpaper_key = None;
        if self.page == Page::DeviceDetail
            && self.p1_device_id.as_deref() == Some(target_id.as_str())
        {
            self.render_p1()?;
        }
        Ok(())
    }

    pub(crate) fn current_signal_cursor(&self) -> (u64, u64) {
        if self.proxy_mode {
            (self.proxy_view.signal_epoch, self.proxy_view.events_seq)
        } else {
            (self.runtime.generation(), self.standalone_events_seq)
        }
    }

    pub(crate) fn next_devices_refresh_gen(&mut self) -> u64 {
        self.devices_refresh_gen = self.devices_refresh_gen.saturating_add(1);
        self.devices_refresh_gen
    }

    pub(crate) fn invalidate_in_flight_devices_refresh(&mut self) {
        let next = self.next_devices_refresh_gen();
        self.last_applied_devices_gen = next;
    }

    pub(crate) fn reset_standalone_signal_deltas(&mut self) {
        self.standalone_events_seq = 0;
        self.standalone_deltas.clear();
    }

    fn record_standalone_delta(&mut self, delta: StandaloneSignalDelta) {
        self.standalone_events_seq = self.standalone_events_seq.saturating_add(1);
        if self.standalone_deltas.len() >= 128 {
            self.standalone_deltas.pop_front();
        }
        self.standalone_deltas
            .push_back((self.standalone_events_seq, delta));
    }

    fn sync_signal_from_prefs(&mut self) {
        self.sync_standalone_signal_token_hooks();
        let (allow_remote_assist, upnp_enabled, allow_wol) = {
            let prefs = self.prefs.lock().unwrap();
            (
                prefs.allow_remote_assist,
                prefs.upnp_enabled,
                prefs.allow_wol,
            )
        };
        let host_enabled = rc_appcore::agent_state::AgentState::load().host_enabled;
        if let Err(err) = self.runtime.sync_with_full_options(
            allow_remote_assist,
            host_enabled,
            upnp_enabled,
            allow_wol,
        ) {
            let _ = self.label("AssistError", &format!("信令重启失败：{err}"));
        }
        self.reset_standalone_signal_deltas();
        self.runtime
            .set_lan_local_device_id(self.auth.server_config().cached_device_id);
        self.sync_lan_advertising();
        self.sync_host_signal_client();
    }

    fn assist_refresh_device_id(&mut self) -> Result<()> {
        if self.effective_host_session_active() {
            return self.show_toast("当前正处于被控会话中，请先断开连接后再更换设备 ID");
        }
        if !self.proxy_mode {
            self.assist_refresh_restore_host =
                self.host_rt.handle.is_some() || self.host_start_cancel.is_some();
            self.cancel_host_start_if_any();
            self.host_rt.clear_allow_owner_control_override();
            self.host_rt.stop();
            self.sync_lan_advertising();
            self.runtime.stop();
        }
        self.set_busy(true)?;
        let req_gen = self.next_devices_refresh_gen();
        let (base_signal_epoch, base_events_seq) = self.current_signal_cursor();
        let manager = self.auth.manager();
        let server_path = self.auth.server_path();
        let proxy_mode = self.proxy_mode;
        let events = self.sender();
        thread::spawn(move || {
            let res = auth::refresh_device_id_unified(&manager, &server_path, proxy_mode);
            events.send(Event::AssistRefreshIdFinished(
                res,
                req_gen,
                base_signal_epoch,
                base_events_seq,
            ));
        });
        Ok(())
    }

    fn on_click(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Login => self.start_login(),
            Action::OpenServerSettings => {
                self.open_gate_server_view(self.auth.server_config().is_configured())
            }
            Action::GateProbe => self.start_gate_probe(),
            Action::GateAdvToggle => {
                self.gate_adv_open = !self.gate_adv_open;
                self.set_visible("GateAdvPanel", self.gate_adv_open)
            }
            Action::GateInputChanged => self.invalidate_gate_probe(),
            Action::NetworkOriginEdited => self.invalidate_network_probe(),
            Action::GateAuthTab(register) => self.set_gate_auth_mode(register),
            Action::GateRegister => self.start_register(),
            Action::GateForcePasswordSubmit => self.start_forced_password_change(),
            Action::GateForcePasswordLogout => self.do_logout(),
            Action::SidebarGroupToggle(assist) => self.toggle_sidebar_group(assist),
            Action::SidebarSelectDevice(id) => self.select_p1_device(&id),
            Action::BannerExpandToggle => {
                self.host_banner_expanded = !self.host_banner_expanded;
                self.render_host_banner()
            }
            Action::BannerDisconnectSession(sid) => {
                if self.host_banner_disconnect_busy {
                    return Ok(());
                }
                let seq = self.next_disconnect_seq();
                self.host_banner_disconnect_busy = true;
                self.controller_fallback_tick = Some(self.tick + 30);
                self.render_host_banner()?;
                if self.proxy_mode {
                    let events = self.sender();
                    thread::spawn(move || {
                        let res =
                            crate::biz::agent_proxy::proxy_disconnect_local_controllers(Some(&sid));
                        events.send(Event::LocalHostDisconnectFinished(seq, res));
                    });
                } else {
                    self.host_rt.disconnect_controller(Some(&sid));
                }
                Ok(())
            }
            Action::UpdateRestartNow => {
                self.set_visible("UpdateRestartBanner", false)?;
                self.show_toast("请退出并重新启动应用以完成版本切换")
            }
            Action::UpdateRestartDismiss => self.set_visible("UpdateRestartBanner", false),
            Action::UiErrorBannerDismiss => self.dismiss_ui_error_banner(),
            Action::UiErrorBannerTrigger => self.on_ui_error_action(true),
            Action::NoticeErrorTrigger => self.on_ui_error_action(false),
            Action::PlaceholderToast(msg) => self.show_toast(msg),
            Action::WolWake(target) => {
                // #7 远程开机：经信令转发（本机没有目标 MAC），阻塞请求放后台线程
                self.wol_inflight.insert(target.clone());
                if self.page == Page::DeviceDetail {
                    let _ = self.render_p1();
                }
                self.label("DevicesStatus", "正在发送唤醒请求…")?;
                self.set_visible("DevicesStatus", true)?;
                let proxy_mode = self.proxy_mode;
                let runtime = Arc::clone(&self.runtime);
                let events = self.sender();
                thread::spawn(move || {
                    let result = if proxy_mode {
                        crate::biz::agent_proxy::proxy_request_wol(
                            &target,
                            rc_appcore::signal_runtime::WOL_TIMEOUT,
                        )
                    } else {
                        runtime.request_wol(&target, rc_appcore::signal_runtime::WOL_TIMEOUT)
                    };
                    events.send(Event::WolFinished(target, result));
                });
                Ok(())
            }
            Action::BackToLogin => {
                self.set_busy(false)?;
                self.show_login_form("")?;
                self.refresh_auth_config_async();
                Ok(())
            }
            Action::SaveServer => self.save_server_settings(false),
            Action::ProbeServer => self.save_server_settings(true),
            Action::Logout => {
                if self.logged_in {
                    self.do_logout()?;
                } else {
                    self.show_login_form("")?;
                }
                Ok(())
            }
            Action::RefreshDevices => {
                if self.logged_in {
                    self.set_busy(true)?;
                    self.devices_refreshing = true;
                    let req_gen = self.next_devices_refresh_gen();
                    let (base_signal_epoch, base_events_seq) = self.current_signal_cursor();
                    let manager = self.auth.manager();
                    let events = self.sender();
                    thread::spawn(move || {
                        events.send(Event::DevicesFinished(
                            auth::list_my_devices(&manager),
                            req_gen,
                            base_signal_epoch,
                            base_events_seq,
                        ));
                    });
                }
                Ok(())
            }
            Action::Nav(page) => {
                if page == Page::Devices {
                    self.sidebar_selected_device = None;
                }
                self.page = page;
                self.show_page(page)
            }
            Action::CopyId => {
                // 「复制并分享」：兼容三档验证方式与局域网直连地址
                let lan = self.local_lan_listen_addr();
                if let Some(id) = self.auth.server_config().cached_device_id {
                    let mut text = match self.host_verify_mode {
                        Some(HostVerifyUiMode::TempCode) | None => {
                            rc_appcore::share_code::share_text(&id, self.effective_host_temp_code())
                        }
                        Some(HostVerifyUiMode::CustomPassword) => format!(
                            "设备码：{}\n验证方式：自定义密码",
                            rc_client_core::server_config::format_device_id(&id)
                        ),
                        Some(HostVerifyUiMode::ApprovalOnly) => format!(
                            "设备码：{}\n验证方式：无密码（机主审批）",
                            rc_client_core::server_config::format_device_id(&id)
                        ),
                    };
                    if let Some(addr) = lan {
                        text.push_str(&format!("\n局域网：{addr}"));
                    }
                    copy_to_clipboard(&text);
                    self.show_toast("已复制本机连接信息")?;
                } else if let Some(addr) = lan {
                    copy_to_clipboard(&addr);
                    self.show_toast("已复制局域网直连地址")?;
                } else {
                    self.show_toast("本机设备码尚未分配")?;
                }
                Ok(())
            }
            Action::DeviceSearch(text) => {
                self.device_filter = text;
                self.render_devices()
            }
            Action::AssistToggled(on) => self.set_allow_remote_assist_enabled(on),
            Action::AdvancedToggle => {
                let visible = self.peer_advanced_visible();
                self.set_visible("PeerAdvancedRow", !visible)
            }
            Action::HistoryTabFav(fav) => {
                self.history_tab_fav = fav;
                self.render_history()?;
                // 列表内容换了：新的那一组淡入
                self.play_enter("HistoryListHost");
                Ok(())
            }
            Action::DeviceConnect(code) => {
                self.pending_launch_target = None;
                self.start_session(&code)
            }
            Action::DeviceInfo(device_id) => self.open_device_info(&device_id),
            Action::DeviceDisconnect(device_id) => self.disconnect_device_control(&device_id),
            Action::TakeoverConfirm => {
                // 先取出来：`close_modal` 会把接管意图连同待打开目标一起清掉
                let target = self.takeover_target.take();
                let watch_override = self.takeover_watch_only.take();
                let launch_target = self
                    .pending_launch_target
                    .take()
                    .unwrap_or(actions::LaunchUiTarget::Desktop);
                self.close_modal()?;
                match target {
                    Some(code) => {
                        self.session_switch_reconnect = None;
                        self.pending_reconnect_tick = None;
                        self.pending_launch_target = Some(launch_target);
                        let tools_only = launch_target != actions::LaunchUiTarget::Desktop;
                        self.launch_session_with_options(
                            &code,
                            true,
                            watch_override,
                            tools_only,
                            launch_target,
                        )
                    }
                    None => Ok(()),
                }
            }
            Action::TakeoverCancel => self.close_modal(),
            Action::ConnectSubmit => {
                let text = self.find::<TextBox>("PeerCodeBox")?.Text()?.to_string();
                self.pending_launch_target = None;
                match rc_client_core::model::parse_connect_input(&text) {
                    Ok(rc_client_core::model::ConnectTarget::DeviceId(digits)) => {
                        self.start_session(&digits)
                    }
                    Ok(rc_client_core::model::ConnectTarget::Direct(_)) | Err(_) => {
                        let msg = rc_appcore::auth_text::ui_error_text(
                            &rc_appcore::auth_text::validation_ui_error(
                                "仅支持通过 9 位设备码建立 mTLS 加密连接",
                            ),
                        );
                        self.label("AssistError", &msg)
                    }
                }
            }
            Action::SessionDisconnect => {
                let _ = self.dismiss_session_popovers();
                self.stage_close_action(true)
            }
            Action::SessionWindowClose => {
                let _ = self.dismiss_session_popovers();
                if self.should_downgrade_session_to_headless() {
                    self.downgrade_session_to_headless()
                } else {
                    self.stage_close_action(true)
                }
            }
            Action::SessionReconnect => self.trigger_stage_reconnect(None),
            Action::StreamSettingPicked(setting, index) => {
                self.on_stream_setting_picked(setting, index)
            }
            Action::ToolToggle => self.on_tool_toggle(),
            Action::ToolTab(tab) => self.on_tool_tab(tab),
            Action::ToolTabUnchecked(tab) => self.on_tool_tab_unchecked(tab),
            Action::TerminalToBottom => {
                self.terminal.scroll_to_bottom();
                self.terminal_dirty = true;
                Ok(())
            }
            Action::FileUploadPick => self.on_file_upload_pick(),
            Action::FileDownloadPick => self.on_file_download_pick(),
            Action::FileDirUp => self.on_file_dir_up(),
            Action::FileDirRefresh => self.on_file_dir_refresh(),
            Action::FileDirOpen(path) => self.on_file_dir_open(path),
            Action::FileEntryDownload(path) => self.on_file_entry_download(path),
            Action::FileMkdirOpen => self.on_file_mkdir_open(),
            Action::FileRenameOpen(path, name) => self.on_file_rename_open(path, name),
            Action::FileDeleteAsk(path, name) => self.on_file_delete_ask(path, name),
            Action::FileDeleteConfirm => self.on_file_delete_confirm(),
            Action::FileDeleteCancel => self.on_file_delete_cancel(),
            Action::FileClearFinished => self.on_file_clear_finished(),
            Action::TransferCancel(id) => self.on_transfer_cancel(id),
            Action::PortmapAdd => self.on_portmap_add(),
            Action::PortmapRule(id, op) => self.on_portmap_rule(id, op),
            Action::PromptOk => self.on_prompt_ok(),
            Action::CheckUpdate => self.on_check_update(),
            Action::ProxyApply => self.on_proxy_apply(),
            Action::ProxyModeChanged => self.sync_proxy_mode_ui(),
            Action::FileTransferToggled(on) => {
                // v0.2.2 工具权限门控：先记住期望值（下次启动被控服务时生效），
                // 被控服务已在运行则同时热切换
                let saved = self.on_security_toggle(
                    "FileTransferToggle",
                    |prefs: &mut rc_client_core::app_prefs::AppPrefs| {
                        prefs.allow_assist_file_transfer = on;
                        Ok(())
                    },
                    "已保存安全设置",
                )?;
                if saved {
                    self.allow_file_transfer = on;
                    if !self.proxy_mode {
                        if let Some(handle) = self.host_rt.handle.as_ref() {
                            handle.set_allow_assist_file_transfer(on);
                        }
                    }
                }
                Ok(())
            }
            Action::HostToggle(on) => self.on_host_toggle(on),
            Action::HostApprove => self.on_host_approval(true),
            Action::HostReject => self.on_host_approval(false),
            Action::PromptCancel => self.on_prompt_cancel(),
            Action::SessionFullscreen => {
                let _ = self.dismiss_session_popovers();
                self.toggle_session_fullscreen();
                self.sync_session_window_buttons()?;
                self.sync_quality_menu()
            }
            Action::SessionMuteClicked => self.on_session_mute_clicked(),
            Action::SessionMinimize => self.session_window_command(SC_MINIMIZE as usize),
            Action::SessionToggleMaximize => {
                // 按窗口此刻的真实状态二选一：用户也可能是双击标题栏、Win + 方向键改的
                let maximized = self
                    .session_host
                    .as_ref()
                    .is_some_and(|host| host.is_maximized());
                self.session_window_command(if maximized {
                    SC_RESTORE as usize
                } else {
                    SC_MAXIMIZE as usize
                })
            }
            Action::DeviceToggleFav(device_id) => {
                self.history.lock().unwrap().toggle_favorite(&device_id);
                self.persist_history()?;
                self.render_devices()?;
                // 从收藏页取消收藏时，该行要立刻从列表移除
                if self.page == Page::Favorites {
                    self.render_favorites()?;
                }
                self.render_history()
            }
            Action::DeviceRename(device_id) => {
                // 浮层输入（原 prompt_text stub 返回 None 导致功能不可用）
                self.rename_target = Some(device_id);
                if let Some(box_) =
                    self.find_opt::<windows::UI::Xaml::Controls::TextBox>("RenamePromptInput")
                {
                    let _ = box_.SetText(HSTRING::new());
                }
                self.set_visible("RenamePromptOverlay", true)
            }
            Action::RenamePromptOk => {
                let value = self.text_of("RenamePromptInput");
                self.set_visible("RenamePromptOverlay", false)?;
                if let Some(device_id) = self.rename_target.take() {
                    let alias = value.trim().to_string();
                    if !alias.is_empty() {
                        self.set_busy(true)?;
                        let manager = self.auth.manager();
                        let events = self.sender();
                        thread::spawn(move || {
                            let result = auth::rename_device(&manager, &device_id, &alias);
                            events.send(Event::DeviceActionFinished(result));
                        });
                    }
                }
                Ok(())
            }
            Action::AutoStartToggled(on) => {
                // 过滤程序回填 `set_switch_on` 产生的 `Toggled` 回声，彻底防止 UAC 弹窗风暴
                if on == self.autostart_running {
                    return Ok(());
                }
                if self.is_vdd_op_busy() {
                    let _ = self.set_switch_on("AutoStartToggle", self.autostart_running);
                    return self
                        .show_toast("正在安装或卸载虚拟显示器驱动，请等待完成后再切换后台服务");
                }
                self.autostart_probe_gen = self.autostart_probe_gen.wrapping_add(1).max(1);
                self.handoff_in_flight = true;
                let events = self.sender();
                let manager = self.auth.manager();
                let server_path = self.auth.server_path();
                let proxy_mode = self.proxy_mode;
                let handoff_paused = Arc::clone(&self.handoff_paused);
                self.set_busy(true)?;
                thread::spawn(move || {
                    let result = crate::biz::autostart::set_enabled_with_handoff(
                        on,
                        &manager,
                        &server_path,
                        proxy_mode,
                        handoff_paused,
                    )
                    .map_err(|err| {
                        let actual_running = crate::biz::autostart::daemon_reachable();
                        (err, actual_running)
                    });
                    events.send(Event::AutoStartFinished(result));
                });
                Ok(())
            }
            Action::RenamePromptCancel => {
                self.rename_target = None;
                self.set_visible("RenamePromptOverlay", false)
            }
            Action::DeviceUnbind(device_id) => self.open_remove_confirm(&device_id),
            Action::RecentDelete(device_id) => {
                self.history.lock().unwrap().remove_recent(&device_id);
                self.persist_history()?;
                self.render_history()
            }
            Action::RecentConnect(code) => self.prefill_connect(&code),
            Action::SettingsTab(index) => {
                self.apply_settings_tab(index)?;
                Ok(())
            }
            // ===== 标题栏与弹窗（流程在 pages/chrome.rs） =====
            Action::OpenAccount => self.on_open_account(),
            Action::OpenChangePassword => self.on_open_change_password(),
            Action::ChangePasswordSubmit => self.on_change_password_submit(),
            Action::ChangePasswordCancel => self.on_open_account(),
            Action::OpenAbout => self.on_open_about(),
            Action::OpenFeedback | Action::OpenIssues => {
                self.close_modal()?;
                self.open_url(crate::biz::update_check::ISSUES_URL)
            }
            Action::OpenRepo => {
                self.close_modal()?;
                self.open_url(crate::biz::update_check::REPO_URL)
            }
            Action::OpenUpdate => self.on_open_update(),
            Action::UpdateRetry => self.on_check_update(),
            Action::UpdateDownload => self.on_start_self_update(),
            Action::UpdateCancel => self.on_cancel_self_update(),
            Action::UpdateOpenPage => self.open_update_link(false),
            Action::OpenExternalUrl(url) => {
                if let Some(safe) = crate::ui::markdown::is_safe_https_url(&url) {
                    self.open_url(&safe)
                } else {
                    tracing::warn!("[ui] 拒绝打开未通过安全校验的外链");
                    Ok(())
                }
            }
            Action::UpdateAutoCheckToggled(on) => self.on_update_auto_check_toggled(on),
            // 关弹窗：安全解锁框需提示锁定；更新下载或安装中不允许关闭弹窗
            Action::ModalClose => match self.chrome.modal {
                Some(pages::chrome::Modal::LockUnlock) => self.on_lock_dialog_dismissed(),
                Some(pages::chrome::Modal::Update) if self.chrome.is_update_busy() => Ok(()),
                Some(pages::chrome::Modal::HostPowerConfirm) => {
                    self.on_host_power_confirm_decision(false)
                }
                // 冲突弹窗被 × / 遮罩关掉 = 全部跳过（失败记录保留，可从队列看到原因）
                Some(pages::chrome::Modal::TransferConflict) => {
                    self.conflict_queue.clear();
                    self.close_modal()
                }
                Some(pages::chrome::Modal::Notice) => {
                    self.chrome.notice_error_action = None;
                    self.chrome.notice_error_copy_text.clear();
                    self.close_modal()
                }
                _ => self.close_modal(),
            },
            Action::TransferConflictDecide(kind) => self.on_transfer_conflict_decide(kind),
            // ===== 客户端安全锁定（流程在 pages/client_lock.rs） =====
            Action::OpenSecurityLock => self.on_open_security_lock(),
            Action::OpenLockSettings => self.on_open_lock_settings(),
            Action::LockSetupSubmit => self.on_lock_setup_submit(),
            Action::LockSetupCancel => self.close_modal(),
            Action::LockUnlockSubmit => self.on_lock_unlock_submit(),
            Action::LockRecoverLogout => self.on_lock_recover_logout(),
            Action::LockAutoAssistToggled(on) => self.on_lock_auto_assist_toggled(on),
            Action::LockAutoStartToggled(on) => self.on_lock_auto_start_toggled(on),
            // 设置页「允许远程唤醒本机」与远程电源控制开关
            Action::WolToggled(on) => self.on_wol_toggled(on),
            Action::RemotePowerToggled(on) => self.on_remote_power_toggled(on),
            Action::RemotePowerConfirmToggled(on) => self.on_remote_power_confirm_toggled(on),
            Action::PowerConfirmSubmit => self.on_power_confirm_submit(),
            Action::PowerConfirmCancel => self.close_modal(),
            Action::PowerCountdownCancel => self.on_power_countdown_cancel(),
            Action::HostPowerConfirmNow => self.on_host_power_confirm_decision(true),
            Action::HostPowerConfirmCancel => self.on_host_power_confirm_decision(false),
            Action::ToggleHostCodeVisibility => self.on_toggle_host_code_visibility(),
            // 验证方式旁边的齿轮：去设置页的「安全」tab 改自定义密码
            Action::OpenVerifySettings => {
                self.show_page(Page::Settings)?;
                self.apply_settings_tab(1)
            }
            Action::QualityChanged => {
                let index = self.combo_index("QualityBox").unwrap_or(0);
                let preset = sess::BITRATE_PRESETS[index % sess::BITRATE_PRESETS.len()];
                if self.prefs.lock().unwrap().bitrate_preset == preset.name {
                    return Ok(());
                }
                self.save_prefs_patch(|prefs| {
                    prefs.apply_stream_patch(rc_client_core::app_prefs::StreamPrefsPatch {
                        bitrate_preset: Some(preset.name.to_string()),
                        ..Default::default()
                    })
                })?;
                let saved_still = self.prefs.lock().unwrap().still_refinement_enabled;
                let _ = self.set_refine_toggle_silently(saved_still);
                Ok(())
            }
            // 设置页「日志」
            Action::LogToggled(on) => self.on_log_toggled(on),
            Action::DebugLogToggled(on) => self.on_debug_log_toggled(on),
            Action::LogLevelChanged => self.on_log_level_changed(),
            Action::LogRetentionChanged => self.on_log_retention_changed(),
            Action::OpenLogDir => self.on_open_log_dir(),
            Action::ExportLog => self.on_export_log(),
            Action::ClearLog => self.on_clear_log(),
            Action::HudToggled(on) => {
                if on == self.prefs.lock().unwrap().show_hud {
                    return Ok(());
                }
                self.save_prefs_patch(|prefs| {
                    prefs.apply_stream_patch(rc_client_core::app_prefs::StreamPrefsPatch {
                        show_hud: Some(on),
                        ..Default::default()
                    })
                })?;
                self.apply_hud();
                self.sync_quality_menu()
            }
            // 「静止画面无损文字锐化」：记进偏好，会话中当场开关（core v0.2.17）
            Action::RefineToggled(on) => self.on_refine_toggled(on),
            Action::LockOnExitToggled(on) => self
                .on_security_toggle(
                    "LockOnExitToggle",
                    |prefs| {
                        prefs.apply_stream_patch(rc_client_core::app_prefs::StreamPrefsPatch {
                            lock_on_exit: Some(on),
                            ..Default::default()
                        })
                    },
                    "已保存安全设置",
                )
                .map(|_| ()),
            Action::HostVerifyModeChanged => self.on_host_verify_mode(),
            Action::HostVerifySave => self.on_host_verify_save(),
            Action::HostRotateCode => self.on_host_rotate_code(),
            Action::CertRenew => self.on_cert_renew(),
            Action::BannerDisconnect => {
                if self.host_banner_disconnect_busy {
                    return Ok(());
                }
                self.host_banner_disconnect_busy = true;
                self.controller_fallback_tick = Some(self.tick + 30);
                self.render_host_banner()?;
                let local = self.local_device_id();
                self.disconnect_device_control(&local)
            }
            Action::P1BannerToggle => {
                self.p1_banner_expanded = !self.p1_banner_expanded;
                self.render_p1()
            }
            Action::P1DisconnectAll => {
                if self.p1_disconnect_busy {
                    return Ok(());
                }
                if let Some(target) = self.p1_device_id.clone() {
                    if self.session.as_ref().is_some_and(|s| s.target_id == target) {
                        self.stage_close_action(false)?;
                    }
                    self.disconnect_p1_controller(&target, None, None)
                } else {
                    Ok(())
                }
            }
            Action::P1DisconnectController(did, cid, sid) => {
                if self.p1_disconnect_busy {
                    return Ok(());
                }
                self.disconnect_p1_controller(&did, Some(&cid), Some(&sid))
            }
            Action::P1EnterDesktop => {
                self.pending_launch_target = None;
                if let Some(target) = self.p1_device_id.clone() {
                    self.start_session(&target)
                } else {
                    Ok(())
                }
            }
            Action::P1WolWake => {
                if let Some(target) = self.p1_device_id.clone() {
                    self.on_click(Action::WolWake(target))
                } else {
                    Ok(())
                }
            }
            Action::OpenMoreTools => {
                if let Some(target) = self.p1_device_id.clone() {
                    self.open_more_tools(&target)
                } else {
                    Ok(())
                }
            }
            Action::MoreToolsPick(idx) => {
                // 排序模式下整行处于可点状态（为了上移 / 下移），行体点击不触发工具
                if self.chrome.more_tools_reorder {
                    return Ok(());
                }
                let target = self.more_tools_target.clone();
                self.close_modal()?;
                let Some(id) = target else {
                    return Ok(());
                };
                // 行号即 MORE_TOOLS 里的顺序（单测守着它与持久化的键一致）
                match pages::chrome::MORE_TOOLS.get(idx as usize) {
                    Some(spec) => self.run_more_tool(&id, spec.key),
                    None => Ok(()),
                }
            }
            Action::P1DeviceInfo => {
                if let Some(target) = self.p1_device_id.clone() {
                    self.open_device_info(&target)
                } else {
                    Ok(())
                }
            }
            Action::P1DeviceRename => {
                if let Some(target) = self.p1_device_id.clone() {
                    self.on_click(Action::DeviceRename(target))
                } else {
                    Ok(())
                }
            }
            Action::P1DeviceRemoveAsk => {
                if let Some(target) = self.p1_device_id.clone() {
                    self.open_remove_confirm(&target)
                } else {
                    Ok(())
                }
            }
            Action::P1TitleMenu => Ok(()),
            Action::P1ToolbarSlot(i) => {
                // 槽位内容 = 排序前四名（与 Toolbar::sync 同一份计划）；能不能用沿用
                // 同一条规则再核一遍——按钮置灰时即使收到了点击也不执行
                let Some(target) = self.p1_device_id.clone() else {
                    return Ok(());
                };
                let Some(key) = self.ordered_more_tools().get(i).cloned() else {
                    return Ok(());
                };
                if !pages::chrome::more_tool_enabled(&key, self.chrome.more_tools_ctx) {
                    return Ok(());
                }
                self.run_more_tool(&target, &key)
            }
            Action::MoreToolsReorderToggle => {
                self.chrome.more_tools_reorder = !self.chrome.more_tools_reorder;
                // 进出排序模式都重排一次列表（排序键顺序可能已经变了）
                self.reorder_more_tools_list()?;
                self.sync_more_tools_reorder_mode()?;
                Ok(())
            }
            Action::MoreToolMove(key, up) => {
                self.move_more_tool(&key, up)?;
                self.chrome.local_prefs.more_tools_order = self.ordered_more_tools();
                self.save_local_prefs()?;
                self.reorder_more_tools_list()?;
                self.sync_p1_toolbar_order();
                Ok(())
            }
            Action::MoreToolsClose => self.close_modal(),
            Action::DeviceInfoCopy => {
                let text = self
                    .chrome
                    .device_info_copy_text
                    .clone()
                    .unwrap_or_default();
                if !text.is_empty() {
                    copy_to_clipboard(&text);
                    self.show_toast("已复制设备信息")?;
                }
                Ok(())
            }
            Action::FocusSessionWindow => self.focus_session_window(),
            Action::P3GroupToggle(mobile) => self.toggle_p3_group(mobile),
            Action::DeviceOpenTool(id, tab) => self.start_tool_for_device(&id, tab),
            Action::DeviceInfoRename => {
                let target = self.device_info_target.clone();
                self.close_modal()?;
                if let Some(id) = target {
                    self.on_click(Action::DeviceRename(id))?;
                }
                Ok(())
            }
            Action::DeviceInfoRemove => {
                let target = self.device_info_target.clone();
                self.close_modal()?;
                if let Some(id) = target {
                    self.open_remove_confirm(&id)?;
                }
                Ok(())
            }
            Action::RemoveDeviceConfirm => {
                let target = self.remove_target.clone();
                self.close_modal()?;
                if let Some(device_id) = target {
                    if self.p1_device_id.as_deref() == Some(device_id.as_str()) {
                        self.p1_device_id = None;
                        self.sidebar_selected_device = None;
                        self.page = Page::Devices;
                        let _ = self.show_page(Page::Devices);
                    }
                    self.set_busy(true)?;
                    let manager = self.auth.manager();
                    let events = self.sender();
                    thread::spawn(move || {
                        let result = auth::remove_device(&manager, &device_id);
                        events.send(Event::DeviceRemoved(device_id, result));
                    });
                }
                Ok(())
            }
            Action::AssistRefreshId => self.assist_refresh_device_id(),
            Action::P2SessionTool(tab) => {
                let target = self.session.as_ref().map(|s| s.target_id.clone());
                if let Some(id) = target {
                    self.start_tool_for_device(&id, tab)
                } else {
                    Ok(())
                }
            }
            Action::SessionShieldToggle => {
                self.toggle_session_popover("SecurityPopoverOverlay")?;
                self.sync_desktop_unlock_card()?;
                self.sync_remote_update_ui()
            }
            Action::SessionRemoteUpdateTrigger => self.on_session_remote_update_action(),
            Action::SessionRemoteUpdateCancel => self.on_session_remote_update_cancel(),
            Action::SessionNetToggle => self.toggle_session_popover("NetDetailPopoverOverlay"),
            Action::SessionPopoversDismiss => self.dismiss_session_popovers(),
            Action::SessionControlCenterToggle => {
                self.toggle_session_popover("ControlCenterPopoverOverlay")
            }
            Action::SessionControlCenterOpenTab(tab) => self.open_control_center_tab(tab),
            Action::SessionControlCenterSelectTab(tab) => {
                self.ctrl_center_tab = tab;
                self.render_control_center()
            }
            Action::SessionMuteToggle => {
                let next = !self.chrome.local_prefs.audio_muted;
                self.set_audio_muted(next)?;
                self.show_session_toast(if next {
                    "已静音远端声音"
                } else {
                    "已开启远端声音播放"
                })
            }
            Action::SessionAddVirtualDisplay => {
                if let Some(active) = self.session.as_ref() {
                    if active.watch_only {
                        return self.show_session_toast("观看模式下不可创建虚拟显示器");
                    }
                    let width = if self.quality.display_width > 0 {
                        self.quality.display_width
                    } else {
                        self.quality.width.max(1920)
                    };
                    let height = if self.quality.display_height > 0 {
                        self.quality.display_height
                    } else {
                        self.quality.height.max(1080)
                    };
                    active.handle.send_display_ctrl(
                        rc_client_core::display_ctrl::DisplayControlMsg::CreateVirtualDisplay {
                            width,
                            height,
                            hidpi: self.quality.display_hidpi,
                        },
                    );
                    self.show_session_toast("正在创建虚拟显示器…")?;
                }
                Ok(())
            }
            Action::SessionSwitchDisplay(display_id) => {
                if let Some(active) = self.session.as_ref() {
                    if display_id != self.quality.active_display_id {
                        active.handle.send_display_ctrl(
                            rc_client_core::display_ctrl::DisplayControlMsg::SwitchDisplay {
                                display_id,
                            },
                        );
                    }
                }
                Ok(())
            }
            Action::SessionRemoveVirtualDisplay(display_id) => {
                if let Some(active) = self.session.as_ref() {
                    if active.watch_only {
                        return self.show_session_toast("观看模式下不可移除虚拟显示器");
                    }
                    active.handle.send_display_ctrl(
                        rc_client_core::display_ctrl::DisplayControlMsg::RemoveVirtualDisplay {
                            display_id,
                        },
                    );
                    self.show_session_toast("正在移除虚拟显示器…")?;
                }
                Ok(())
            }
            Action::SessionFitWindow => {
                let _ = self.dismiss_session_popovers();
                self.on_fit_session_window()
            }
            Action::SessionCodecPrefPicked(pref) => self.on_codec_pref_picked(pref),
            Action::SessionCodecChoicePicked(choice) => self.on_codec_choice_picked(choice),
            Action::SessionCodecReprobe => self.on_codec_reprobe(),
            Action::SessionConnectionModePicked(mode) => self.switch_session_connection_mode(mode),
            Action::SessionStillRefinementToggle => {
                if self.quality.peer_supports_still_refinement == Some(false) {
                    return self.show_session_toast("当前被控端不支持静止画面无损文字锐化");
                }
                if self.prefs.lock().unwrap().codec_selection_pref
                    == rc_client_core::codec_selector::CodecSelectionPref::UltraLowLatency
                {
                    return self.show_session_toast("游戏模式下已自动暂停静止画面无损文字锐化");
                }
                let current = self
                    .session
                    .as_ref()
                    .map(|s| s.still_refinement_enabled)
                    .unwrap_or_else(|| self.prefs.lock().unwrap().still_refinement_enabled);
                let next = !current;
                self.apply_user_still_refinement_toggle(next)?;
                let _ = self.set_refine_toggle_silently(next);
                self.sync_quality_menu()?;
                self.show_session_toast(if next {
                    "已开启静止画面无损清晰增强"
                } else {
                    "已关闭静止画面无损清晰增强"
                })
            }
            Action::SessionWatchOnlyToggle => self.toggle_session_watch_only(),
            Action::SessionLockRemoteNow => {
                let _ = self.dismiss_session_popovers();
                if let Some(active) = self.session.as_ref() {
                    if active.watch_only {
                        return self.show_session_toast("观看模式下无法锁定远程屏幕");
                    }
                    active
                        .handle
                        .send(rc_client_core::session_bridge::SessionCommand::LockRemoteScreen);
                    self.on_auto_unlock_user_locked_remote();
                    self.show_session_toast("已发送锁屏请求")?;
                }
                Ok(())
            }
            Action::SessionUnlockDesktopSubmit => self.on_desktop_unlock_submit(),
            Action::SessionUnlockWithSavedPassword => self.on_desktop_unlock_with_saved_password(),
            Action::SessionCancelAutoUnlock => self.on_cancel_auto_unlock(),
            Action::DeviceAutoUnlockToggled(on) => self.on_device_auto_unlock_toggled(on),
            Action::DeviceAutoUnlockEditOpen => self.on_device_auto_unlock_edit_open(),
            Action::DeviceAutoUnlockEditCancel => self.on_device_auto_unlock_edit_cancel(),
            Action::DeviceAutoUnlockSave => self.on_device_auto_unlock_save(),
            Action::DeviceAutoUnlockClear => self.on_device_auto_unlock_clear(),
            Action::ClearAllDevicePasswords => self.on_clear_all_device_passwords_clicked(),
            Action::SessionAutoLockExitToggle => {
                let next = !self.prefs.lock().unwrap().lock_on_exit;
                self.save_prefs_patch(|prefs| {
                    prefs.apply_stream_patch(app_prefs::StreamPrefsPatch {
                        lock_on_exit: Some(next),
                        ..Default::default()
                    })
                })?;
                let _ = self.set_switch_on("LockOnExitToggle", next);
                self.sync_security_popover_ui()?;
                self.sync_quality_menu()?;
                self.show_session_toast(if next {
                    "已开启退出后自动锁屏"
                } else {
                    "已关闭退出后自动锁屏"
                })
            }
            Action::SessionSecAutoLockToggled(on) => {
                if on == self.prefs.lock().unwrap().lock_on_exit {
                    return Ok(());
                }
                self.save_prefs_patch(|prefs| {
                    prefs.apply_stream_patch(app_prefs::StreamPrefsPatch {
                        lock_on_exit: Some(on),
                        ..Default::default()
                    })
                })?;
                let _ = self.set_switch_on("LockOnExitToggle", on);
                self.sync_security_popover_ui()?;
                self.sync_quality_menu()
            }
            Action::SessionHostMuteToggle => {
                let next = !self.session_host_muted;
                let restore = self.session_host_restore_audio;
                self.apply_host_mute_and_send(next, restore)
            }
            Action::SessionSecHostMuteToggled(on) => {
                if on == self.session_host_muted {
                    return Ok(());
                }
                let restore = self.session_host_restore_audio;
                self.apply_host_mute_and_send(on, restore)
            }
            Action::SessionHostRestoreAudioToggle => {
                let next_restore = !self.session_host_restore_audio;
                self.apply_host_restore_audio_on_exit(next_restore)
            }
            Action::SessionPrivacyModePicked(mode) => self.apply_privacy_mode_and_send(&mode, None),
            Action::SessionSecPrivacyComboChanged => self.on_sec_privacy_combo_changed(),
            Action::SessionPrivacyOpenModal => self.open_privacy_modal(),
            Action::SessionPrivacyCloseModal => {
                let _ = self.set_visible("PrivacyPreviewOverlay", false);
                self.privacy_image_op_seq = self.privacy_image_op_seq.wrapping_add(1);
                self.set_visible("PrivacyModalOverlay", false)
            }
            Action::SessionPrivacySelectPreset(preset) => {
                self.session_privacy_draft_preset =
                    sess::normalize_privacy_preset(&preset).to_string();
                self.render_privacy_modal()
            }
            Action::SessionPrivacyPickCustom => self.pick_privacy_custom_image(),
            Action::SessionPrivacyCustomCardClick => self.on_privacy_custom_card_click(),
            Action::SessionPrivacyOpenPreview => self.open_privacy_preview(),
            Action::SessionPrivacyClosePreview => self.close_privacy_preview(),
            Action::SessionPrivacyConfirm => self.on_privacy_confirm(),
            Action::SessionSendSysShortcutsToggle => {
                let next = !self.prefs.lock().unwrap().send_system_shortcuts;
                if !next {
                    self.release_pressed_input();
                }
                self.save_prefs_patch(|prefs| {
                    prefs.apply_peripherals_patch(app_prefs::PeripheralsPrefsPatch {
                        send_system_shortcuts: Some(next),
                        ..Default::default()
                    })
                })?;
                self.sync_shortcut_policy_from_prefs();
                self.sync_quality_menu()?;
                self.show_session_toast(if next {
                    "已开启发送系统快捷键到被控端"
                } else {
                    "已关闭发送系统快捷键（仅本机响应系统热键）"
                })
            }
            Action::SessionShortcutsOpenModal => self.open_shortcuts_modal(),
            Action::SessionShortcutsCloseModal => self.set_visible("ShortcutsModalOverlay", false),
            Action::SessionShortcutsReset => self.reset_shortcuts_modal(),
            Action::SessionShortcutsSave => self.save_shortcuts_modal(),
            Action::SessionSendCombo(index) => {
                let _ = self.dismiss_session_popovers();
                let Some((_, label, _, dom_keys)) = sess::QUICK_COMBOS.get(index) else {
                    return Ok(());
                };
                if let Some(active) = self.session.as_ref() {
                    if active.watch_only {
                        return self.show_session_toast("观看模式下无法发送快捷组合键");
                    }
                    for ev in sess::build_combo_key_sequence(dom_keys) {
                        active.handle.send_input(ev);
                    }
                    self.show_session_toast(&format!("已发送：{label}"))?;
                }
                Ok(())
            }
            Action::SessionToggleClipboard => {
                let next = !self.session_clipboard_enabled;
                self.session_clipboard_enabled = next;
                if let Some(active) = self.session.as_ref() {
                    active.handle.send(
                        rc_client_core::session_bridge::SessionCommand::SetClipboardEnabled {
                            enabled: next,
                        },
                    );
                }
                self.sync_quality_menu()?;
                self.show_session_toast(if next {
                    "已开启剪贴板双向同步"
                } else {
                    "已暂停剪贴板双向同步"
                })
            }
            Action::SessionWindowModeOpen => {
                self.set_app_picker_open(true)?;
                if let Some(active) = self.session.as_ref() {
                    self.window_mode.request_apps(&active.handle);
                }
                Ok(())
            }
            Action::AppPickerRefresh => {
                if let Some(active) = self.session.as_ref() {
                    self.window_mode.request_apps(&active.handle);
                }
                Ok(())
            }
            Action::AppPickerClose => self.set_app_picker_open(false),
            Action::AppPickerShieldToggle => {
                let _ = self.set_app_picker_open(false);
                self.toggle_session_popover("SecurityPopoverOverlay")?;
                self.sync_desktop_unlock_card()?;
                self.sync_remote_update_ui()
            }
            Action::AppPickerSearch(query) => {
                self.window_mode.set_search_query(query);
                self.render_app_picker()
            }
            Action::AppPickerSchemeChanged => self.on_app_picker_scheme_changed(),
            Action::AppPickerRescueToMain => {
                if let Some(active) = self.session.as_ref() {
                    if active.watch_only {
                        return self.show_session_toast("观看模式下不可操作远端窗口显示方案");
                    }
                    self.window_mode.send_display_scheme(
                        &active.handle,
                        rc_client_core::display_ctrl::WindowDisplaySchemeMode::PhysicalScreen,
                        true,
                    );
                    let _ = self.render_app_picker();
                    self.show_session_toast("已请求将虚拟屏窗口全部撤回主物理屏")?;
                }
                Ok(())
            }
            Action::AppPickerAudioToggled(on) => {
                if self.window_mode.app_audio_enabled() == on {
                    return Ok(());
                }
                if let Some(active) = self.session.as_ref() {
                    if active.watch_only {
                        let _ = self.render_app_picker();
                        return self.show_session_toast("观看模式下不可切换单应用远程音频");
                    }
                    self.window_mode.set_app_audio_enabled(&active.handle, on);
                    self.show_session_toast(if on {
                        "已开启单应用远程音频"
                    } else {
                        "已关闭单应用远程音频"
                    })?;
                }
                Ok(())
            }
            Action::AppPickerCancelDrops => {
                if let Some(active) = self.session.as_ref() {
                    if active.watch_only {
                        return self.show_session_toast("观看模式下不可取消窗口文件拖放");
                    }
                    let count = self.window_mode.cancel_active_drops(&active.handle);
                    let _ = self.render_app_picker();
                    if count > 0 {
                        self.show_session_toast(&format!("已取消 {count} 项在途窗口文件拖放"))?;
                    }
                }
                Ok(())
            }
            Action::AppPickerOpenApp(app_id) => {
                if let Some(active) = self.session.as_ref() {
                    if active.watch_only {
                        return self.show_session_toast("观看模式下不可打开远端应用窗口");
                    }
                    self.window_mode.open_app(&active.handle, app_id);
                    self.show_session_toast("正在请求打开应用窗口…")?;
                }
                Ok(())
            }
            Action::AppPickerCloseApp(app_id, quit_app) => {
                if let Some(active) = self.session.as_ref() {
                    if active.watch_only {
                        return self.show_session_toast("观看模式下不可关闭远端应用窗口");
                    }
                    self.window_mode.close_app(&active.handle, app_id, quit_app);
                    self.show_session_toast(if quit_app {
                        "已请求退出远端应用"
                    } else {
                        "已停止共享该应用窗口"
                    })?;
                }
                Ok(())
            }
            Action::SessionToggleHud => {
                let next = !self.prefs.lock().unwrap().show_hud;
                self.save_prefs_patch(|prefs| {
                    prefs.apply_stream_patch(app_prefs::StreamPrefsPatch {
                        show_hud: Some(next),
                        ..Default::default()
                    })
                })?;
                let _ = self.set_switch_on("HudToggle", next);
                self.apply_hud();
                self.sync_quality_menu()
            }
            Action::SessionRequestIdr => {
                let _ = self.dismiss_session_popovers();
                if let Some(active) = self.session.as_ref() {
                    active
                        .handle
                        .send(rc_client_core::session_bridge::SessionCommand::RequestIdr);
                    self.show_session_toast("已请求被控端刷新关键帧")?;
                }
                Ok(())
            }
            Action::SessionOpenToolPanelTab(tab) => {
                let _ = self.dismiss_session_popovers();
                if tab == 0 {
                    return self.open_terminal_for_current_session();
                }
                if !self.tool_panel_visible {
                    self.on_tool_toggle()?;
                }
                self.on_tool_tab(tab)
            }
            Action::SessionCancelConnect => self.cancel_pending_connect(),
            Action::SessionRetryNow => {
                if self.pending_reconnect_tick.is_some() || self.session_switch_reconnect.is_some()
                {
                    // 无论 SessionSwitching 还是常规 8 阶自动重连，等待态点「立即重试」一律把定时重连提前到当前拍，
                    // 保留重连预算与信令重连兜底，不直接绕过 tick_pending_reconnect
                    if self.pending_reconnect_tick.is_some()
                        && self.connect_cancel_flag.is_none()
                        && self.session.as_ref().map(|s| s.handle.is_running()) != Some(true)
                    {
                        self.pending_reconnect_tick = Some(self.tick);
                    }
                    Ok(())
                } else {
                    self.pending_reconnect_tick = None;
                    self.trigger_stage_reconnect(Some(false))
                }
            }
            Action::SessionUpgradeToDesktop => self.upgrade_current_session_to_desktop(None),
            Action::DefaultCodecPrefChanged => self.on_default_codec_pref_changed(),
            Action::EncodeGpuChanged => self.on_encode_gpu_changed(),
            Action::DecodeGpuChanged => self.on_decode_gpu_changed(),
            Action::KeepAwakeChanged => self.on_keep_awake_changed(),
            Action::CloseWindowPolicyChanged => self.on_close_window_policy_changed(),
            Action::ChooseFileTransferDir => self.on_choose_file_transfer_dir(),
            Action::ResetFileTransferDir => self.on_reset_file_transfer_dir(),
            Action::DefaultConnModeChanged => self.on_default_conn_mode_changed(),
            Action::UpnpToggled(on) => self.on_upnp_toggled(on),
            Action::UpdateMirrorSave => self.on_update_mirror_save(),
            Action::VddRefreshStatus => {
                self.trigger_vdd_status_probe(true);
                Ok(())
            }
            Action::VddInstallAsk => self.on_vdd_install_ask(),
            Action::VddUninstallAsk => self.on_vdd_uninstall_ask(),
            Action::VddConfirmSubmit => self.on_vdd_confirm_submit(),
            Action::VddConfirmCancel => self.close_modal(),
            Action::VddCancelDownload => self.on_vdd_cancel_download(),
            Action::VddOpenManualDownload => self.on_vdd_open_manual_download(),
            Action::QuitApp => {
                crate::ui::shell::request_force_exit(self.hwnd);
                Ok(())
            }
            other => {
                let _ = self.dispatch_terminal_action(other)?;
                Ok(())
            }
        }
    }

    fn peer_advanced_visible(&self) -> bool {
        self.find_opt::<StackPanel>("PeerAdvancedRow")
            .and_then(|panel| panel.cast::<UIElement>().ok())
            .and_then(|element| element.Visibility().ok())
            .is_some_and(|v| v == Visibility::Visible)
    }

    /// 标题栏 + 登录页 / 启动视图使用仓库 `app.ico` 的真实 logo：按实际显示倍率挑一张
    /// 「不小于目标的最小帧」，各 DPI 下都是清晰的原始像素。
    fn apply_brand(&self) {
        // 根布局带小屏适配的缩放，实际显示倍率 = DPI 倍率 × 适配系数
        let dpi = f64::from(unsafe { GetDpiForWindow(self.hwnd) }.max(96));
        let scale = dpi / 96.0 * self.fit;
        // 母版四周留白约占 10%，Image 框等比放大后可见图形保持原定尺寸
        for (name, dip) in [
            ("TitleLogo", 22.0),
            ("BrandLogo", 80.0),
            ("StartupLogo", 80.0),
        ] {
            let Some(bitmap) = crate::ui::brand::icon_bitmap((dip * scale).round() as u32) else {
                continue;
            };
            let Ok(source) = bitmap.cast::<windows::UI::Xaml::Media::ImageSource>() else {
                continue;
            };
            if let Some(img) = self.find_opt::<windows::UI::Xaml::Controls::Image>(name) {
                let _ = img.SetSource(&source);
            }
        }
    }

    /// 高分屏适配。
    ///
    /// 缩放比例本身由 XAML Islands 框架原生处理（界面按系统 DPI 渲染逻辑像素），这里绝不能
    /// 再按 DPI 叠一层 `ScaleTransform`——那样会双重缩放，内容溢出窗口。
    ///
    /// 这里只管「小屏适配」：显示器的逻辑工作区装不下 1000×660 时（1366×768 @125%、
    /// 1280×720 @125%、1920×1080 @175% 这类组合），窗口尺寸已经按同一个系数缩小
    /// （见 `shell::resize_to_design`），界面这边把根布局钉在设计尺寸上、左上对齐、整体
    /// 等比缩小同一个系数。布局仍按 1000×660 排，所以任何屏幕下都不会错位；放得下时
    /// 根布局不设固定尺寸、不设变换，与原来完全一样。
    fn apply_scale(&mut self) -> Result<()> {
        self.last_dpi = unsafe { GetDpiForWindow(self.hwnd) };
        self.fit = shell::small_screen_fit(self.hwnd, self.last_dpi);
        let root: FrameworkElement = self.root.clone().cast()?;
        if self.fit < 0.999 {
            root.SetWidth(DESIGN_WIDTH)?;
            root.SetHeight(DESIGN_HEIGHT)?;
            root.SetHorizontalAlignment(windows::UI::Xaml::HorizontalAlignment::Left)?;
            root.SetVerticalAlignment(windows::UI::Xaml::VerticalAlignment::Top)?;
            let transform = windows::UI::Xaml::Media::CompositeTransform::new()?;
            transform.SetScaleX(self.fit)?;
            transform.SetScaleY(self.fit)?;
            let element: UIElement = root.clone().cast()?;
            element.SetRenderTransform(&transform)?;
        } else {
            root.SetWidth(f64::NAN)?;
            root.SetHeight(f64::NAN)?;
            let element: UIElement = root.clone().cast()?;
            element.SetRenderTransform(None::<windows::UI::Xaml::Media::Transform>)?;
        }
        self.apply_brand();
        Ok(())
    }
}

pub(crate) fn set_checked(toggle: &ToggleButton, on: bool) -> Result<()> {
    let value = windows::Foundation::PropertyValue::CreateBoolean(on)?;
    let reference: windows::Foundation::IReference<bool> = value.cast()?;
    toggle.SetIsChecked(&reference)
}

/// 「允许被控」开关落盘：后台被控进程与主界面共用这一份状态。
fn persist_host_enabled(on: bool) {
    let state = rc_appcore::agent_state::AgentState { host_enabled: on };
    if let Err(err) = state.save() {
        tracing::error!("[host] 保存被控开关失败：{err}");
    }
}

fn panel_children(panel: &StackPanel) -> Result<windows::UI::Xaml::Controls::UIElementCollection> {
    let as_panel: windows::UI::Xaml::Controls::Panel = panel.cast()?;
    as_panel.Children()
}

fn as_ui_element<T: Interface>(element: &T) -> Result<UIElement> {
    element.cast()
}

fn install_styles() -> Result<()> {
    let app = Application::Current().map_err(|e| {
        windows::core::Error::new(e.code(), HSTRING::from(format!("App::Current: {e}")))
    })?;
    let res = app.Resources().map_err(|e| {
        windows::core::Error::new(e.code(), HSTRING::from(format!("Resources: {e}")))
    })?;
    let merged = res.MergedDictionaries().map_err(|e| {
        windows::core::Error::new(e.code(), HSTRING::from(format!("MergedDicts: {e}")))
    })?;
    // 菜单图标字典排在样式之后：MenuFlyoutItem.Icon 只吃 IconElement（PathIcon），几何与
    // 预缩放由 scripts/make-icons.py 生成，样式字典里没有同名键覆盖它。
    for (label, source) in [
        ("styles", include_str!("../ui/assets/styles.xaml")),
        ("icons", include_str!("../ui/assets/icons.xaml")),
    ] {
        let dict = XamlReader::Load(source)
            .map_err(|e| {
                windows::core::Error::new(e.code(), HSTRING::from(format!("{label} parse: {e}")))
            })?
            .cast::<windows::UI::Xaml::ResourceDictionary>()
            .map_err(|e| {
                windows::core::Error::new(e.code(), HSTRING::from(format!("{label} cast: {e}")))
            })?;
        merged.Append(&dict).map_err(|e| {
            windows::core::Error::new(e.code(), HSTRING::from(format!("{label} Append: {e}")))
        })?;
    }
    Ok(())
}

pub(crate) fn copy_to_clipboard(text: &str) {
    use windows::ApplicationModel::DataTransfer::{Clipboard, DataPackage};
    let package = DataPackage::new().expect("创建剪贴板数据包");
    package
        .SetText(HSTRING::from(text))
        .expect("填充剪贴板文本");
    let _ = Clipboard::SetContent(&package);
}

#[cfg(test)]
mod parse_smoke_tests {
    use super::*;

    #[test]
    #[ignore] // 实机诊断用：cargo test -p rc-ui parse_smoke -- --ignored
    fn parse_smoke() {
        let shell_init = unsafe {
            windows::Win32::System::WinRT::RoInitialize(
                windows::Win32::System::WinRT::RO_INIT_SINGLETHREADED,
            )
        };
        let _ = shell_init;
        let manager = windows::UI::Xaml::Hosting::WindowsXamlManager::InitializeForCurrentThread();
        println!("islands init: {:?}", manager.as_ref().map(|_| "ok"));
        println!(
            "styles parse: {:?}",
            XamlReader::Load(include_str!("../ui/assets/styles.xaml"))
                .map(|_| "ok".to_string())
                .map_err(|e| e.to_string())
        );
        if let Ok(app) = Application::Current() {
            let parsed = XamlReader::Load(include_str!("../ui/assets/styles.xaml"));
            println!("styles dict parse ok for merge");
            if let Ok(dict) = parsed.and_then(|d| d.cast::<windows::UI::Xaml::ResourceDictionary>())
            {
                let merged = app.Resources().and_then(|r| r.MergedDictionaries());
                match merged {
                    Ok(v) => println!("merge: {:?}", v.Append(dict).map(|_| "ok".to_string())),
                    Err(e) => println!("merged-dicts err: {e}"),
                }
            }
        }
        let view = XamlReader::Load(include_str!("../ui/assets/view.xaml"));
        println!(
            "view parse: {:?}",
            view.as_ref()
                .map(|_| "ok".to_string())
                .map_err(|e| e.to_string())
        );
        let row = XamlReader::Load(crate::ui::widgets::DEVICE_ROW_XAML_STR);
        println!(
            "row[device]: {:?}",
            row.as_ref()
                .map(|_| "ok".to_string())
                .map_err(|e| e.to_string())
        );
        let recent = XamlReader::Load(crate::ui::widgets::RECENT_ROW_XAML_STR);
        println!(
            "row[recent]: {:?}",
            recent
                .as_ref()
                .map(|_| "ok".to_string())
                .map_err(|e| e.to_string())
        );
        let sidebar_row = XamlReader::Load(crate::ui::widgets::SIDEBAR_DEVICE_ROW_XAML);
        println!(
            "row[sidebar_device]: {:?}",
            sidebar_row
                .as_ref()
                .map(|_| "ok".to_string())
                .map_err(|e| e.to_string())
        );
        let ctrl_card = XamlReader::Load(crate::ui::widgets::CONTROLLER_CARD_XAML);
        println!(
            "card[controller]: {:?}",
            ctrl_card
                .as_ref()
                .map(|_| "ok".to_string())
                .map_err(|e| e.to_string())
        );
        let p1_ctrl_row = XamlReader::Load(crate::ui::widgets::P1_CONTROLLER_ROW_XAML);
        println!(
            "row[p1_controller]: {:?}",
            p1_ctrl_row
                .as_ref()
                .map(|_| "ok".to_string())
                .map_err(|e| e.to_string())
        );
        let session_win = XamlReader::Load(include_str!("../ui/assets/session_window.xaml"));
        println!(
            "session_window parse: {:?}",
            session_win
                .as_ref()
                .map(|_| "ok".to_string())
                .map_err(|e| e.to_string())
        );
        assert!(session_win.is_ok(), "session_window.xaml 解析失败");
        let terminal_win = XamlReader::Load(include_str!("../ui/assets/terminal_window.xaml"));
        println!(
            "terminal_window parse: {:?}",
            terminal_win
                .as_ref()
                .map(|_| "ok".to_string())
                .map_err(|e| e.to_string())
        );
        assert!(terminal_win.is_ok(), "terminal_window.xaml 解析失败");
        for (name, tpl) in [
            (
                "session_display_tab",
                crate::ui::widgets::SESSION_DISPLAY_TAB_XAML,
            ),
            (
                "session_shortcut_row",
                crate::ui::widgets::SESSION_SHORTCUT_ROW_XAML,
            ),
            (
                "session_privacy_preset",
                crate::ui::widgets::SESSION_PRIVACY_PRESET_XAML,
            ),
        ] {
            let parsed = XamlReader::Load(tpl);
            println!(
                "row[{name}]: {:?}",
                parsed
                    .as_ref()
                    .map(|_| "ok".to_string())
                    .map_err(|e| e.to_string())
            );
            assert!(parsed.is_ok(), "{name} 模板解析失败");
        }
        const NS: &str = "xmlns=\"http://schemas.microsoft.com/winfx/2006/xaml/presentation\"";
        let variants: Vec<(&str, String)> = vec![
            ("b-rowlocal", format!("<Border {NS} x:Name=\"RowLocal\" Background=\"#EDF2FF\" CornerRadius=\"4\" Padding=\"6,1\" Visibility=\"Collapsed\"/>")),
            ("b-plain", format!("<Border {NS} Background=\"#EDF2FF\"/>")),
            ("t-benji", format!("<TextBlock {NS} Text=\"本机\"/>")),
            ("e-ge7f4", format!("<FontIcon {NS} Glyph=\"&#xE7F4;\"/>")),
            ("e-ge712", format!("<FontIcon {NS} Glyph=\"&#xE712;\"/>")),
            ("e-ge8c8", format!("<FontIcon {NS} Glyph=\"&#xE8C8;\"/>")),
            ("e-e74d", format!("<FontIcon {NS} Glyph=\"&#xE74D;\"/>")),
            ("flyout", format!("<Button {NS} Content=\"&#xE712;\"><Button.Flyout><MenuFlyout><MenuFlyoutItem x:Name=\"A\" Text=\"x\"/></MenuFlyout></Button.Flyout></Button>")),
            ("sp-rows", format!("<StackPanel {NS} Spacing=\"8\"/>")),
        ];
        for (name, text) in variants {
            let result = XamlReader::Load(text.as_str());
            println!(
                "min[{name}]: {:?}",
                result
                    .as_ref()
                    .map(|_| "ok".to_string())
                    .map_err(|e| e.to_string())
            );
        }
    }

    /// 焦点宿主这一招能不能成：铺在画面面板下面的空 `ContentControl` 靠 `IsTabStop` 接得住程序化焦点。
    /// 接不住的话远程桌面一个按键也收不到。
    #[test]
    #[ignore] // 需要 XAML Islands 运行时：cargo test -p rc-ui stage_key_host -- --ignored
    fn stage_key_host_takes_keyboard_focus() {
        use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_SHOWNORMAL};
        use windows::UI::Xaml::Controls::Control;
        use windows::UI::Xaml::Hosting::{DesktopWindowXamlSource, WindowsXamlManager};

        let hr = unsafe {
            windows::Win32::System::WinRT::RoInitialize(
                windows::Win32::System::WinRT::RO_INIT_SINGLETHREADED,
            )
        };
        assert!(hr.is_ok(), "RoInitialize: {hr:?}");
        let _manager =
            WindowsXamlManager::InitializeForCurrentThread().expect("XAML Islands 初始化");
        // 焦点要真实的窗口与 Island 才给得出，裸元素没有活的视觉树
        let shell = crate::ui::Shell::new().expect("主窗口");
        let source = DesktopWindowXamlSource::new().expect("Island");
        let native: windows::Win32::System::WinRT::Xaml::IDesktopWindowXamlSourceNative2 =
            source.cast().expect("native");
        unsafe { native.AttachToWindow(shell.hwnd()).expect("挂到窗口") };
        let root: FrameworkElement = XamlReader::Load(
            "<Grid xmlns=\"http://schemas.microsoft.com/winfx/2006/xaml/presentation\" \
             xmlns:x=\"http://schemas.microsoft.com/winfx/2006/xaml\">\
             <ContentControl x:Name=\"Host\" IsTabStop=\"True\" UseSystemFocusVisuals=\"False\"/>\
             <Button x:Name=\"Probe\" Content=\"x\"/>\
             </Grid>",
        )
        .expect("解析")
        .cast()
        .expect("应为 FrameworkElement");
        source.SetContent(&root).expect("装载");
        unsafe { ShowWindow(shell.hwnd(), SW_SHOWNORMAL) };
        // XAML Islands 要消息泵转起来才处理焦点
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::{
                DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
            };
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let focus = |name: &str| {
            let control: Control = root
                .FindName(name)
                .unwrap_or_else(|_| panic!("{name}"))
                .cast()
                .unwrap_or_else(|_| panic!("{name} 是 Control"));
            control
                .Focus(windows::UI::Xaml::FocusState::Programmatic)
                .unwrap_or(false)
        };
        // 测试台自己先得给得出焦点，否则下面的断言说明不了问题
        assert!(focus("Probe"), "测试台给不出焦点（Button）");
        assert!(
            focus("Host"),
            "空的 ContentControl 接不住程序化焦点：远程桌面收不到按键"
        );
    }
}
