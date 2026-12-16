use std::{
    cell::RefCell,
    ptr,
    sync::atomic::{AtomicBool, AtomicU8, Ordering},
};

use windows::{
    core::{Error, Interface, Result, HSTRING, PCWSTR},
    Win32::{
        Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, MONITORINFO,
            MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
        },
        System::{
            LibraryLoader::GetModuleHandleW,
            RemoteDesktop::{
                WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
                NOTIFY_FOR_THIS_SESSION,
            },
            WinRT::Xaml::IDesktopWindowXamlSourceNative2,
        },
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
    UI::Xaml::{
        Controls::Primitives::ButtonBase,
        FrameworkElement,
        Hosting::{DesktopWindowXamlSource, WindowsXamlManager},
    },
};

pub const UI_EVENT: u32 = WM_APP + 1;

/// `UI_EVENT` 合并唤醒标志：避免高频鼠标/渲染通知把 Win32 10,000 消息队列打满。
/// 消费前（`show_and_run` 的 `UI_EVENT`/`WM_TIMER` 与 `window_proc` 的 `UI_EVENT` 模态循环自愈）均清零。
static UI_WAKE_PENDING: AtomicBool = AtomicBool::new(false);
/// 主窗口 WTS 锁屏通知注册标志（避免 `WM_DESTROY` 与 `Drop` 重复反注册）。
static MAIN_WTS_REGISTERED: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// 主窗口 WTS 锁屏/解锁事件转发桥（仅 UI 线程读写，绝不跨借用做外部调用）。
    static MAIN_WTS_BRIDGE: RefCell<Option<(crate::app::actions::Events, crate::app::session_pointer::SessionPointerBridge)>> =
        const { RefCell::new(None) };
    /// 辅助独立窗口（如远程终端窗口）的 XAML Island 预翻译表（仅 UI 线程读写；调用前先克隆并释放借用防重入）。
    static AUX_XAML_ISLANDS: RefCell<Vec<(HWND, IDesktopWindowXamlSourceNative2)>> =
        const { RefCell::new(Vec::new()) };
}

/// 登记辅助窗口的 XAML Island `PreTranslateMessage` 桥接（仅 UI 线程调用）。
pub fn register_aux_xaml_source(hwnd: HWND, native: IDesktopWindowXamlSourceNative2) {
    if hwnd.0 == 0 {
        return;
    }
    let mut replaced: Option<IDesktopWindowXamlSourceNative2> = None;
    AUX_XAML_ISLANDS.with(|slot| {
        if let Ok(mut list) = slot.try_borrow_mut() {
            if let Some((_, existing)) = list.iter_mut().find(|(h, _)| *h == hwnd) {
                replaced = Some(std::mem::replace(existing, native));
            } else {
                list.push((hwnd, native));
            }
        }
    });
    // 借用释放后再丢弃旧 COM 引用，避免 IUnknown::Release 重入 WndProc 造成 BorrowMutError。
    drop(replaced);
}

/// 注销辅助窗口的 XAML Island 预翻译桥接（在 `source.Close()` 与 `DestroyWindow` 之前调用）。
pub fn unregister_aux_xaml_source(hwnd: HWND) {
    if hwnd.0 == 0 {
        return;
    }
    let mut removed: Vec<IDesktopWindowXamlSourceNative2> = Vec::new();
    AUX_XAML_ISLANDS.with(|slot| {
        if let Ok(mut list) = slot.try_borrow_mut() {
            let mut idx = 0;
            while idx < list.len() {
                if list[idx].0 == hwnd {
                    removed.push(list.swap_remove(idx).1);
                } else {
                    idx += 1;
                }
            }
        }
    });
    drop(removed);
}

fn clear_aux_xaml_sources() {
    let drained = AUX_XAML_ISLANDS.with(|slot| {
        slot.try_borrow_mut()
            .map(|mut list| std::mem::take(&mut *list))
            .unwrap_or_default()
    });
    drop(drained);
}

fn hwnd_belongs_to_host(msg_hwnd: HWND, host: HWND) -> bool {
    if msg_hwnd.0 == 0 || host.0 == 0 {
        return false;
    }
    if msg_hwnd == host {
        return true;
    }
    unsafe {
        if IsChild(host, msg_hwnd).as_bool() {
            return true;
        }
        GetAncestor(msg_hwnd, GA_ROOTOWNER) == host
    }
}

fn find_aux_xaml_source(msg_hwnd: HWND) -> Option<IDesktopWindowXamlSourceNative2> {
    if msg_hwnd.0 == 0 {
        return None;
    }
    AUX_XAML_ISLANDS.with(|slot| {
        let list = slot.try_borrow().ok()?;
        for (host, native) in list.iter() {
            if hwnd_belongs_to_host(msg_hwnd, *host) {
                return Some(native.clone());
            }
        }
        None
    })
}

fn snapshot_aux_xaml_sources() -> Vec<IDesktopWindowXamlSourceNative2> {
    AUX_XAML_ISLANDS.with(|slot| {
        slot.try_borrow()
            .map(|list| list.iter().map(|(_, n)| n.clone()).collect())
            .unwrap_or_default()
    })
}

