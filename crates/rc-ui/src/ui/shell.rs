use std::{
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
};

use windows::{
    core::{Error, Interface, Result, HSTRING, PCWSTR},
    Win32::{
        Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, MONITORINFO,
            MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
        },
        System::{LibraryLoader::GetModuleHandleW, WinRT::Xaml::IDesktopWindowXamlSourceNative2},
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
    UI::Xaml::{
        Controls::Primitives::ButtonBase,
        FrameworkElement,
        Hosting::{DesktopWindowXamlSource, WindowsXamlManager},
        Input::PointerEventHandler,
        UIElement,
    },
};

pub const UI_EVENT: u32 = WM_APP + 1;

/// 主窗口回到过前台（`WM_ACTIVATE`）：App 每轮 dispatch 取走一次，用来做「回到前台刷新设备列表」。
static FOREGROUND_GAINED: AtomicBool = AtomicBool::new(false);

/// 取出并清除「主窗口回到前台」标记。
pub fn take_foreground_gained() -> bool {
    FOREGROUND_GAINED.swap(false, Ordering::SeqCst)
}

/// 客户端安全锁定期间，关窗被拦下：App 把它变成解锁弹窗，而不是退出。
static CLOSE_GUARD: AtomicBool = AtomicBool::new(false);
static CLOSE_BLOCKED: AtomicBool = AtomicBool::new(false);
/// 关闭主窗口时是否隐藏到系统托盘而不终止进程。
static CLOSE_TO_TRAY: AtomicBool = AtomicBool::new(true);
/// 是否由用户或托盘触发「整应用强制退出」。
static FORCE_EXIT: AtomicBool = AtomicBool::new(false);

/// 开 / 关「关窗拦截」（客户端安全锁定用）。
pub fn set_close_guard(on: bool) {
    CLOSE_GUARD.store(on, Ordering::SeqCst);
}

/// 同步「关闭主窗口时隐藏到系统托盘」策略开关。
pub fn set_close_to_tray(on: bool) {
    CLOSE_TO_TRAY.store(on, Ordering::SeqCst);
}

/// 主动请求整应用退出（跳过隐藏到托盘逻辑并置位整应用退出标志）。
pub fn request_force_exit(hwnd: HWND) {
    FORCE_EXIT.store(true, Ordering::SeqCst);
    unsafe {
        let _ = PostMessageW(hwnd, WM_CLOSE, None, None);
    }
}

/// 查询当前消息循环是否以「整应用强制退出」方式结束（用于同步退出后台代理）。
pub fn is_force_exit() -> bool {
    FORCE_EXIT.load(Ordering::SeqCst)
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
    events_tx: mpsc::Sender<()>,
}

impl Shell {
    pub fn new() -> Result<Self> {
        let window = Window::new()?;
        let manager = WindowsXamlManager::InitializeForCurrentThread()?;
        let source = DesktopWindowXamlSource::new()?;
        let native: IDesktopWindowXamlSourceNative2 = source.cast()?;
        let (events_tx, _) = mpsc::channel();
        unsafe {
            native.AttachToWindow(window.0)?;
            let island = native.WindowHandle()?;
            SetWindowLongPtrW(window.0, GWLP_USERDATA, island.0);
            fit_island(window.0, island, true)?;
            resize_to_design(window.0, GetDpiForWindow(window.0));
            SetTimer(window.0, TIMER_ID, TIMER_PERIOD_MS, None);
        }
        let hwnd = window.0;
        Ok(Self {
            native,
            source,
            manager,
            window,
            hwnd,
            events_tx,
        })
    }

