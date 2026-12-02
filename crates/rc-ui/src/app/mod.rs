//! 应用装配核心：App 结构、事件循环、动作调度与全局辅助。

//! UI 线程应用壳：路由、页面装配与事件分发。
//!
//! 线程模型：仅向 UI 线程传递纯值消息（XAML 控件始终停留在 STA 线程
//! 内）；后台线程经 [`Events`] 回投 [`Event`]，由 50ms 定时器与显式通知
//! 共同驱动 `dispatch` 排空。

use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;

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
use windows::UI::Xaml::Input::PointerEventHandler;

/// 全局禁用控件清单（busy 态）；缺失的条目自动跳过。
const BUSY_CONTROLS: [&str; 17] = [
    "SignIn",
    "Email",
    "Password",
    "Origin",
    "SignalPort",
    "RelayPort",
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
    target_name: String,
    target_id: String,
    /// 「自适应」码率最近一次下发的值（0 = 这次会话还没下发过）：和推荐值一样就不重复下发。
    auto_bitrate_sent_bps: u32,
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
    /// 各设备此刻的活跃控制端（设备码 → 名单）；只记有人在控制的设备。
    /// 来源：拉设备列表时的快照，以及信令实时推送的变更。
    controlled: std::collections::HashMap<
        String,
        Vec<rc_client_core::signal_client::ActiveControllerSummary>,
    >,
    /// 「接管设备」确认框要连的设备码。
    takeover_target: Option<String>,
    lan_codes: Vec<String>,
    history_tab_fav: bool,
    tick: u64,
    session: Option<ActiveSession>,
    session_view: SessionView,
    session_hud: Option<rc_client_core::hud::HudSnapshot>,
    /// 被控端锁屏 / 熄屏导致画面挂起时的提示；画面正常为 `None`。
    host_screen_hint: Option<&'static str>,
    /// 设置页「被控验证方式」当前记着的模式（`true` = 自定义密码）；用来区分用户操作与载入设置时的拨动。
    host_verify_custom: Option<bool>,
    quality: sess::QualityState,
    quality_fps_options: Vec<u32>,
    /// 「显示与画质」菜单的签名（候选变了才重建菜单项）。
    quality_sig: String,
    /// 「显示与画质」菜单：每组的选项与当前生效项；菜单项元素留着，用来打勾。
    quality_menu: Vec<sess::SettingGroup>,
    quality_items: Vec<Vec<windows::UI::Xaml::Controls::MenuFlyoutItem>>,
    /// 被控端最近一次推来的光标形状状态（「智能跟踪」用；旧版被控端不推，为 `None`）。
    remote_cursor: Option<sess::RemoteCursor>,
    /// M3.7 自动重连：待触发的 tick / 目标设备 / 已尝试次数。
    pending_reconnect_tick: Option<u64>,
    reconnect_target: Option<String>,
    reconnect_attempts: u32,
    /// 用户主动断开 → 不自动重连。
    manual_disconnect: bool,
    /// 这次会话是被别的设备接管（顶掉）的：不自动重连，重连按钮改成「重新接管」。
    session_preempted: bool,
    /// M3.6 独立会话窗口宿主。
    session_host: Option<crate::ui::session_window::SessionWindow>,
    /// 会话窗口是否处于全屏（Esc 退出用）。
    fullscreen: bool,
    /// 会话窗口的「关闭确认」卡片开着：期间按键不发远端，Esc = 继续连接。
    session_close_prompt: bool,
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
    terminal_lock: pages::terminal_view::TerminalLock,
    terminal_lock_username: Option<String>,
    terminal_id: Option<u32>,
    terminal_dirty: bool,
    /// 画面尺寸停稳后要把新行列数告诉远端的 tick。
    terminal_resize_due: Option<u64>,
    /// 终端轻提示到点收起的 tick。
    terminal_toast_until: Option<u64>,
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
    portmaps: Vec<rc_tools::portmap::PortMapRuleSnapshot>,
    /// 提示浮层待办（0 无 / 1 下载路径）。
    prompt_pending: u8,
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
    pressed_keys: Vec<u16>,
    pressed_buttons: Vec<u8>,
    pressed_modifiers: u8,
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
            // 所以这里另外写一行控制台日志，保证看得出是哪一步。
            tracing::warn!(
                "[ui] {what} 失败：{err}（code {:#010X}）",
                err.code().0 as u32
            );
            windows::core::Error::new(err.code(), format!("{what}：{err}").into())
        })
    }
}

mod actions;
mod motion;
#[cfg(test)]
mod names_test;
mod pages;
#[cfg(debug_assertions)]
mod preview;
#[cfg(test)]
mod types_test;

pub(crate) use actions::{Action, Event, Events, Page};
use actions::{SessionKeyEvent, SessionPointerEvent};

use rc_appcore::signal_runtime::SignalRuntime;

use crate::biz::{
    auth::{self, AuthRuntime},
    history::{self, TargetHistory},
    local_prefs,
    session::{self as sess, SessionView},
    settings,
};
use crate::ui::{shell, Shell, DESIGN_HEIGHT, DESIGN_WIDTH};