/// 合并投递一次 `UI_EVENT` 至主窗口（无锁、零风暴、失败自动回滚）。
pub fn post_ui_event(hwnd_raw: isize) {
    if hwnd_raw == 0 {
        return;
    }
    if !UI_WAKE_PENDING.swap(true, Ordering::AcqRel) {
        let ok = unsafe { PostMessageW(HWND(hwnd_raw), UI_EVENT, None, None) };
        if !ok.as_bool() {
            UI_WAKE_PENDING.store(false, Ordering::Release);
        }
    }
}

/// 注册主窗口 WTS 锁屏/解锁通知的 FIFO 事件转发桥（`App::new` 时调用）。
pub(crate) fn register_wts_bridge(
    events: crate::app::actions::Events,
    bridge: crate::app::session_pointer::SessionPointerBridge,
) {
    MAIN_WTS_BRIDGE.with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            *guard = Some((events, bridge));
        }
    });
}

fn unregister_wts_bridge() {
    MAIN_WTS_BRIDGE.with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            *guard = None;
        }
    });
}

/// 主窗口回到过前台（`WM_ACTIVATE`）：App 每轮 dispatch 取走一次，用来做「回到前台刷新设备列表」。
static FOREGROUND_GAINED: AtomicBool = AtomicBool::new(false);

/// 取出并清除「主窗口回到前台」标记。
pub fn take_foreground_gained() -> bool {
    FOREGROUND_GAINED.swap(false, Ordering::SeqCst)
}

/// 主窗口消息循环的退出语义分类（严格区分「仅退 UI」「OS 注销/关机」「整体退出」「自更新重启」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ExitKind {
    /// 尚未触发退出。
    None = 0,
    /// 代理模式下空闲关闭主窗：退出 `rc-ui` 释放 XAML/WinRT 内存，**不动后台代理与守护服务**。
    CloseUiOnly = 1,
    /// Windows 注销或关机（`WM_ENDSESSION`）：快速停本进程出站会话，**绝不发 `Quit` / `standdown()`**。
    OsSessionEnding = 2,
    /// 用户主动整体退出（菜单「完全退出应用」/ 托盘「退出」/ `CLOSE_TO_TRAY=false` 关窗）：同步退出后台并 `standdown()`。
    FullExit = 3,
    /// 自更新安装程序已启动：退出 `rc-ui` 让位给安装程序，**绝不写 `ManualStop=1`**。
    UpdateExit = 4,
}

impl ExitKind {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::CloseUiOnly,
            2 => Self::OsSessionEnding,
            3 => Self::FullExit,
            4 => Self::UpdateExit,
            _ => Self::None,
        }
    }
}

/// 客户端安全锁定期间，关窗被拦下：App 把它变成解锁弹窗，而不是退出。
static CLOSE_GUARD: AtomicBool = AtomicBool::new(false);
static CLOSE_BLOCKED: AtomicBool = AtomicBool::new(false);
/// 关闭主窗口时是否隐藏到系统托盘而不终止进程。
static CLOSE_TO_TRAY: AtomicBool = AtomicBool::new(true);
/// 当前进程是否运行在用户态代理模式（信令与被控由常驻 `rc-host-agent` 持有）。
static PROXY_MODE: AtomicBool = AtomicBool::new(false);
/// 代理模式下是否存在任一在途操作守卫（为真时点 `×` 降级 `SW_HIDE`，绝不退出 `rc-ui`）。
static HIDE_INSTEAD_OF_CLOSE_UI: AtomicBool = AtomicBool::new(false);
/// 当前消息循环退出原因（[`ExitKind`]）。
static EXIT_KIND: AtomicU8 = AtomicU8::new(ExitKind::None as u8);
/// `WM_ENDSESSION` 是否属于 Windows 注销（`ENDSESSION_LOGOFF = 0x8000_0000`）。
static OS_SESSION_LOGOFF: AtomicBool = AtomicBool::new(false);
/// 当前存在活跃或正在退役的独立全屏 HWND：关窗/退出需先异步确认交换链释放再 `PostQuitMessage`（§5.4.3）。
static IMMERSIVE_EXIT_GUARD: AtomicBool = AtomicBool::new(false);
/// 消息循环仍在运行且收到了退出请求，等待 App 启动异步退役并收尾。
static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);

/// 开 / 关「关窗拦截」（客户端安全锁定用）。
pub fn set_close_guard(on: bool) {
    CLOSE_GUARD.store(on, Ordering::SeqCst);
}

/// 同步「关闭主窗口时隐藏到系统托盘」策略开关。
pub fn set_close_to_tray(on: bool) {
    CLOSE_TO_TRAY.store(on, Ordering::SeqCst);
}

/// 标记当前 `rc-ui` 是否运行在用户态代理模式。
pub fn set_proxy_mode(on: bool) {
    PROXY_MODE.store(on, Ordering::SeqCst);
}