    /// `content` 是真正显示的根；`names` 是按名字找标题栏拖动区与窗口按钮的范围
    /// （显示的根可以是一个把界面根包起来的外层容器）。
    pub fn set_content(&self, content: &FrameworkElement, names: &FrameworkElement) -> Result<()> {
        attach_caption(names, self.hwnd)?;
        self.source.SetContent(content)
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// 跨线程 UI 通知句柄（Clone 便宜；XAML 对象不可经此传递）。
    pub fn notifier(&self) -> ShellNotifier {
        ShellNotifier {
            tx: self.events_tx.clone(),
            hwnd: self.hwnd,
        }
    }

    pub fn show_and_run(&self, mut on_event: impl FnMut() -> Result<()>) -> Result<()> {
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
            loop {
                match GetMessageW(&mut msg, None, 0, 0).0 {
                    -1 => return Err(Error::from_win32()),
                    0 => return Ok(()),
                    _ if msg.hwnd == self.window.0 && msg.message == UI_EVENT => on_event()?,
                    _ if msg.hwnd == self.window.0
                        && msg.message == WM_TIMER
                        && msg.wParam.0 == TIMER_ID =>
                    {
                        on_event()?
                    }
                    _ => {
                        let mut handled = BOOL::default();
                        self.native.PreTranslateMessage(&msg, &mut handled)?;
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
        unsafe {
            KillTimer(self.window.0, TIMER_ID);
            SetWindowLongPtrW(self.window.0, GWLP_USERDATA, 0);
            let _ = self.source.Close();
            let _ = self.manager.Close();
        }
    }
}

/// 跨线程 UI 通知句柄。
#[derive(Clone)]
pub struct ShellNotifier {
    tx: mpsc::Sender<()>,
    hwnd: HWND,
}

impl ShellNotifier {
    /// 唤醒 UI 线程排空事件队列。
    pub fn notify(&self) {
        let _ = self.tx.send(());
        unsafe {
            let _ = PostMessageW(self.hwnd, UI_EVENT, None, None);
        }
    }
}

#[derive(Clone, Copy)]
struct DragState {
    start_cursor: POINT,
    start_window: (i32, i32),
    last_pos: (i32, i32),
}

// 使用指针捕获与屏幕坐标直移替代系统模态移动循环，避免与 XAML Island 消息泵冲突导致卡顿或失效。
fn attach_caption(root: &FrameworkElement, hwnd: HWND) -> Result<()> {
    // 登录浮层覆盖标题栏时，顶部 40px 拖动条接管拖动。
    // 缺失元素只跳过不报错——拖动是增强功能，不应阻塞启动。
    for name in ["DragRegion", "LoginDragRegion"] {
        if root.FindName(name).is_err() {
            tracing::warn!("[attach_caption] 拖动区 {name} 不存在，跳过");
            continue;
        }
        bind_drag_region(root, name, hwnd)?;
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

/// 把一个元素做成拖动区：按住左键移动窗口（指针捕获 + 屏幕坐标直移）。返回这个元素，
/// 调用方可以再往上挂双击之类的事件。
///
/// 用指针捕获与屏幕坐标直移，不用系统的模态移动循环，避免与 XAML Island 消息泵冲突导致卡顿或失效。
/// 窗口最大化着的时候，拖动超过几像素会先还原成普通窗口再跟着指针走（指针在窗口宽度上的相对位置不变），
/// 和系统标题栏的手感一致；主窗口不能最大化，走不到这一支。
pub(crate) fn bind_drag_region(
    root: &FrameworkElement,
    name: &str,
    hwnd: HWND,
) -> Result<UIElement> {
    let drag: UIElement = root.FindName(name)?.cast()?;
    let drag_state: Arc<std::sync::Mutex<Option<DragState>>> =
        Arc::new(std::sync::Mutex::new(None));

    let press_drag = drag.clone();
    let press_state = drag_state.clone();
    drag.PointerPressed(PointerEventHandler::new(move |_, args| {
        if let Some(args) = args {
            let point = args.GetCurrentPoint(None)?;
            if point.Properties()?.IsLeftButtonPressed()? {
                args.SetHandled(true)?;
                let mut start_cursor = POINT::default();
                let mut rect = RECT::default();
                let ok = unsafe {
                    GetCursorPos(&mut start_cursor).as_bool()
                        && GetWindowRect(hwnd, &mut rect).as_bool()
                };
                if ok {
                    let pointer = args.Pointer()?;
                    let _ = press_drag.CapturePointer(&pointer);
                    *press_state.lock().unwrap() = Some(DragState {
                        start_cursor,
                        start_window: (rect.left, rect.top),
                        last_pos: (rect.left, rect.top),
                    });
                }
            }
        }
        Ok(())
    }))?;

    let move_drag = drag.clone();
    let move_state = drag_state.clone();
    drag.PointerMoved(PointerEventHandler::new(move |_, args| {
        let mut guard = move_state.lock().unwrap();
        let Some(state) = *guard else {
            return Ok(());
        };
        if let Some(args) = args {
            let point = args.GetCurrentPoint(None)?;
            if !point.Properties()?.IsLeftButtonPressed()? {
                *guard = None;
                let _ = move_drag.ReleasePointerCaptures();
                return Ok(());
            }
            let mut cur = POINT::default();
            if !unsafe { GetCursorPos(&mut cur).as_bool() } {
                return Ok(());
            }
            unsafe {
                // 最大化的窗口：等指针真的挪开了再还原（单击 / 双击标题栏不该把窗口拽下来）
                if IsZoomed(hwnd).as_bool()
                    && (cur.x - state.start_cursor.x).abs() + (cur.y - state.start_cursor.y).abs()
                        > 4
                {
                    let mut rect = RECT::default();
                    if GetWindowRect(hwnd, &mut rect).as_bool() && rect.right > rect.left {
                        // 指针在窗口宽度上的相对位置、离窗口顶部的距离：还原后保持不变
                        let ratio =
                            f64::from(cur.x - rect.left) / f64::from(rect.right - rect.left);
                        let offset_y = cur.y - rect.top;
                        ShowWindow(hwnd, SW_RESTORE);
                        if GetWindowRect(hwnd, &mut rect).as_bool() {
                            let new_x =
                                cur.x - (f64::from(rect.right - rect.left) * ratio).round() as i32;
                            let new_y = cur.y - offset_y;
                            SetWindowPos(
                                hwnd,
                                None,
                                new_x,
                                new_y,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                            );
                            *guard = Some(DragState {
                                start_cursor: cur,
                                start_window: (new_x, new_y),
                                last_pos: (new_x, new_y),
                            });
                        }
                    }
                    return Ok(());
                }
            }
            let new_x = state.start_window.0 + (cur.x - state.start_cursor.x);
            let new_y = state.start_window.1 + (cur.y - state.start_cursor.y);
            if (new_x, new_y) != state.last_pos {
                unsafe {
                    SetWindowPos(
                        hwnd,
                        None,
                        new_x,
                        new_y,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                *guard = Some(DragState {
                    last_pos: (new_x, new_y),
                    ..state
                });
            }
            args.SetHandled(true)?;
        }
        Ok(())
    }))?;

    let release_drag = drag.clone();
    let release_state = drag_state.clone();
    drag.PointerReleased(PointerEventHandler::new(move |_, _| {
        *release_state.lock().unwrap() = None;
        let _ = release_drag.ReleasePointerCaptures();
        Ok(())
    }))?;

    let lost_state = drag_state;
    drag.PointerCaptureLost(PointerEventHandler::new(move |_, _| {
        *lost_state.lock().unwrap() = None;
        Ok(())
    }))?;
    Ok(drag)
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
        // DPI 变化：按新 DPI 重设窗口物理尺寸，并通知 App 重算根缩放。
        WM_DPICHANGED => {
            resize_to_design(hwnd, GetDpiForWindow(hwnd));
            PostMessageW(hwnd, UI_EVENT, None, None);
        }
        // 回到前台：记一笔并唤醒 App（它按冷却时间决定要不要刷新设备列表）
        WM_ACTIVATE => {
            if w.0 & 0xffff != 0 {
                FOREGROUND_GAINED.store(true, Ordering::SeqCst);
            }
            PostMessageW(hwnd, UI_EVENT, None, None);
        }
        WM_QUERYENDSESSION => return LRESULT(1),
        WM_ENDSESSION if w.0 != 0 => {
            FORCE_EXIT.store(true, Ordering::SeqCst);
            PostQuitMessage(0);
        }
        WM_CLOSE => {
            if FORCE_EXIT.load(Ordering::SeqCst) {
                PostQuitMessage(0);
            } else if CLOSE_GUARD.load(Ordering::SeqCst) {
                // 客户端安全锁定中：不隐藏/退出，唤醒 App 去弹解锁框
                CLOSE_BLOCKED.store(true, Ordering::SeqCst);
                PostMessageW(hwnd, UI_EVENT, None, None);
            } else if CLOSE_TO_TRAY.load(Ordering::SeqCst) && crate::ensure_tray_agent_running() {
                let _ = ShowWindow(hwnd, SW_HIDE);
            } else {
                FORCE_EXIT.store(true, Ordering::SeqCst);
                PostQuitMessage(0);
            }
        }
        _ if msg == rc_appcore::agent_ipc::GUI_QUIT_MSG => {
            FORCE_EXIT.store(true, Ordering::SeqCst);
            PostQuitMessage(0);
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    LRESULT(0)
}