impl App {
    pub fn new(shell: &Shell) -> std::result::Result<Self, Box<dyn std::error::Error>> {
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
        let auth = AuthRuntime::new().map_err(std::io::Error::other)?;
        let runtime = Arc::new(SignalRuntime::new(auth.manager()));
        let prefs_path = app_prefs::default_prefs_path();
        let prefs = app_prefs::load_from_path(&prefs_path);
        // 已保存的出站代理与帧级对账调试日志必须先于登录 / 信令 / 会话生效
        rc_client_core::proxy::set_global_proxy_config(prefs.proxy.clone());
        rc_client_core::debug_log::set_debug_log_enabled(prefs.debug_log_enabled);
        // 系统网络变化监听：切网后信令快重连、活跃会话快速复探（macOS v0.2.26 对齐）
        let events_for_net = Events {
            tx: tx.clone(),
            notifier: notifier.clone(),
        };
        let net_monitor = rc_win32core::net_monitor::NetworkChangeMonitor::spawn(move || {
            events_for_net.send(Event::NetworkChanged);
        })
        .ok();
        let allow_file_transfer = prefs.allow_assist_file_transfer;
        let local_prefs = local_prefs::LocalPrefs::load_from(&local_prefs::LocalPrefs::path());
        let history_store = TargetHistory::load_from(&history::default_history_path());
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
            controlled: std::collections::HashMap::new(),
            takeover_target: None,
            lan_codes: Vec::new(),
            history_tab_fav: false,
            tick: 0,
            session: None,
            session_view: SessionView::Idle,
            session_hud: None,
            host_screen_hint: None,
            host_verify_custom: None,
            quality: sess::QualityState::default(),
            quality_fps_options: Vec::new(),
            quality_sig: String::new(),
            quality_menu: Vec::new(),
            quality_items: Vec::new(),
            remote_cursor: None,
            pending_reconnect_tick: None,
            reconnect_target: None,
            reconnect_attempts: 0,
            manual_disconnect: false,
            session_preempted: false,
            session_host: None,
            fullscreen: false,
            session_close_prompt: false,
            session_window_state: (false, false),
            tool_panel_visible: false,
            tool_tab: 0,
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
            terminal_lock: pages::terminal_view::TerminalLock::default(),
            terminal_lock_username: None,
            terminal_id: None,
            terminal_dirty: false,
            terminal_resize_due: None,
            terminal_toast_until: None,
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
            portmaps: Vec::new(),
            prompt_pending: 0,
            host_rt: rc_appcore::host::HostRuntime::new(),
            allow_file_transfer,
            approval_generation: None,
            host_session_start_tick: 0,
            rename_target: None,
            peer_watch_only: false,
            pressed_keys: Vec::new(),
            pressed_buttons: Vec::new(),
            pressed_modifiers: 0,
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
        {
            let events = app.sender();
            thread::spawn(move || {
                let running = crate::biz::autostart::daemon_reachable();
                events.send(Event::AutoStartFinished(Ok(running)));
            });
        }
        // 启动时后台自动检查更新（可在更新弹窗里关掉）：只在有新版本时提示，其余情况静默。
        // 走独立事件，不经过 UpdateCheckFinished——那个会 set_busy(false)，
        // 可能提前解禁正在进行的登录 / 恢复会话。
        if app.chrome.local_prefs.auto_check_update {
            let events = app.sender();
            thread::spawn(move || {
                if let Ok(check) = crate::biz::update_check::check() {
                    if check.is_newer {
                        events.send(Event::UpdateAvailable(check));
                    }
                }
            });
        }
        app.update_caption()?;
        app.apply_scale()?;
        if app.auth.has_saved_session() {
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
                )));
            });
        }
        tracing::debug!("[App::new] pre-set_content");
        let canvas_root: FrameworkElement = app.canvas.clone().cast()?;
        shell.set_content(&canvas_root, &app.root).map_err(|e| {
            tracing::error!("[App::new] set_content FAIL: {e}");
            e
        })?;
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
            ("NavSettings", Page::Settings),
        ] {
            let sender = self.sender();
            // 0.37 投影下继承成员经 ButtonBase 接口访问。
            let button: ButtonBase = self.find(name)?;
            button.Click(RoutedEventHandler::new(move |_, _| {
                sender.send(Event::Click(Action::Nav(page)));
                Ok(())
            }))?;
        }
        // 登录流
        self.click("SignIn", Action::Login)?;
        self.click("ServerLink", Action::OpenServerSettings)?;
        self.click("SaveServer", Action::SaveServer)?;
        self.key_enter("Password", Action::Login)?;
        self.key_enter("Origin", Action::SaveServer)?;
        self.key_enter("SignalPort", Action::SaveServer)?;
        self.key_enter("RelayPort", Action::SaveServer)?;
        // 主壳
        self.click("LogoutButton", Action::Logout)?;
        self.click("RefreshDevices", Action::RefreshDevices)?;
        // 开始协助
        self.click("CopyIdButton", Action::CopyId)?;
        // 协助页上刷新临时验证码（与设置页的按钮是同一件事）
        self.click("AssistRotateCode", Action::HostRotateCode)?;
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
            // 输入框：实时校验 9 位码并联动连接按钮可用态；回车直接发起。
            let sender = self.sender();
            let box_: TextBox = self.root.FindName("PeerCodeBox")?.cast()?;
            let connect: Control = self.root.FindName("ConnectPeerButton")?.cast()?;
            let connect_ref = connect.clone();
            let box_for_changed = box_.clone();
            box_.TextChanged(windows::UI::Xaml::Controls::TextChangedEventHandler::new(
                move |_, _| {
                    let digits = digit_of(&box_for_changed.Text().unwrap_or_default().to_string());
                    let _ = connect_ref.SetIsEnabled(digits.len() == 9);
                    Ok(())
                },
            ))?;
            let box_for_key = box_.clone();
            let box_element: UIElement = box_.cast()?;
            box_element.KeyDown(KeyEventHandler::new(move |_, args| {
                if let Some(args) = args {
                    if args.Key()? == VirtualKey::Enter {
                        let digits = digit_of(&box_for_key.Text().unwrap_or_default().to_string());
                        if digits.len() == 9 {
                            args.SetHandled(true)?;
                            let sender = sender.clone();
                            sender.send(Event::Click(Action::DeviceConnect(digits)));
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
        {
            let sender = self.sender();
            let combo: windows::UI::Xaml::Controls::Primitives::Selector =
                self.root.FindName("QualityBox")?.cast()?;
            combo.SelectionChanged(
                windows::UI::Xaml::Controls::SelectionChangedEventHandler::new(move |_, _| {
                    let sender = sender.clone();
                    sender.send(Event::Click(Action::QualityChanged));
                    Ok(())
                }),
            )?;
        }
        // 设置：日志（开关 / 帧级调试日志 / 级别 / 保留时间 / 打开目录 / 导出 / 清空）
        self.switch_toggled("LogToggle", Action::LogToggled(true))?;
        self.switch_toggled("DebugLogToggle", Action::DebugLogToggled(true))?;
        for (name, action) in [
            ("LogLevelBox", Action::LogLevelChanged),
            ("LogRetentionBox", Action::LogRetentionChanged),
        ] {
            let sender = self.sender();
            let combo: windows::UI::Xaml::Controls::Primitives::Selector =
                self.root.FindName(name)?.cast()?;
            combo.SelectionChanged(
                windows::UI::Xaml::Controls::SelectionChangedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(action.clone()));
                    Ok(())
                }),
            )?;
        }
        self.click("OpenLogDirButton", Action::OpenLogDir)?;
        self.click("ExportLogButton", Action::ExportLog)?;
        self.click("ClearLogButton", Action::ClearLog)?;
        self.switch_toggled("HudToggle", Action::HudToggled(true))?;
        self.switch_toggled("RefineToggle", Action::RefineToggled(true))?;
        self.switch_toggled("EncryptToggle", Action::EncryptToggled(true))?;
        self.switch_toggled("LockOnExitToggle", Action::LockOnExitToggled(true))?;
        self.switch_toggled("HostSwitch", Action::HostToggle(true))?;
        self.switch_toggled("AutoStartToggle", Action::AutoStartToggled(true))?;
        self.switch_toggled("WolToggle", Action::WolToggled(true))?;
        self.switch_toggled("FileTransferToggle", Action::FileTransferToggled(true))?;
        self.click("HostVerifySaveButton", Action::HostVerifySave)?;
        self.click("HostRotateCodeButton", Action::HostRotateCode)?;
        self.click("CertRenewButton", Action::CertRenew)?;
        {
            let sender = self.sender();
            let combo: windows::UI::Xaml::Controls::Primitives::Selector = self
                .find::<ComboBox>("HostVerifyMode")?
                .cast::<windows::UI::Xaml::Controls::Primitives::Selector>()?;
            combo.SelectionChanged(
                windows::UI::Xaml::Controls::SelectionChangedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::HostVerifyModeChanged));
                    Ok(())
                }),
            )?;
        }
        self.click("ProxyApplyButton", Action::ProxyApply)?;
        {
            let sender = self.sender();
            let combo: windows::UI::Xaml::Controls::Primitives::Selector = self
                .find::<ComboBox>("ProxyModeBox")?
                .cast::<windows::UI::Xaml::Controls::Primitives::Selector>()?;
            combo.SelectionChanged(
                windows::UI::Xaml::Controls::SelectionChangedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::ProxyModeChanged));
                    Ok(())
                }),
            )?;
        }
        self.click("BackToLogin", Action::BackToLogin)?;
        self.click("HostApprove", Action::HostApprove)?;
        self.click("RenamePromptOk", Action::RenamePromptOk)?;
        self.click("RenamePromptCancel", Action::RenamePromptCancel)?;
        self.click("HostReject", Action::HostReject)?;
        self.click("ProbeServer", Action::ProbeServer)?;
        self.key_enter("NetworkOrigin", Action::ProbeServer)?;
        self.key_enter("NetworkSignalPort", Action::ProbeServer)?;
        self.key_enter("NetworkRelayPort", Action::ProbeServer)?;
        self.click("BannerDisconnect", Action::BannerDisconnect)?;
        self.wire_chrome()?;
        self.wire_motion()
    }

    /// M3.6：会话窗口创建后的专属接线（元素全部位于会话窗口根；
    /// wire() 在 App::new 时执行，彼时会话窗口尚不存在，故独立于此绑定）。
    fn wire_session_window(&mut self) -> Result<()> {
        let hwnd = self
            .session_host
            .as_ref()
            .map(|h| h.hwnd())
            .ok_or_else(windows::core::Error::from_win32)?;
        // 顶部状态条（元素位于会话窗口根，find() 自动路由）。
        // 「显示与画质」自己带弹出菜单（QualityMenu），菜单项在 sync_quality_menu 里建，不用接 Click
        self.click("SessionDisconnect", Action::SessionDisconnect)?;
        self.click("SessionReconnect", Action::SessionReconnect)?;
        self.click("SessionFullscreen", Action::SessionFullscreen)?;
        // 远端声音静音（ToggleButton：选中 = 静音；点了之后状态由处理函数读）
        self.click("SessionMute", Action::SessionMuteClicked)?;
        self.sync_mute_button()?;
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
        self.click("SessionClose", Action::SessionCloseRequested)?;
        self.click("SessionCloseCancel", Action::SessionCloseCancel)?;
        self.click("SessionCloseConfirm", Action::SessionCloseConfirm)?;
        self.sync_session_window_buttons()?;
        // M4 工具面板
        self.click("ToolToggle", Action::ToolToggle)?;
        for (name, tab) in [
            ("ToolTabTerminal", 0u8),
            ("ToolTabFiles", 1),
            ("ToolTabPortmap", 2),
        ] {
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
        self.click("TerminalNew", Action::TerminalNew)?;
        // 空态里的引导按钮与头部的「＋」是同一件事
        self.click("TerminalOpenCta", Action::TerminalNew)?;
        self.click("TerminalClose", Action::TerminalClose)?;
        self.click("TerminalLockSubmit", Action::TerminalLockSubmit)?;
        self.click("TerminalBehind", Action::TerminalToBottom)?;
        self.click("FileUploadPick", Action::FileUploadPick)?;
        self.click("FileDownloadPick", Action::FileDownloadPick)?;
        self.click("PortmapAdd", Action::PortmapAdd)?;
        self.click("PromptOk", Action::PromptOk)?;
        self.click("PromptCancel", Action::PromptCancel)?;
        self.wire_terminal()?;
        self.wire_tool_splitter()?;
        // 会话舞台尺寸变化 → StageRect（渲染器 letterbox 基准，物理像素）
        {
            let sender = self.sender();
            let panel: SwapChainPanel = self.find("SessionPanel")?;
            let panel_fe: windows::UI::Xaml::FrameworkElement = panel.cast()?;
            panel_fe.SizeChanged(windows::UI::Xaml::SizeChangedEventHandler::new(
                move |_, args| {
                    if let Some(args) = args {
                        let scale = unsafe { GetDpiForWindow(hwnd) } as f64 / 96.0;
                        let size = args.NewSize()?;
                        let w = (size.Width as f64 * scale).round().max(1.0) as u32;
                        let h = (size.Height as f64 * scale).round().max(1.0) as u32;
                        let sender = sender.clone();
                        sender.send(Event::Click(Action::StageRectChanged(w, h)));
                    }
                    Ok(())
                },
            ))?;
        }
        // 会话舞台输入（M2：鼠标 + 滚轮 + 键盘；watch_only 时不发送）
        {
            let sender = self.sender();
            let panel: SwapChainPanel = self.find("SessionPanel")?;
            let panel_ui: UIElement = panel.cast()?;
            let sender_moved = sender.clone();
            // 坐标要相对舞台面板自己：GetCurrentPoint(None) 给的是相对整个 XAML 根的坐标，
            // 拿它当面板坐标用，远端指针会偏掉一个标题栏的高度（工具面板开着时还偏一个面板宽）
            let reference = panel_ui.clone();
            panel_ui.PointerMoved(PointerEventHandler::new(move |_, args| {
                if let Some(args) = args {
                    let pos = args
                        .GetCurrentPoint(&reference)
                        .and_then(|pt| pt.Position())?;
                    let sender = sender_moved.clone();
                    sender.send(Event::SessionPointer(SessionPointerEvent::Move {
                        x: f64::from(pos.X),
                        y: f64::from(pos.Y),
                    }));
                }
                Ok(())
            }))?;
            let panel_press: UIElement = panel.clone().cast()?;
            let sender_press = sender.clone();
            let reference = panel_press.clone();
            let capture_target = panel_press.clone();
            panel_press.PointerPressed(PointerEventHandler::new(move |_, args| {
                if let Some(args) = args {
                    let pt = args.GetCurrentPoint(&reference)?;
                    let pos = pt.Position()?;
                    let props = pt.Properties()?;
                    let kind = props.PointerUpdateKind()?;
                    let button = match kind {
                        windows::UI::Input::PointerUpdateKind::LeftButtonPressed => 0u8,
                        windows::UI::Input::PointerUpdateKind::RightButtonPressed => 1,
                        windows::UI::Input::PointerUpdateKind::MiddleButtonPressed => 2,
                        _ if props.IsLeftButtonPressed()? => 0,
                        _ if props.IsRightButtonPressed()? => 1,
                        _ if props.IsMiddleButtonPressed()? => 2,
                        _ => return Ok(()),
                    };
                    // 捕获指针：拖拽窗口/选区滑出舞台边界后再松开也能收到 PointerReleased，避免粘键
                    if let Ok(pointer) = args.Pointer() {
                        let _ = capture_target.CapturePointer(&pointer);
                    }
                    args.SetHandled(true)?;
                    let sender = sender_press.clone();
                    sender.send(Event::SessionPointer(SessionPointerEvent::Button {
                        x: f64::from(pos.X),
                        y: f64::from(pos.Y),
                        button,
                        pressed: true,
                    }));
                }
                Ok(())
            }))?;
            let panel_released: SwapChainPanel = panel.clone();
            let panel_release: UIElement = panel_released.cast()?;
            let sender_release = sender.clone();
            let reference = panel_release.clone();
            let release_target = panel_release.clone();
            panel_release.PointerReleased(PointerEventHandler::new(move |_, args| {
                if let Some(args) = args {
                    let pt = args.GetCurrentPoint(&reference)?;
                    let pos = pt.Position()?;
                    let props = pt.Properties()?;
                    let kind = props.PointerUpdateKind()?;
                    let button = match kind {
                        windows::UI::Input::PointerUpdateKind::LeftButtonReleased => 0u8,
                        windows::UI::Input::PointerUpdateKind::RightButtonReleased => 1,
                        windows::UI::Input::PointerUpdateKind::MiddleButtonReleased => 2,
                        _ => return Ok(()),
                    };
                    // 所有按键均已松开时归还指针捕获
                    let any_held = props.IsLeftButtonPressed().unwrap_or(false)
                        || props.IsRightButtonPressed().unwrap_or(false)
                        || props.IsMiddleButtonPressed().unwrap_or(false);
                    if !any_held {
                        let _ = release_target.ReleasePointerCaptures();
                    }
                    args.SetHandled(true)?;
                    let sender = sender_release.clone();
                    sender.send(Event::SessionPointer(SessionPointerEvent::Button {
                        x: f64::from(pos.X),
                        y: f64::from(pos.Y),
                        button,
                        pressed: false,
                    }));
                }
                Ok(())
            }))?;
            let panel_wheel: SwapChainPanel = panel.clone();
            let panel_wheel_ui: UIElement = panel_wheel.cast()?;
            let sender_wheel = sender.clone();
            panel_wheel_ui.PointerWheelChanged(PointerEventHandler::new(move |_, args| {
                if let Some(args) = args {
                    let pt = args.GetCurrentPoint(None)?;
                    let delta = pt.Properties()?.MouseWheelDelta()?;
                    let sender = sender_wheel.clone();
                    sender.send(Event::SessionPointer(SessionPointerEvent::Wheel { delta }));
                    args.SetHandled(true)?;
                }
                Ok(())
            }))?;
            // 舞台上的系统光标按鼠标模式走（见 `ui::cursor`）：指针进 / 出舞台时记下来，
            // 进来的那一刻就把光标设对。系统的光标消息比指针事件先到，指针刚进舞台的那一下
            // 还不知道自己在舞台上——这里补上
            let panel_hover: UIElement = panel.clone().cast()?;
            panel_hover.PointerEntered(PointerEventHandler::new(|_, _| {
                crate::ui::cursor::set_hovering(true);
                Ok(())
            }))?;
            panel_hover.PointerExited(PointerEventHandler::new(|_, _| {
                crate::ui::cursor::set_hovering(false);
                Ok(())
            }))?;
            let sender_cancel = sender.clone();
            panel_hover.PointerCanceled(PointerEventHandler::new(move |_, _| {
                crate::ui::cursor::set_hovering(false);
                sender_cancel.send(Event::SessionPointer(SessionPointerEvent::ReleaseButtons));
                Ok(())
            }))?;
            let sender_cap_lost = sender.clone();
            panel_hover.PointerCaptureLost(PointerEventHandler::new(move |_, _| {
                sender_cap_lost.send(Event::SessionPointer(SessionPointerEvent::ReleaseButtons));
                Ok(())
            }))?;
            let sender_lost_focus = sender.clone();
            panel_hover.LostFocus(RoutedEventHandler::new(move |_, _| {
                sender_lost_focus.send(Event::SessionPointer(SessionPointerEvent::ReleaseAll));
                Ok(())
            }))?;
            // 舞台拿到焦点（切回会话窗口、Alt+Tab 回来）也刷新一遍光标：切换窗口时系统会把
            // 光标设回默认值，指针没动就不会再有光标消息（core v0.2.18「不点击也刷新」，
            // 会话窗口过程里的 WM_SETFOCUS / WM_ACTIVATE 是同一件事的另一半）
            panel_hover.GotFocus(RoutedEventHandler::new(|_, _| {
                crate::ui::cursor::refresh();
                Ok(())
            }))?;
        }
        {
            // 键盘：挂在 SessionStage（面板获得焦点或点击后生效）。
            let sender = self.sender();
            let stage: UIElement = self.find("SessionStage")?;
            let sender_down = sender.clone();
            stage.KeyDown(KeyEventHandler::new(move |_, args| {
                if let Some(args) = args {
                    let key = args.Key()?;
                    args.SetHandled(true)?;
                    let sender = sender_down.clone();
                    sender.send(Event::SessionKey(SessionKeyEvent { key, pressed: true }));
                }
                Ok(())
            }))?;
            let sender_up = sender.clone();
            stage.KeyUp(KeyEventHandler::new(move |_, args| {
                if let Some(args) = args {
                    let key = args.Key()?;
                    args.SetHandled(true)?;
                    let sender = sender_up.clone();
                    sender.send(Event::SessionKey(SessionKeyEvent {
                        key,
                        pressed: false,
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
        Ok(())
    }

    /// 给元素挂悬停提示：给会省略的文字（长邮箱、长错误信息）留一个看全的地方。
    fn tooltip(&self, name: &str, text: &str) -> Result<()> {
        let element: UIElement = self.find(name)?;
        ToolTipService::SetToolTip(
            &element,
            windows::Foundation::PropertyValue::CreateString(HSTRING::from(text))?,
        )
        .ctx(|| format!("设置 {name} 提示"))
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

    pub fn dispatch(&mut self) -> Result<()> {
        if let Err(err) = self.dispatch_inner() {
            // 界面流程某一步失败不应拖垮整个消息循环；记下错误码，方便对照日志定位
            tracing::warn!(
                "[dispatch] non-fatal error (continuing): {err} (code {:#010X})",
                err.code().0 as u32
            );
        }
        Ok(())
    }

    fn dispatch_inner(&mut self) -> Result<()> {
        // DPI 变化：window_proc 已重设窗口尺寸，这里同步根布局缩放。
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        if dpi != self.last_dpi {
            self.last_dpi = dpi;
            self.apply_scale()?;
        }
        // 主窗口回到前台：设备列表超过冷却时间没刷过就静默刷一遍（与 macOS 端一致）
        if crate::ui::shell::take_foreground_gained() && self.logged_in {
            self.refresh_devices_if_stale()?;
        }
        // 客户端安全锁定中有人点了关窗：不退出，改成弹解锁框
        if crate::ui::shell::take_close_blocked() && self.client_lock.locked {
            self.explain_lock()?;
        }
        while let Ok(event) = self.inbox.try_recv() {
            match event {
                // 轻量开关类操作在忙碌时也照常生效：它们的控件此刻并未禁用，拦下来只会让
                // 开关显示的状态和实际对不上。耗时流程的控件已被禁用，不会走到这里。
                Event::Click(action) if self.busy && !action.is_light_toggle() => {}
                // 程序回填开关时开关自己也会发事件（延迟到动画之后才到）：锁定状态下
                // 这类回声在 login 后的一小段时间里静默丢弃，不该当成「有人想改设置」
                Event::Click(action) if self.client_lock.silences(&action, self.tick) => {}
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
                        Ok(Some(account)) => self.open_main(&account)?,
                        // 没恢复出登录态 / 恢复失败：这才露出登录表单
                        Ok(None) => self.show_login_form("")?,
                        Err(message) => self.show_login_form(&message)?,
                    }
                }
                Event::LoginFinished(result) => {
                    self.set_busy(false)?;
                    match result {
                        Err(message) => self.label("LoginError", &message)?,
                        Ok(account) => self.open_main(&account)?,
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
                        Ok(()) => {
                            self.find::<PasswordBox>("Password")?.SetPassword("")?;
                            self.update_caption()?;
                            self.label("SettingsError", "")?;
                            self.label("LoginError", "")?;
                            self.label("NetworkError", "服务器已保存并通过校验。")?;
                            if !self.logged_in {
                                self.set_visible("LoginView", true)?;
                                self.set_visible("ServerSettingsView", false)?;
                            } else if !self.auth.is_logged_in() {
                                self.return_to_login("服务器地址已变更，请重新登录。".to_string())?;
                            } else {
                                self.settings_tab_current()?;
                                // 若仅调整了信令/中继端口，立即同步信令运行时使新端口生效
                                let allow_remote_assist =
                                    self.prefs.lock().unwrap().allow_remote_assist;
                                let _ = self.runtime.sync(allow_remote_assist);
                            }
                        }
                    }
                }
                Event::DevicesRefreshed(result) => {
                    self.devices_refreshing = false;
                    if let Ok(devices) = result {
                        self.install_devices(devices)?;
                    }
                }
                Event::DevicesFinished(result) => {
                    self.set_busy(false)?;
                    self.devices_refreshing = false;
                    match result {
                        Ok(devices) => self.install_devices(devices)?,
                        Err(message) => {
                            if !self.auth.is_logged_in() {
                                self.return_to_login(message)?;
                            } else {
                                self.label("AssistError", &format!("刷新设备列表失败：{message}"))?;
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
                Event::SessionLaunched(launch, _t, _n) => {
                    let (target_id, target_name) =
                        (launch.target_id.clone(), launch.target_name.clone());
                    match launch.result {
                        Ok(handle) => {
                            let watch_only = self.peer_watch_only;
                            // 对端的工具权限在握手时就定了：先取一份，之后以通告为准
                            let tool_perms = handle.tool_permissions();
                            self.ensure_session_window(&target_name)?;
                            self.session = Some(ActiveSession {
                                handle,
                                video: None,
                                watch_only,
                                target_name,
                                target_id,
                                auto_bitrate_sent_bps: 0,
                            });
                            self.tool_perms = tool_perms;
                            self.session_view = SessionView::Idle;
                            self.session_hud = None;
                            // 上次连完要是静着音走的，这次接着静音（core 的会话默认是出声的）
                            if self.chrome.local_prefs.audio_muted {
                                self.set_audio_muted(true)?;
                            }
                            self.apply_session_view();
                        }
                        Err(message) => {
                            // 目标正被别的设备控制、而我们手上的名单过期了没拦住：问要不要接管。
                            // 带着接管还被拒就不再问（那是别的原因，照常报错）
                            if !launch.takeover && sess::is_target_in_session(&message) {
                                self.open_takeover_prompt(&target_id, Some(&message))?;
                                // 名单过期了：重新拉一遍，设备的「被控中」标记跟上
                                self.refresh_devices_silently()?;
                            } else {
                                self.label("AssistError", &format!("连接失败：{message}"))?;
                                self.set_session_overlay(&format!("连接失败：{message}"), false);
                                self.set_visible("SessionReconnect", true)?;
                            }
                        }
                    }
                }
                Event::DeviceDisconnectFinished(target, result) => {
                    let name = self
                        .devices
                        .iter()
                        .find(|d| d.device_id == target)
                        .map(|d| self.device_name_of(d))
                        .unwrap_or(target);
                    match result {
                        // 请求发出去了；那台设备的名单清空由信令推送回来，这里不抢先改
                        Ok(()) => {
                            self.label(
                                "DevicesStatus",
                                &format!("已请求断开 {name} 上的远程连接"),
                            )?;
                            self.set_visible("DevicesStatus", true)?;
                        }
                        Err(err) => {
                            self.label(
                                "DevicesStatus",
                                &format!("断开 {name} 的远程连接失败：{err}"),
                            )?;
                            self.set_visible("DevicesStatus", true)?;
                        }
                    }
                }
                Event::SessionPointer(pointer) => self.on_session_pointer(pointer)?,
                Event::SessionKey(key) => self.on_session_key(key)?,
                Event::NetworkChanged => self.on_network_changed()?,
                Event::Terminal(event) => self.on_terminal_event(event)?,
                Event::ClipboardRead(result) => self.on_clipboard_read(result)?,
                Event::ToolSplitter(delta) => self.on_tool_splitter(delta)?,
                Event::ToastFaded => self.on_toast_faded()?,
                Event::CertRenewFinished(result) => self.on_cert_renew_finished(result)?,
                Event::WolFinished(target, result) => {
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
                }
                Event::UpdateAvailable(check) => self.on_update_available(check)?,
                Event::UpdateCheckFinished(result) => self.on_update_check_finished(result)?,
                Event::PasswordChanged(result) => self.on_password_changed(result)?,
                Event::LockKeyReady(result) => self.on_lock_key_ready(result)?,
                Event::LockVerified(ok) => self.on_lock_verified(ok)?,
                Event::AutoStartFinished(result) => {
                    self.set_busy(false)?;
                    match result {
                        Ok(running) => {
                            self.set_switch_on("AutoStartToggle", running)?;
                            let caption = if running {
                                "后台服务运行中（开机自动启动）"
                            } else {
                                "已关闭；注册系统服务实现开机自启与提权代理"
                            };
                            self.label("AutoStartCaption", caption)?;
                        }
                        Err(err) => {
                            let _ = self.set_switch_on("AutoStartToggle", false);
                            // 提权被取消 / 失败：用错误目录里 Windows 专属的那条说法（带「去哪儿开」的建议）
                            let caption = if err.contains("UAC") {
                                rc_appcore::auth_text::uac_required_text()
                            } else {
                                format!("失败：{err}")
                            };
                            self.label("AutoStartCaption", &caption)?;
                        }
                    }
                }
                Event::HostStarted(result) => {
                    self.set_busy(false)?;
                    match result {
                        Ok(started) => {
                            self.host_rt.install(started);
                            self.set_host_error("")?;
                        }
                        Err(err) => {
                            // 没起来就不能让开关显示为「开」：状态与落盘保持一致
                            persist_host_enabled(false);
                            let _ = self.set_switch_on("HostSwitch", false);
                            self.set_host_error(&format!("启动失败：{err}"))?;
                        }
                    }
                }
            }
        }
        self.on_tick()?;
        Ok(())
    }

    /// M5：被控事件归纳 → UI（码/审批/横幅计时）。
    fn poll_host(&mut self) -> Result<()> {
        let updates = self.host_rt.poll();
        for update in updates {
            match update {
                rc_client_core::host_bridge::HostUpdate::Listening { .. }
                | rc_client_core::host_bridge::HostUpdate::PasswordRotated { .. } => {
                    // 会话结束后的临时码轮换也要刷到界面上，否则显示的还是已经作废的旧码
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
                    self.set_visible("HostBanner", true)?;
                    self.refresh_host_banner()?;
                    self.on_host_assist_active(true)?;
                }
                rc_client_core::host_bridge::HostUpdate::ClientDisconnected { .. } => {
                    // core 收尾时先清名单、后报断开：走到这里名单一定已经空了
                    self.set_visible("HostBanner", false)?;
                    self.on_host_assist_active(false)?;
                }
                // core 的权威名单：横幅上「是谁在控制」按它来
                rc_client_core::host_bridge::HostUpdate::ActiveControllersChanged { .. } => {
                    self.refresh_host_banner()?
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
                    self.set_visible("HostBanner", false)?;
                    self.on_host_assist_active(false)?;
                    self.refresh_host_code()?;
                }
            }
        }
        // 横幅计时（每 ~1s 刷新一次；刚连上时立刻刷一次，从 00:00:00 起显示）
        if self.host_rt.session_active
            && (self.tick == self.host_session_start_tick || self.tick % 20 == 0)
        {
            let secs = (self.tick.saturating_sub(self.host_session_start_tick)) * 50 / 1000;
            let _ = self.label(
                "BannerTimer",
                &format!(
                    "{:02}:{:02}:{:02}",
                    secs / 3600,
                    (secs % 3600) / 60,
                    secs % 60
                ),
            );
        }
        Ok(())
    }

    /// 被控横幅上「是谁在控制」：有 core 的名单按名单（设备名 · 本账号 / 协助 · 模式），
    /// 名单还没到就先显示对方地址。
    fn refresh_host_banner(&mut self) -> Result<()> {
        let controllers = self.host_rt.controllers();
        let text = if controllers.is_empty() {
            self.host_rt.connected_peer.clone().unwrap_or_default()
        } else {
            sess::controller_list_text(
                &controllers
                    .iter()
                    .map(rc_client_core::signal_client::ActiveControllerSummary::from)
                    .collect::<Vec<_>>(),
            )
        };
        self.label("BannerSub", &text)
    }

    /// 「自适应」码率：流的尺寸或帧率变了，按像素率重算推荐码率并下发（与 macOS 的
    /// `maybeSyncAutoBitrate` 同一语义，用的是 core 里同一张表）。固定档位不动。
    fn sync_auto_bitrate(&mut self) -> Result<()> {
        let preset = self.prefs.lock().unwrap().bitrate_preset.clone();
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
        if bps == active.auto_bitrate_sent_bps {
            return Ok(());
        }
        active.auto_bitrate_sent_bps = bps;
        tracing::info!(
            "[session] 自适应码率：{width}×{height}@{fps} → SetBitrate {{ bps: {bps} }}"
        );
        active
            .handle
            .send(rc_client_core::session_bridge::SessionCommand::SetBitrate { bps });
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
    pub(crate) fn stop_host_for_logout(&mut self) {
        self.host_rt.set_signal_client(None);
        self.host_rt.stop_for_logout();
        self.approval_generation = None;
        let _ = self.set_visible("HostBanner", false);
        let _ = self.refresh_host_code();
        let _ = self.set_visible("HostApprovalOverlay", false);
    }

    /// M5：被控开关（后台线程启动，避免阻塞 UI）。
    ///
    /// 开关状态落盘：主界面关掉后，后台被控进程按同一状态接管；重启后也保持。
    fn on_host_toggle(&mut self, on: bool) -> Result<()> {
        persist_host_enabled(on);
        if !on {
            self.host_rt.stop();
            self.refresh_host_code()?;
            self.set_visible("HostBanner", false)?;
            self.set_host_error("")?;
            return Ok(());
        }
        // 自定义访问密码以设置页「保存密码」存下的那份为准（验证方式是临时验证码、或者没存过，
        // 就用临时码）；后台被控进程接管时沿用同一份偏好
        let password = if self.host_verify_custom.unwrap_or(false) {
            self.prefs
                .lock()
                .unwrap()
                .custom_host_password
                .clone()
                .filter(|custom| !custom.is_empty())
        } else {
            None
        };
        let manager = self.auth.manager();
        let events = self.sender();
        let signal_client = self.runtime.signal_client();
        // 先把两个值读出来：结构体字面量里的临时锁要活到整条语句结束，锁两次非重入互斥量会自己把自己锁死
        let (allow_remote_assist, accept_mtls_lan) = {
            let prefs = self.prefs.lock().unwrap();
            (prefs.allow_remote_assist, prefs.default_encrypt_connection)
        };
        let options = rc_appcore::host::HostOptions {
            password,
            allow_file_transfer: self.allow_file_transfer,
            allow_remote_assist,
            accept_mtls_lan,
            signal_client,
        };
        self.set_busy(true)?;
        thread::spawn(move || {
            let result = rc_appcore::host::HostRuntime::start(&manager, options);
            events.send(Event::HostStarted(result));
        });
        Ok(())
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
        // M3.6：会话窗口关闭确认 → 释放输入 + 断开 + 销毁窗口
        // 用户点了会话窗口的关闭：弹应用内的确认卡片（不再用系统对话框）
        if crate::ui::session_window::take_close_prompt() {
            self.show_session_close_prompt()?;
        }
        if crate::ui::session_window::take_close_request() {
            self.session_close_prompt = false;
            self.release_pressed_input();
            self.manual_disconnect = true;
            self.pending_reconnect_tick = None;
            if let Some(active) = self.session.as_ref() {
                sess::disconnect(&active.handle);
            }
            if let Some(host) = self.session_host.take() {
                host.close();
            }
        }
        #[cfg(debug_assertions)]
        {
            self.pump_terminal_demo()?;
            self.pump_preview();
        }
        if !self.logged_in {
            return Ok(());
        }
        self.tick += 1;
        // 日志按保留时间清理：跨了天清一次（内部每 10 秒才看一眼日期）
        self.daily_log_cleanup();
        self.tick_toast()?;
        // 会话窗口开着：状态条上的「最大化 / 还原」图标跟着窗口的实际状态走（双击标题栏、Win + 方向键、
        // 拖到屏幕边缘都能改它，没有事件可接，每个 tick 看一眼，变了才动界面）
        self.sync_session_window_buttons()?;
        // 工具面板开着时每半秒按窗口的可用范围重夹一次面板宽度（窗口拉大 / 缩小后跟上）
        if self.tool_panel_visible && self.tick % 10 == 0 {
            self.apply_tool_width()?;
        }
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
            self.auth.stop_maintainer();
            self.runtime.stop();
            self.set_busy(false)?;
            self.stop_host_for_logout();
            self.return_to_login(format!("已退出登录：{reason}"))?;
            return Ok(());
        }
        if let Some(status) = events.status {
            self.apply_status(&status, generation)?;
        }
        if !events.device_events.is_empty() {
            for event in events.device_events {
                self.online_override
                    .insert(event.device_id.clone(), event.online);
                // 设备掉线后不可能还有人控制着它（服务端在它掉线时清空名单）
                if !event.online {
                    self.controlled.remove(&event.device_id);
                }
            }
            self.render_devices()?;
        }
        // 同账号设备的「正在被谁控制」变了：更新标记；正要连的设备没人控制了，撤掉接管确认
        if !events.control_states.is_empty() {
            for (device_id, controllers) in events.control_states {
                self.remember_controllers(&device_id, controllers);
            }
            if self
                .takeover_target
                .as_ref()
                .is_some_and(|target| !self.controlled.contains_key(target))
            {
                self.close_modal()?;
            }
            self.render_devices()?;
        }
        // 会话更新排空（状态机 + HUD + 结束处理）。
        let mut session_updates = Vec::new();
        let mut session_running = false;
        let mut hud_dirty = false;
        // 鼠标模式 / 远端光标状态变了：排空之后重算一次舞台光标的策略
        let mut cursor_dirty = false;
        let view_before = self.session_view.clone();
        if let Some(active) = self.session.as_ref() {
            session_running = active.handle.is_running();
            while let Some(update) = active.handle.try_recv_update() {
                session_updates.push(update);
            }
        }
        for update in session_updates {
            self.apply_terminal_update(&update)?;
            if let SessionUpdate::Hud(snap) = &update {
                self.session_hud = Some(snap.clone());
                hud_dirty = true;
            }
            if let SessionUpdate::Negotiated { width, height, .. } = &update {
                if let Some(active) = self.session.as_mut() {
                    active.video = Some((*width, *height));
                }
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
                display_width,
                display_height,
                display_hidpi,
                ..
            } = &update
            {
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
                    codec: codec.clone(),
                    supported_codecs: supported_codecs.clone(),
                    client_supports_hevc: *client_supports_hevc,
                    // DisplayConfig 不携带鼠标模式/显示器列表，保留现值
                    mouse_mode: self.quality.mouse_mode.clone(),
                    displays: self.quality.displays.clone(),
                    active_display_id: self.quality.active_display_id,
                };
                self.quality_fps_options = sess::fps_candidates(*max_fps);
                self.sync_quality_menu()?;
                // 流尺寸 / 帧率变了：自适应码率跟着重算
                self.sync_auto_bitrate()?;
            }
            // M3.3：鼠标模式回传 → 工具条选中态 + 舞台上的系统光标
            if let SessionUpdate::MouseModeState { mode } = &update {
                self.quality.mouse_mode = Some(mode.clone());
                self.sync_quality_menu()?;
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
            // M3.8：显示器列表回传 → 下拉重建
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
                self.quality.active_display_id = *active_display_id;
                self.sync_quality_menu()?;
            }
            if matches!(update, SessionUpdate::Ended { .. }) {
                session_running = false;
                self.host_screen_hint = None;
            }
            // core 在 `Ended` 之前先给一条结构化的断开说明。被别的设备接管（顶掉）的会话
            // 不自动重连，重连按钮改成「重新接管」
            if let SessionUpdate::Disconnected { preempted, .. } = &update {
                self.session_preempted = *preempted;
            }
            // 被控端锁屏 / 熄屏 → 采集挂起、没有画面，说明原因而不是让人对着黑屏等
            if let SessionUpdate::HostScreenState {
                locked,
                capture_suspended,
            } = &update
            {
                self.host_screen_hint = sess::host_screen_hint(*locked, *capture_suspended);
            }
            // M3.7：远端切换桌面 → 短延迟自动重连（不计入次数）
            if let SessionUpdate::SessionSwitching { reason } = &update {
                self.reconnect_target = self.session.as_ref().map(|s| s.target_id.clone());
                self.pending_reconnect_tick = Some(self.tick + 40); // 2s
                self.set_session_overlay(&format!("{reason}，自动重连中…"), true);
            }
            // M3.7：意外断线 → 最多 3 次自动重连，3s 间隔。
            //
            // 只重连 core 标了 `recoverable` 的：core 已经替我们排除了连接被别的设备接管、
            // 目标正被控中、对端正常关闭、不可恢复的错误这几种。对端主动断开（被控端点了
            // 「断开」）之后还自己连回去，等于不尊重对方的操作，还会在被控端再弹一次审批。
            if let SessionUpdate::Ended {
                reason,
                recoverable,
                ..
            } = &update
            {
                if *recoverable && !self.manual_disconnect && self.reconnect_attempts < 3 {
                    self.reconnect_target = self.session.as_ref().map(|s| s.target_id.clone());
                    self.pending_reconnect_tick = Some(self.tick + 60); // 3s
                    self.set_session_overlay(
                        &format!(
                            "连接已断开（{reason}），3 秒后自动重连（第 {}/3 次）…",
                            self.reconnect_attempts + 1
                        ),
                        true,
                    );
                }
            }
            // 协商成功 → 重置重连计数
            if matches!(
                update,
                SessionUpdate::Negotiated { .. } | SessionUpdate::DisplayConfig { .. }
            ) {
                self.reconnect_attempts = 0;
            }
            self.session_view = sess::view_state_of(&update, &self.session_view);
        }
        // 舞台上的系统光标：鼠标模式 / 远端光标状态变了，或者会话状态变了（连上、断开）
        if cursor_dirty || self.session_view != view_before {
            self.sync_stage_cursor()?;
        }

        // M3.7：到点触发自动重连（会话已结束时启动新连接）。
        if let (Some(at), Some(target)) =
            (self.pending_reconnect_tick, self.reconnect_target.clone())
        {
            if self.tick >= at && self.session.as_ref().map(|s| s.handle.is_running()) != Some(true)
            {
                self.pending_reconnect_tick = None;
                self.reconnect_attempts += 1;
                self.manual_disconnect = false;
                self.start_session(&target)?;
            }
        }
        if self.session.is_some() {
            self.apply_session_view();
            if hud_dirty {
                self.apply_hud();
            }
            // M4：工具通道事件排空（终端输出/传输进度）
            self.drain_terminal_events();
            self.drain_file_events();
            self.finish_tools_render()?;
            if !session_running {
                self.release_pressed_input();
                let text = self.session_overlay_text();
                self.set_session_overlay(&text, false);
                self.reset_tools_state();
            }
        }

        // 每约 1s 刷新一次 LAN 直连候选。
        if self.tick % 20 == 0 {
            let codes = self
                .runtime
                .lan_peers()
                .iter()
                .filter_map(|peer| peer.device_id.clone())
                .collect::<Vec<_>>();
            if codes != self.lan_codes {
                self.lan_codes = codes;
                self.render_devices()?;
            }
        }
        Ok(())
    }

    fn on_click(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Login => self.start_login(),
            Action::OpenServerSettings => {
                // 导航操作：解除 busy（启动 restore 卡住时用户仍可查看/修改服务器设置）
                self.set_busy(false)?;
                let cfg = self.auth.server_config();
                let (signal_port, relay_port) = settings::effective_ports(&cfg);
                self.find::<TextBox>("Origin")?
                    .SetText(HSTRING::from(&settings::editable_origin(&cfg)))?;
                self.find::<TextBox>("SignalPort")?
                    .SetText(HSTRING::from(&signal_port.to_string()))?;
                self.find::<TextBox>("RelayPort")?
                    .SetText(HSTRING::from(&relay_port.to_string()))?;
                self.label("SettingsError", "")?;
                self.set_visible("LoginView", false)?;
                self.set_visible("ServerSettingsView", true)
            }
            Action::WolWake(target) => {
                // #7 远程开机：经信令转发（本机没有目标 MAC），阻塞请求放后台线程
                self.label("DevicesStatus", "正在发送唤醒请求…")?;
                self.set_visible("DevicesStatus", true)?;
                let runtime = Arc::clone(&self.runtime);
                let events = self.sender();
                let target = target.clone();
                thread::spawn(move || {
                    let result =
                        runtime.request_wol(&target, rc_appcore::signal_runtime::WOL_TIMEOUT);
                    events.send(Event::WolFinished(target, result));
                });
                Ok(())
            }
            Action::BackToLogin => {
                // 导航操作：解除 busy（restore 卡住时仍可返回登录页重试）
                self.set_busy(false)?;
                self.set_visible("LoginView", true)?;
                self.set_visible("ServerSettingsView", false)
            }
            Action::SaveServer => self.save_server_settings(false),
            Action::ProbeServer => self.save_server_settings(true),
            Action::Logout => {
                if self.logged_in {
                    self.do_logout()?;
                } else {
                    self.set_visible("LoginView", true)?;
                    self.set_visible("ServerSettingsView", false)?;
                }
                Ok(())
            }
            Action::RefreshDevices => {
                if self.logged_in {
                    self.set_busy(true)?;
                    self.devices_refreshing = true;
                    let manager = self.auth.manager();
                    let events = self.sender();
                    thread::spawn(move || {
                        events.send(Event::DevicesFinished(auth::list_my_devices(&manager)));
                    });
                }
                Ok(())
            }
            Action::Nav(page) => {
                self.page = page;
                self.show_page(page)
            }
            Action::CopyId => {
                // 「复制并分享」：和托盘菜单同一份文案（设备 ID + 临时验证码），伙伴拿到就能直接连
                match self.auth.server_config().cached_device_id {
                    Some(id) => {
                        copy_to_clipboard(&rc_appcore::share_code::share_text(
                            &id,
                            &self.host_rt.temp_code,
                        ));
                        self.show_toast("已复制 ID 与验证码")?;
                    }
                    None => self.show_toast("本机设备码尚未分配")?,
                }
                Ok(())
            }
            Action::DeviceSearch(text) => {
                self.device_filter = text;
                self.render_devices()
            }
            Action::AssistToggled(on) => {
                // 回填保存的偏好时开关同样会发 Toggled：与已存值一致就不是用户在操作。
                // 那一刻信令多半还没连上，抢着发门控只会得到一句「信令服务器尚未连接完成」。
                if on == self.prefs.lock().unwrap().allow_remote_assist {
                    return Ok(());
                }
                let sent = self.runtime.set_allow_remote_assist(on);
                // 信令没在线时发送会失败，但门控已经记进客户端、重连后的注册帧会带上，
                // 不值得打扰用户
                if self.signal_online {
                    if let Err(err) = sent {
                        self.label("AssistError", &err)?;
                    }
                }
                // 被控服务在跑：门控同步热切换（只对之后的新连接生效）
                self.host_rt.set_allow_remote_assist(on);
                self.save_prefs_patch(|prefs| {
                    prefs.apply_security_patch(rc_client_core::app_prefs::SecurityPrefsPatch {
                        allow_remote_assist: Some(on),
                        ..Default::default()
                    })
                })
            }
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
            Action::DeviceConnect(code) => self.start_session(&code),
            Action::DeviceInfo(device_id) => self.open_device_info(&device_id),
            Action::DeviceDisconnect(device_id) => self.disconnect_device_control(&device_id),
            Action::TakeoverConfirm => {
                // 先取出来：`close_modal` 会清掉它
                let target = self.takeover_target.take();
                self.close_modal()?;
                match target {
                    Some(code) => self.launch_session(&code, true),
                    None => Ok(()),
                }
            }
            Action::TakeoverCancel => self.close_modal(),
            Action::ConnectSubmit => {
                let text = self.find::<TextBox>("PeerCodeBox")?.Text()?.to_string();
                let digits = digit_of(&text);
                if digits.len() == 9 {
                    self.start_session(&digits)?;
                }
                Ok(())
            }
            Action::SessionDisconnect => {
                self.manual_disconnect = true;
                self.pending_reconnect_tick = None;
                // 「断开后锁定远程屏幕」：先请被控端锁屏，再断开。仅观看的会话没有控制权，
                // 不去锁对方的屏幕（和 macOS 一致；关闭确认卡片上也不提这一句）
                let lock_on_exit = self.prefs.lock().unwrap().lock_on_exit;
                if let Some(active) = self.session.as_ref() {
                    if lock_on_exit && !active.watch_only {
                        active.handle.request_lock_on_disconnect();
                    }
                    sess::disconnect(&active.handle);
                }
                Ok(())
            }
            Action::SessionReconnect => {
                let target = self.session.as_ref().map(|s| s.target_id.clone());
                if let Some(target) = target {
                    self.start_session(&target)?;
                }
                Ok(())
            }
            Action::StreamSettingPicked(setting, index) => {
                self.on_stream_setting_picked(setting, index)
            }
            Action::ToolToggle => self.on_tool_toggle(),
            Action::ToolTab(tab) => self.on_tool_tab(tab),
            Action::ToolTabUnchecked(tab) => self.on_tool_tab_unchecked(tab),
            Action::TerminalNew => self.on_terminal_new(),
            Action::TerminalClose => self.on_terminal_close(),
            Action::TerminalToBottom => {
                self.terminal.scroll_to_bottom();
                self.terminal_dirty = true;
                Ok(())
            }
            Action::TerminalLockSubmit => self.on_terminal_lock_submit(),
            Action::FileUploadPick => self.on_file_upload_pick(),
            Action::FileDownloadPick => self.on_file_download_pick(),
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
                    if let Some(handle) = self.host_rt.handle.as_ref() {
                        handle.set_allow_assist_file_transfer(on);
                    }
                }
                Ok(())
            }
            Action::HostToggle(on) => self.on_host_toggle(on),
            Action::HostApprove => self.on_host_approval(true),
            Action::HostReject => self.on_host_approval(false),
            Action::PromptCancel => self.on_prompt_cancel(),
            Action::SessionFullscreen => {
                if let Some(host) = self.session_host.as_ref() {
                    self.fullscreen = host.toggle_fullscreen();
                }
                self.sync_session_window_buttons()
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
            Action::SessionCloseRequested => self.show_session_close_prompt(),
            Action::SessionCloseCancel => self.hide_session_close_prompt(),
            Action::SessionCloseConfirm => {
                self.hide_session_close_prompt()?;
                crate::ui::session_window::confirm_close();
                Ok(())
            }
            Action::StageRectChanged(width, height) => {
                if let Some(active) = self.session.as_ref() {
                    active
                        .handle
                        .send(rc_client_core::session_bridge::SessionCommand::StageRect {
                            width,
                            height,
                        });
                }
                Ok(())
            }
            Action::DeviceToggleFav(device_id) => {
                self.history.lock().unwrap().toggle_favorite(&device_id);
                self.persist_history()?;
                self.render_devices()?;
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
                let value = self
                    .find_opt::<windows::UI::Xaml::Controls::TextBox>("RenamePromptInput")
                    .and_then(|b| b.Text().ok())
                    .map(|s| s.to_string())
                    .unwrap_or_default();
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
                let events = self.sender();
                self.set_busy(true)?;
                thread::spawn(move || {
                    let result = crate::biz::autostart::set_enabled(on).map(|_| on);
                    events.send(Event::AutoStartFinished(result));
                });
                Ok(())
            }
            Action::RenamePromptCancel => {
                self.rename_target = None;
                self.set_visible("RenamePromptOverlay", false)
            }
            Action::DeviceUnbind(device_id) => {
                self.set_busy(true)?;
                let manager = self.auth.manager();
                let events = self.sender();
                thread::spawn(move || {
                    let result = auth::remove_device(&manager, &device_id);
                    events.send(Event::DeviceActionFinished(result));
                });
                Ok(())
            }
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
            Action::UpdateDownload => self.open_update_link(true),
            Action::UpdateOpenPage => self.open_update_link(false),
            Action::UpdateAutoCheckToggled(on) => self.on_update_auto_check_toggled(on),
            // 关弹窗：只有解锁框关掉之后还需要提醒「仍然锁着」，其余的直接关
            Action::ModalClose => match self.chrome.modal {
                Some(pages::chrome::Modal::LockUnlock) => self.on_lock_dialog_dismissed(),
                _ => self.close_modal(),
            },
            // ===== 客户端安全锁定（流程在 pages/client_lock.rs） =====
            Action::OpenSecurityLock => self.on_open_security_lock(),
            Action::OpenLockSettings => self.on_open_lock_settings(),
            Action::LockSetupSubmit => self.on_lock_setup_submit(),
            Action::LockSetupCancel => self.close_modal(),
            Action::LockUnlockSubmit => self.on_lock_unlock_submit(),
            Action::LockRecoverLogout => self.on_lock_recover_logout(),
            Action::LockAutoAssistToggled(on) => self.on_lock_auto_assist_toggled(on),
            Action::LockAutoStartToggled(on) => self.on_lock_auto_start_toggled(on),
            // 设置页「允许远程唤醒本机」
            Action::WolToggled(on) => self.on_wol_toggled(on),
            Action::ToggleHostCodeVisibility => self.on_toggle_host_code_visibility(),
            // 验证方式旁边的齿轮：去设置页的「安全」tab 改自定义密码
            Action::OpenVerifySettings => {
                self.show_page(Page::Settings)?;
                self.apply_settings_tab(1)
            }
            Action::QualityChanged => {
                let selector: windows::UI::Xaml::Controls::Primitives::Selector =
                    self.find::<ComboBox>("QualityBox")?.cast()?;
                let index = selector.SelectedIndex()?;
                let preset =
                    sess::BITRATE_PRESETS[index.max(0) as usize % sess::BITRATE_PRESETS.len()];
                self.save_prefs_patch(|prefs| {
                    prefs.apply_stream_patch(rc_client_core::app_prefs::StreamPrefsPatch {
                        bitrate_preset: Some(preset.name.to_string()),
                        ..Default::default()
                    })
                })
            }
            // 设置页「日志」
            Action::LogToggled(on) => self.on_log_toggled(on),
            Action::DebugLogToggled(on) => self.on_debug_log_toggled(on),
            Action::LogLevelChanged => self.on_log_level_changed(),
            Action::LogRetentionChanged => self.on_log_retention_changed(),
            Action::OpenLogDir => self.on_open_log_dir(),
            Action::ExportLog => self.on_export_log(),
            Action::ClearLog => self.on_clear_log(),
            Action::HudToggled(on) => self.save_prefs_patch(|prefs| {
                prefs.apply_stream_patch(rc_client_core::app_prefs::StreamPrefsPatch {
                    show_hud: Some(on),
                    ..Default::default()
                })
            }),
            // 「静止画面无损文字锐化」：记进偏好，会话中当场开关（core v0.2.17）
            Action::RefineToggled(on) => self.on_refine_toggled(on),
            // 安全 tab 的开关：写入偏好并落盘，成功后页内提示，失败把开关拨回原位
            Action::EncryptToggled(on) => {
                let saved = self.on_security_toggle(
                    "EncryptToggle",
                    |prefs| {
                        prefs.apply_security_patch(rc_client_core::app_prefs::SecurityPrefsPatch {
                            default_encrypt_connection: Some(on),
                            ..Default::default()
                        })
                    },
                    "已保存安全设置：新会话与被控端的局域网直连按新的加密设置生效",
                )?;
                if saved {
                    // 被控端局域网直连监听是否强制 mTLS 跟着这个开关走
                    let manager = self.auth.manager();
                    let _ = self.host_rt.refresh_mtls(&manager, on);
                }
                Ok(())
            }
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
                let local = self.local_device_id();
                self.disconnect_device_control(&local)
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
    let dict = XamlReader::Load(include_str!("../ui/assets/styles.xaml"))
        .map_err(|e| {
            windows::core::Error::new(e.code(), HSTRING::from(format!("styles parse: {e}")))
        })?
        .cast::<windows::UI::Xaml::ResourceDictionary>()
        .map_err(|e| {
            windows::core::Error::new(e.code(), HSTRING::from(format!("styles cast: {e}")))
        })?;
    let app = Application::Current().map_err(|e| {
        windows::core::Error::new(e.code(), HSTRING::from(format!("App::Current: {e}")))
    })?;
    let res = app.Resources().map_err(|e| {
        windows::core::Error::new(e.code(), HSTRING::from(format!("Resources: {e}")))
    })?;
    let merged = res.MergedDictionaries().map_err(|e| {
        windows::core::Error::new(e.code(), HSTRING::from(format!("MergedDicts: {e}")))
    })?;
    merged
        .Append(&dict)
        .map_err(|e| windows::core::Error::new(e.code(), HSTRING::from(format!("Append: {e}"))))?;
    Ok(())
}

fn digit_of(text: &str) -> String {
    text.chars().filter(|c| c.is_ascii_digit()).collect()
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
}