/// 同步代理模式下的 12 项在途操作守卫：为真时点主窗 `×` 降级 `SW_HIDE` 而不退出 `rc-ui`。
pub fn set_hide_instead_of_close_ui(hide: bool) {
    HIDE_INSTEAD_OF_CLOSE_UI.store(hide, Ordering::SeqCst);
}

/// 主动请求整应用退出（跳过隐藏到托盘逻辑并置位 `ExitKind::FullExit`）。
pub fn request_force_exit(hwnd: HWND) {
    EXIT_KIND.store(ExitKind::FullExit as u8, Ordering::SeqCst);
    unsafe {
        let _ = PostMessageW(hwnd, WM_CLOSE, None, None);
    }
}

/// 自更新安装程序已启动：请求退出 `rc-ui`（**不写 `ManualStop=1`**，不发 `Request::Quit`）。
pub fn request_update_exit(hwnd: HWND) {
    EXIT_KIND.store(ExitKind::UpdateExit as u8, Ordering::SeqCst);
    unsafe {
        let _ = PostMessageW(hwnd, WM_CLOSE, None, None);
    }
}

/// 仅退出前台 `rc-ui` 进程（供代理模式看门狗或空闲关窗用，不动后台代理与守护服务）。
pub fn request_close_ui_only(hwnd: HWND) {
    EXIT_KIND.store(ExitKind::CloseUiOnly as u8, Ordering::SeqCst);
    unsafe {
        let _ = PostMessageW(hwnd, WM_CLOSE, None, None);
    }
}

/// 查询当前消息循环退出原因分类。
pub fn exit_kind() -> ExitKind {
    ExitKind::from_u8(EXIT_KIND.load(Ordering::SeqCst))
}

/// 查询本次 `WM_ENDSESSION` 是否为 Windows 注销（独立回退模式下发 `ByeReason::SessionSwitching` 用）。
pub fn is_os_session_logoff() -> bool {
    OS_SESSION_LOGOFF.load(Ordering::SeqCst)
}

/// 标记当前是否存在活跃或退役中的独立全屏 HWND，用于协调普通关窗/托盘退出的异步退役窗口。
pub fn set_immersive_exit_guard(active: bool) {
    IMMERSIVE_EXIT_GUARD.store(active, Ordering::SeqCst);
}

/// 取出并清除待处理的异步退出请求标记。
pub fn take_quit_requested() -> bool {
    QUIT_REQUESTED.swap(false, Ordering::SeqCst)
}

/// 完成异步退役（或超时转异常收尾）后真正结束主消息循环。
pub fn complete_quit() {
    IMMERSIVE_EXIT_GUARD.store(false, Ordering::SeqCst);
    unsafe {
        PostQuitMessage(0);
    }
}

/// 取出并清除「刚才有人想关窗但被拦下了」标记。
pub fn take_close_blocked() -> bool {
    CLOSE_BLOCKED.swap(false, Ordering::SeqCst)
}

/// 用系统默认程序打开一个链接：网页交给浏览器，安装包的下载地址也交给浏览器。
pub fn open_url(url: &str) -> std::result::Result<(), String> {
    use windows58::core::PCWSTR;
    use windows58::Win32::UI::Shell::ShellExecuteW;
    use windows58::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let operation: Vec<u16> = "open\0".encode_utf16().collect();
    let target: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    // ShellExecuteW 的约定：返回值不超过 32 表示没打开成功
    // SAFETY: 两个字符串都以 0 结尾，调用期间一直有效；不持有任何指针。
    let handle = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(operation.as_ptr()),
            PCWSTR(target.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    if handle.0 as isize <= 32 {
        Err(format!(
            "系统没有响应打开链接的请求（代码 {}）",
            handle.0 as isize
        ))
    } else {
        Ok(())
    }
}

/// 通过系统外壳启动安装包（支持弹出 UAC 提权提示）。
pub fn launch_installer(path: &std::path::Path, args: &str) -> std::result::Result<(), String> {
    use windows58::core::PCWSTR;
    use windows58::Win32::UI::Shell::ShellExecuteW;
    use windows58::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let operation: Vec<u16> = "open\0".encode_utf16().collect();
    let target: Vec<u16> = path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let params: Vec<u16> = args.encode_utf16().chain(std::iter::once(0)).collect();
    let params_ptr = if args.is_empty() {
        PCWSTR::null()
    } else {
        PCWSTR(params.as_ptr())
    };
    // SAFETY: 三个字符串在调用期间均以 0 结尾且保持有效，不保留裸指针。
    let handle = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(operation.as_ptr()),
            PCWSTR(target.as_ptr()),
            params_ptr,
            None,
            SW_SHOWNORMAL,
        )
    };
    let code = handle.0 as isize;
    if code <= 32 {
        if code == 5 || code == 1223 {
            Err("已取消管理员授权，未安装更新".to_string())
        } else {
            Err(format!("启动安装程序失败（系统返回代码 {code}）"))
        }
    } else {
        Ok(())
    }
}

/// 「另存为」对话框（导出日志用）。返回 `None` 表示用户取消了。
///
/// `filter_name` 是下拉里显示的类型名（如「RabbitControl 日志」），`filter_spec` 是通配符
/// （如 `*.zip`）；扩展名固定按 `zip` 补全。
pub fn save_file_dialog(
    owner: HWND,
    title: &str,
    filter_name: &str,
    filter_spec: &str,
    default_name: &str,
) -> std::result::Result<Option<std::path::PathBuf>, String> {
    use windows58::core::{HRESULT, PCWSTR as Pcstr58};
    use windows58::Win32::Foundation::{ERROR_CANCELLED, HWND as Hwnd58};
    use windows58::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
    use windows58::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows58::Win32::UI::Shell::{FileSaveDialog, IFileSaveDialog, SIGDN_FILESYSPATH};

    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(std::iter::once(0)).collect() };
    let title = wide(title);
    let filter_name = wide(filter_name);
    let filter_spec = wide(filter_spec);
    let default_name = wide(default_name);
    let extension = wide("zip");
    let filters = [COMDLG_FILTERSPEC {
        pszName: Pcstr58(filter_name.as_ptr()),
        pszSpec: Pcstr58(filter_spec.as_ptr()),
    }];
    let failed = |err: windows58::core::Error| format!("打不开保存对话框：{err}");
    // SAFETY: 字符串都以 0 结尾且在对话框关闭前一直有效；COM 已由主界面线程初始化。
    unsafe {
        let dialog: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).map_err(failed)?;
        dialog.SetTitle(Pcstr58(title.as_ptr())).map_err(failed)?;
        dialog.SetFileTypes(&filters).map_err(failed)?;
        dialog
            .SetFileName(Pcstr58(default_name.as_ptr()))
            .map_err(failed)?;
        dialog
            .SetDefaultExtension(Pcstr58(extension.as_ptr()))
            .map_err(failed)?;
        // 两个 crate 的 HWND 都只是句柄的裸指针包装（0.37 那边存的是 isize）
        let owner58 = Hwnd58(owner.0 as *mut core::ffi::c_void);
        if let Err(err) = dialog.Show(owner58) {
            if err.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(format!("保存对话框没有完成：{err}"));
        }
        let item = dialog.GetResult().map_err(failed)?;
        let path = item.GetDisplayName(SIGDN_FILESYSPATH).map_err(failed)?;
        let text = path.to_string();
        CoTaskMemFree(Some(path.0 as *const core::ffi::c_void));
        Ok(Some(std::path::PathBuf::from(text.map_err(|err| {
            format!("保存路径不是有效的文本：{err}")
        })?)))
    }
}

/// 在资源管理器里选中某个文件（导出完成后定位到刚生成的文件）。
pub fn reveal_in_explorer(path: &std::path::Path) -> std::result::Result<(), String> {
    use windows58::core::PCWSTR;
    use windows58::Win32::UI::Shell::ShellExecuteW;
    use windows58::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let operation: Vec<u16> = "open\0".encode_utf16().collect();
    let program: Vec<u16> = "explorer.exe\0".encode_utf16().collect();
    // `/select,"路径"`：路径可能带空格，要加引号
    let arguments: Vec<u16> = format!("/select,\"{}\"", path.display())
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: 三个字符串都以 0 结尾，调用期间一直有效；不持有任何指针。
    let handle = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(operation.as_ptr()),
            PCWSTR(program.as_ptr()),
            PCWSTR(arguments.as_ptr()),
            None,
            SW_SHOWNORMAL,
        )
    };
    if handle.0 as isize <= 32 {
        Err(format!(
            "系统没有响应打开资源管理器的请求（代码 {}）",
            handle.0 as isize
        ))
    } else {
        Ok(())
    }
}

/// 设计基准逻辑尺寸（含标题栏）。布局按此坐标书写；窗口物理尺寸 =
/// 逻辑尺寸 × DPI × 小屏适配系数（由 App 在 DPI 变化时重设）。
pub const DESIGN_WIDTH: f64 = 1000.0;
pub const DESIGN_HEIGHT: f64 = 660.0;
const TIMER_ID: usize = 1;
/// UI 轮询周期（信令事件/在线状态/动效驱动）。
pub const TIMER_PERIOD_MS: u32 = 50;

pub struct Shell {
    native: IDesktopWindowXamlSourceNative2,
    source: DesktopWindowXamlSource,
    manager: WindowsXamlManager,
    window: Window,
    hwnd: HWND,
    drag_gen: u64,
}

impl Shell {
    pub fn new() -> Result<Self> {
        let window = Window::new()?;
        let manager = WindowsXamlManager::InitializeForCurrentThread()?;
        let source = DesktopWindowXamlSource::new()?;
        let native: IDesktopWindowXamlSourceNative2 = source.cast()?;
        unsafe {
            native.AttachToWindow(window.0)?;
            let island = native.WindowHandle()?;
            SetWindowLongPtrW(window.0, GWLP_USERDATA, island.0);
            fit_island(window.0, island, true)?;
            resize_to_design(window.0, GetDpiForWindow(window.0));
            SetTimer(window.0, TIMER_ID, TIMER_PERIOD_MS, None);
            if WTSRegisterSessionNotification(window.0, NOTIFY_FOR_THIS_SESSION).as_bool() {
                MAIN_WTS_REGISTERED.store(true, Ordering::Release);
            } else {
                tracing::warn!("主窗口 WTS 会话通知注册失败（本机锁屏释放按键不可用）");
            }
        }
        let hwnd = window.0;
        let drag_gen = crate::ui::title_drag::next_window_gen();
        Ok(Self {
            native,
            source,
            manager,
            window,
            hwnd,
            drag_gen,
        })
    }

    /// `content` 是真正显示的根；`names` 是按名字找标题栏拖动区与窗口按钮的范围
    /// （显示的根可以是一个把界面根包起来的外层容器）。
    pub fn set_content(&self, content: &FrameworkElement, names: &FrameworkElement) -> Result<()> {
        attach_caption(names, self.hwnd, self.drag_gen)?;
        self.source.SetContent(content)
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// 跨线程 UI 通知句柄（Clone 便宜，无锁 `Send + Sync`；XAML 对象不可经此传递）。
    pub fn notifier(&self) -> ShellNotifier {
        ShellNotifier { hwnd: self.hwnd }
    }

    pub fn show_and_run(&self, mut on_event: impl FnMut(bool) -> Result<()>) -> Result<()> {
        unsafe {
            ShowWindow(
                self.window.0,
                if crate::ui::no_activate() {
                    SW_SHOWNOACTIVATE
                } else {
                    SW_SHOWNORMAL
                },
            );
            let mut msg = MSG::default();
            let mut last_tick = std::time::Instant::now();
            let tick_interval = std::time::Duration::from_millis(TIMER_PERIOD_MS as u64);
            loop {
                match GetMessageW(&mut msg, None, 0, 0).0 {
                    -1 => return Err(Error::from_win32()),
                    0 => return Ok(()),
                    _ if msg.hwnd == self.window.0 && msg.message == UI_EVENT => {
                        UI_WAKE_PENDING.swap(false, Ordering::AcqRel);
                        // Win32 低优先级 WM_TIMER 在高频输入 UI_EVENT 下可能被持续饿死；
                        // 超过一个 tick 间隔时借 UI_EVENT 顺带驱动一次 tick，确保 HUD/会话更新不饿死。
                        let tick_due = last_tick.elapsed() >= tick_interval;
                        if tick_due {
                            last_tick = std::time::Instant::now();
                        }
                        on_event(tick_due)?;
                    }
                    _ if msg.hwnd == self.window.0
                        && msg.message == WM_TIMER
                        && msg.wParam.0 == TIMER_ID =>
                    {
                        UI_WAKE_PENDING.swap(false, Ordering::AcqRel);
                        last_tick = std::time::Instant::now();
                        on_event(true)?;
                    }
                    _ => {
                        let mut handled = BOOL::default();
                        if let Some(aux_native) = find_aux_xaml_source(msg.hwnd) {
                            let _ = aux_native.PreTranslateMessage(&msg, &mut handled);
                        } else {
                            self.native.PreTranslateMessage(&msg, &mut handled)?;
                            // 独立 XAML Island 弹出的无主 Popup（如 ToolTip/Menu）兜底按快照轮询
                            if !handled.as_bool() && !hwnd_belongs_to_host(msg.hwnd, self.window.0)
                            {
                                for aux_native in snapshot_aux_xaml_sources() {
                                    let _ = aux_native.PreTranslateMessage(&msg, &mut handled);
                                    if handled.as_bool() {
                                        break;
                                    }
                                }
                            }
                        }
                        // 会话舞台上的系统光标（鼠标模式）：XAML 的输入站点自己设光标，宿主窗口
                        // 管不到，所以在这里接管（见 `ui::cursor` 的模块文档）
                        if crate::ui::cursor::swallow(msg.hwnd.0, msg.message, msg.lParam.0) {
                            continue;
                        }
                        if !handled.as_bool() {
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        crate::ui::cursor::after_dispatch(msg.hwnd.0);
                    }
                }
            }
        }
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        clear_aux_xaml_sources();
        crate::ui::title_drag::unregister_window_gen(self.window.0 .0, self.drag_gen);
        unregister_wts_bridge();
        unsafe {
            if MAIN_WTS_REGISTERED.swap(false, Ordering::AcqRel) {
                let _ = WTSUnRegisterSessionNotification(self.window.0);
            }
            KillTimer(self.window.0, TIMER_ID);
            SetWindowLongPtrW(self.window.0, GWLP_USERDATA, 0);
            let _ = self.source.Close();
            let _ = self.manager.Close();
        }
    }
}

/// 跨线程 UI 通知句柄（仅封装 `HWND(isize)`，天然 `Send + Sync`）。
#[derive(Clone, Copy)]
pub struct ShellNotifier {
    hwnd: HWND,
}

impl ShellNotifier {
    /// 唤醒 UI 线程排空事件队列（经 `UI_WAKE_PENDING` 合并防消息风暴）。
    pub fn notify(&self) {
        post_ui_event(self.hwnd.0);
    }
}

// 使用指针捕获与屏幕坐标直移替代系统模态移动循环，避免与 XAML Island 消息泵冲突导致卡顿或失效。
fn attach_caption(root: &FrameworkElement, hwnd: HWND, drag_gen: u64) -> Result<()> {
    // 登录浮层覆盖标题栏时，顶部 40px 拖动条接管拖动。
    // 缺失元素只跳过不报错——拖动是增强功能，不应阻塞启动。
    for name in ["DragRegion", "LoginDragRegion"] {
        if root.FindName(name).is_err() {
            tracing::warn!("[attach_caption] 拖动区 {name} 不存在，跳过");
            continue;
        }
        crate::ui::title_drag::bind_drag_region(root, name, hwnd, drag_gen, false)?;
    }
    // 登录态沉浸式按钮（与标题栏共用系统命令）
    for (name, command) in [("LoginMinimize", SC_MINIMIZE), ("LoginClose", SC_CLOSE)] {
        let button: ButtonBase = match root.FindName(name) {
            Ok(b) => b.cast()?,
            Err(_) => continue, // 登录后元素仍在（浮层隐藏），找不到才算异常
        };
        button.Click(windows::UI::Xaml::RoutedEventHandler::new(move |_, _| {
            unsafe {
                PostMessageW(hwnd, WM_SYSCOMMAND, WPARAM(command as usize), None);
            }
            Ok(())
        }))?;
    }

    for (name, command) in [("Minimize", SC_MINIMIZE), ("CloseWindow", SC_CLOSE)] {
        let button: ButtonBase = root.FindName(name)?.cast()?;
        button.Click(windows::UI::Xaml::RoutedEventHandler::new(move |_, _| {
            unsafe {
                PostMessageW(hwnd, WM_SYSCOMMAND, WPARAM(command as usize), None);
            }
            Ok(())
        }))?;
    }
    Ok(())
}

struct Window(HWND);

impl Window {
    fn new() -> Result<Self> {
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let name = HSTRING::from("RabbitControlWindow");
            let class = WNDCLASSW {
                hInstance: instance,
                lpszClassName: PCWSTR(name.as_wide().as_ptr()),
                lpfnWndProc: Some(window_proc),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                return Err(Error::from_win32());
            }
            // 物理尺寸先按 96DPI 占位，attach 后按真实 DPI 重设。
            let (x, y) = centered_origin(DESIGN_WIDTH as i32, DESIGN_HEIGHT as i32);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class.lpszClassName,
                "RabbitControl",
                // 固定窗口：无 THICKFRAME / MAXIMIZEBOX，仅拖动 + 最小化 + 关闭。
                WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN,
                x,
                y,
                DESIGN_WIDTH as i32,
                DESIGN_HEIGHT as i32,
                None,
                None,
                instance,
                ptr::null(),
            );
            if hwnd.0 == 0 {
                return Err(Error::from_win32());
            }
            // 窗口/任务栏图标：build.rs 嵌入的 exe 资源（ID 1）。
            if let Ok(big) = LoadImageW(
                instance,
                PCWSTR(1 as _),
                IMAGE_ICON,
                GetSystemMetrics(SM_CXICON),
                GetSystemMetrics(SM_CYICON),
                LR_DEFAULTSIZE | LR_SHARED,
            ) {
                SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_BIG as usize), LPARAM(big.0));
            }
            if let Ok(small) = LoadImageW(
                instance,
                PCWSTR(1 as _),
                IMAGE_ICON,
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CYSMICON),
                LR_DEFAULTSIZE | LR_SHARED,
            ) {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    WPARAM(ICON_SMALL as usize),
                    LPARAM(small.0),
                );
            }
            // DWM 阴影（WS_POPUP 窗口需要 ExtendFrame 激活）+ Win11 圆角。
            let margins = windows::Win32::UI::Controls::MARGINS {
                cxLeftWidth: 0,
                cxRightWidth: 0,
                cyTopHeight: 0,
                cyBottomHeight: 1,
            };
            let _ = windows::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea(hwnd, &margins);
            let pref = windows::Win32::Graphics::Dwm::DWM_WINDOW_CORNER_PREFERENCE(
                windows::Win32::Graphics::Dwm::DWMWCP_ROUND.0,
            );
            let _ = windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
                hwnd,
                windows::Win32::Graphics::Dwm::DWMWA_WINDOW_CORNER_PREFERENCE,
                &pref as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<windows::Win32::Graphics::Dwm::DWM_WINDOW_CORNER_PREFERENCE>()
                    as u32,
            );
            Ok(Self(hwnd))
        }
    }
}

/// 按「设计逻辑尺寸 × DPI × 小屏适配系数」设置窗口物理尺寸并居中到当前工作区。
unsafe fn resize_to_design(hwnd: HWND, dpi: u32) {
    let scale = dpi as f64 / 96.0 * small_screen_fit(hwnd, dpi);
    let width = (DESIGN_WIDTH * scale).round() as i32;
    let height = (DESIGN_HEIGHT * scale).round() as i32;
    let (x, y) = centered_origin(width, height);
    SetWindowPos(
        hwnd,
        None,
        x,
        y,
        width,
        height,
        SWP_NOACTIVATE | SWP_NOZORDER,
    );
}

/// 小屏适配系数：把工作区换算成逻辑尺寸后装不下设计尺寸（1000×660）时，窗口和内容
/// 一起等比缩小；放得下就是 1.0。
///
/// 工作区是物理像素，要先除以缩放比例再和逻辑尺寸比——直接拿物理像素去除 1000×660，
/// 在 1366×768 @125% 这类「逻辑工作区比窗口矮」的机器上会算成「放得下」，实际窗口底部
/// 被挤出屏幕，而主窗口又不能拖大缩小，下面那截内容根本够不着。
pub fn small_screen_fit(hwnd: HWND, real_dpi: u32) -> f64 {
    let Some((left, top, right, bottom)) = work_area(hwnd) else {
        return 1.0;
    };
    let dpi = crate::ui::debug_hooks::fake_dpi()
        .unwrap_or(real_dpi)
        .max(96) as f64;
    let work_w = (right - left) as f64 * 96.0 / dpi;
    let work_h = (bottom - top) as f64 * 96.0 / dpi;
    (work_w / DESIGN_WIDTH).min(work_h / DESIGN_HEIGHT).min(1.0)
}

/// 当前显示器工作区（物理像素）。
pub fn work_area(hwnd: HWND) -> Option<(i32, i32, i32, i32)> {
    if let Some(fake) = crate::ui::debug_hooks::fake_work_area() {
        return Some(fake);
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let ok = unsafe {
        GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info).as_bool()
    };
    ok.then_some((
        info.rcWork.left,
        info.rcWork.top,
        info.rcWork.right,
        info.rcWork.bottom,
    ))
}

unsafe fn centered_origin(width: i32, height: i32) -> (i32, i32) {
    let mut cursor = POINT::default();
    let _ = GetCursorPos(&mut cursor);
    let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTOPRIMARY);
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if GetMonitorInfoW(monitor, &mut info).as_bool() {
        let work_w = info.rcWork.right - info.rcWork.left;
        let work_h = info.rcWork.bottom - info.rcWork.top;
        return (
            info.rcWork.left + ((work_w - width) / 2).max(0),
            info.rcWork.top + ((work_h - height) / 2).max(0),
        );
    }
    (CW_USEDEFAULT, CW_USEDEFAULT)
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.0);
        }
    }
}

unsafe fn fit_island(parent: HWND, island: HWND, show: bool) -> Result<()> {
    let mut rect = RECT::default();
    GetClientRect(parent, &mut rect).ok()?;
    let mut flags = SWP_NOACTIVATE | SWP_NOZORDER;
    if show {
        flags |= SWP_SHOWWINDOW;
    }
    SetWindowPos(island, None, 0, 0, rect.right, rect.bottom, flags).ok()
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_GETMINMAXINFO => {
            let result = DefWindowProcW(hwnd, msg, w, l);
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(monitor, &mut info).as_bool() {
                let limits = &mut *(l.0 as *mut MINMAXINFO);
                limits.ptMaxPosition = POINT {
                    x: info.rcWork.left - info.rcMonitor.left,
                    y: info.rcWork.top - info.rcMonitor.top,
                };
                limits.ptMaxSize = POINT {
                    x: info.rcWork.right - info.rcWork.left,
                    y: info.rcWork.bottom - info.rcWork.top,
                };
            }
            return result;
        }
        WM_NCCALCSIZE if w.0 != 0 => {
            // 无边框：客户区即整个窗口（保留 1px 顶边避免残影）。
            let params = l.0 as *mut NCCALCSIZE_PARAMS;
            let top = (*params).rgrc[0].top;
            DefWindowProcW(hwnd, msg, w, l);
            (*params).rgrc[0].top = top + 1;
            return LRESULT(0);
        }
        WM_SIZE => {
            let island = HWND(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
            if island.0 != 0 {
                let _ = fit_island(hwnd, island, false);
            }
        }
        UI_EVENT => {
            // 模态循环（缩放/文件对话框/系统菜单）可能直接把 UI_EVENT 分发到 window_proc；
            // 必须在此清零合并标志，杜绝模态循环结束后 UI_WAKE_PENDING 永久卡死。
            UI_WAKE_PENDING.swap(false, Ordering::AcqRel);
        }
        WM_WTSSESSION_CHANGE => {
            let event_code = w.0 as u32;
            if event_code == WTS_SESSION_LOCK || event_code == WTS_SESSION_UNLOCK {
                let locked = event_code == WTS_SESSION_LOCK;
                let pair =
                    MAIN_WTS_BRIDGE.with(|slot| slot.try_borrow().ok().and_then(|g| g.clone()));
                if let Some((events, bridge)) = pair {
                    if locked {
                        crate::ui::shortcut_hook::clear_all_swallowed();
                        bridge.clear_capture_ledger();
                    }
                    events.send(crate::app::actions::Event::OsScreenLockChanged(locked));
                }
            }
        }
        // DPI 变化：按新 DPI 重设窗口物理尺寸，并通知 App 重算根缩放。
        WM_DPICHANGED => {
            resize_to_design(hwnd, GetDpiForWindow(hwnd));
            post_ui_event(hwnd.0);
        }
        // 回到前台：记一笔并唤醒 App（它按冷却时间决定要不要刷新设备列表）；
        // 失活时统一取消本窗口进行中的标题栏拖动，避免焦点切走后状态残留。
        WM_ACTIVATE => {
            if (w.0 & 0xffff) as u32 == WA_INACTIVE {
                crate::ui::title_drag::cancel_for_hwnd(hwnd.0);
            } else {
                FOREGROUND_GAINED.store(true, Ordering::SeqCst);
            }
            post_ui_event(hwnd.0);
        }
        WM_DESTROY => {
            crate::ui::title_drag::unregister_hwnd(hwnd.0);
            unregister_wts_bridge();
            if MAIN_WTS_REGISTERED.swap(false, Ordering::AcqRel) {
                let _ = WTSUnRegisterSessionNotification(hwnd);
            }
        }
        WM_QUERYENDSESSION => return LRESULT(1),
        WM_ENDSESSION if w.0 != 0 => {
            // OS 注销或关机：绝不置位 FullExit，避免误发 Request::Quit 或写入 ManualStop=1
            const ENDSESSION_LOGOFF: u32 = 0x8000_0000;
            OS_SESSION_LOGOFF.store((l.0 as u32 & ENDSESSION_LOGOFF) != 0, Ordering::SeqCst);
            EXIT_KIND.store(ExitKind::OsSessionEnding as u8, Ordering::SeqCst);
            PostQuitMessage(0);
        }
        WM_CLOSE => {
            let kind = exit_kind();
            if kind != ExitKind::None {
                if IMMERSIVE_EXIT_GUARD.load(Ordering::SeqCst) {
                    QUIT_REQUESTED.store(true, Ordering::SeqCst);
                    post_ui_event(hwnd.0);
                } else {
                    PostQuitMessage(0);
                }
            } else if CLOSE_GUARD.load(Ordering::SeqCst) {
                // 客户端安全锁定中：不隐藏/退出，唤醒 App 去弹解锁框
                CLOSE_BLOCKED.store(true, Ordering::SeqCst);
                post_ui_event(hwnd.0);
            } else if CLOSE_TO_TRAY.load(Ordering::SeqCst) {
                if PROXY_MODE.load(Ordering::SeqCst) {
                    if HIDE_INSTEAD_OF_CLOSE_UI.load(Ordering::SeqCst) {
                        // 存在任一在途操作守卫：降级隐藏，不打断拨号/重连/下载/改密/交还或安全锁态
                        crate::ui::title_drag::cancel_for_hwnd(hwnd.0);
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    } else {
                        // 代理模式空闲态关闭主窗：仅退出 rc-ui 释放内存，后台代理 0 断线继续运行
                        EXIT_KIND.store(ExitKind::CloseUiOnly as u8, Ordering::SeqCst);
                        if IMMERSIVE_EXIT_GUARD.load(Ordering::SeqCst) {
                            QUIT_REQUESTED.store(true, Ordering::SeqCst);
                            post_ui_event(hwnd.0);
                        } else {
                            PostQuitMessage(0);
                        }
                    }
                } else if crate::ensure_tray_agent_running() {
                    crate::ui::title_drag::cancel_for_hwnd(hwnd.0);
                    let _ = ShowWindow(hwnd, SW_HIDE);
                } else {
                    EXIT_KIND.store(ExitKind::FullExit as u8, Ordering::SeqCst);
                    if IMMERSIVE_EXIT_GUARD.load(Ordering::SeqCst) {
                        QUIT_REQUESTED.store(true, Ordering::SeqCst);
                        post_ui_event(hwnd.0);
                    } else {
                        PostQuitMessage(0);
                    }
                }
            } else {
                EXIT_KIND.store(ExitKind::FullExit as u8, Ordering::SeqCst);
                if IMMERSIVE_EXIT_GUARD.load(Ordering::SeqCst) {
                    QUIT_REQUESTED.store(true, Ordering::SeqCst);
                    post_ui_event(hwnd.0);
                } else {
                    PostQuitMessage(0);
                }
            }
        }
        _ if msg == rc_appcore::agent_ipc::GUI_QUIT_MSG => {
            // 客户端安全锁定期间：GUI_QUIT_MSG 同样受 CLOSE_GUARD 约束，彻底堵死托盘绕过漏洞
            if CLOSE_GUARD.load(Ordering::SeqCst) {
                let _ = ShowWindow(hwnd, SW_SHOW);
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                let _ = SetForegroundWindow(hwnd);
                CLOSE_BLOCKED.store(true, Ordering::SeqCst);
                post_ui_event(hwnd.0);
            } else {
                EXIT_KIND.store(ExitKind::FullExit as u8, Ordering::SeqCst);
                if IMMERSIVE_EXIT_GUARD.load(Ordering::SeqCst) {
                    QUIT_REQUESTED.store(true, Ordering::SeqCst);
                    post_ui_event(hwnd.0);
                } else {
                    PostQuitMessage(0);
                }
            }
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    LRESULT(0)
}
