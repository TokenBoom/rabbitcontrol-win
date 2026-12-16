//! 独立远程终端窗口（W3，对齐 macOS `terminal.html` 独立窗口模型）。
//!
//! - 独立顶层 HWND + 独立 `DesktopWindowXamlSource`，与主窗口、会话窗口同 UI 线程宿主；
//! - 默认逻辑尺寸 `960×640`，最小逻辑尺寸 `680×460`（均按显示器 DPI 换算并限制在工作区）；
//! - 无系统标题栏（`WS_POPUP | WS_THICKFRAME | WS_SYSMENU | WS_MINIMIZEBOX | WS_MAXIMIZEBOX`），
//!   顶部 40px 工具栏自绘标题栏并接入 [`TerminalWindow::bind_title_bar`]；`WM_GETMINMAXINFO`
//!   同步约束最大化矩形不遮挡任务栏；
//! - 窗口注册到 `shell` 辅助 `PreTranslateMessage` 列表，保证终端弹窗、输入框、IME 与焦点导航原生可用；
//! - `WM_CLOSE` 不直接销毁窗口，而是置位 `CLOSE_REQUESTED` 并唤醒主循环，由 App 先发 `Detach`（保留远端后台 PTY）再安全销毁窗口。

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use windows::{
    core::{Error, Interface, Result, HSTRING, PCWSTR},
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Dwm::{
            DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
            DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DWM_WINDOW_CORNER_PREFERENCE,
        },
        Graphics::Gdi::{
            GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        },
        System::{LibraryLoader::GetModuleHandleW, WinRT::Xaml::IDesktopWindowXamlSourceNative2},
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
    UI::Xaml::{FrameworkElement, Hosting::DesktopWindowXamlSource, Markup::XamlReader},
};

/// 最小逻辑尺寸（对齐 macOS 远程终端窗口 680×460）。
const MIN_LOGICAL_W: i32 = 680;
const MIN_LOGICAL_H: i32 = 460;
/// 默认逻辑尺寸（对齐 macOS 远程终端窗口 960×640）。
const DEFAULT_LOGICAL_W: i32 = 960;
const DEFAULT_LOGICAL_H: i32 = 640;

static MAIN_HWND: OnceLock<isize> = OnceLock::new();
static CLOSE_REQUESTED: AtomicBool = AtomicBool::new(false);
static WINDOW_STATE_DIRTY: AtomicBool = AtomicBool::new(false);

/// 登记主窗口句柄（跨窗口 UI_EVENT 唤醒用）。
pub fn set_main_hwnd(hwnd: HWND) {
    let _ = MAIN_HWND.set(hwnd.0);
}

/// 取出并清除用户关闭终端窗口的请求。
pub fn take_close_request() -> bool {
    CLOSE_REQUESTED.swap(false, Ordering::SeqCst)
}

/// 取出并清除终端窗口尺寸/最大化状态变更标记（用于刷新最大化/还原图标）。
pub fn take_window_state_dirty() -> bool {
    WINDOW_STATE_DIRTY.swap(false, Ordering::AcqRel)
}

fn wake_main() {
    if let Some(main) = MAIN_HWND.get() {
        crate::ui::shell::post_ui_event(*main);
    }
}

/// 创建失败时自动回收已创建的 HWND / XAML Island，防止错误路径泄漏窗口句柄。
struct CreateRollback {
    hwnd: HWND,
    source: Option<DesktopWindowXamlSource>,
    armed: bool,
}

impl CreateRollback {
    fn disarm(mut self) -> (HWND, DesktopWindowXamlSource) {
        self.armed = false;
        let hwnd = self.hwnd;
        let source = self.source.take().expect("source must be initialized");
        (hwnd, source)
    }
}

impl Drop for CreateRollback {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        super::shell::unregister_aux_xaml_source(self.hwnd);
        unsafe {
            if IsWindow(self.hwnd).as_bool() {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            }
            if let Some(source) = self.source.take() {
                let _ = source.Close();
            }
            if IsWindow(self.hwnd).as_bool() {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

/// 独立远程终端窗口宿主。
pub struct TerminalWindow {
    hwnd: HWND,
    drag_gen: u64,
    source: DesktopWindowXamlSource,
    /// 终端窗口 XAML 根元素。
    pub root: FrameworkElement,
    closed: Cell<bool>,
}

impl TerminalWindow {
    /// 创建并装载 `terminal_window.xaml`（初始隐藏，调用 [`Self::show`] 显示）。
    pub fn new() -> Result<Self> {
        unsafe {
            use crate::app::WithContext;
            let instance = GetModuleHandleW(None).ctx(|| "终端窗口：取模块实例".to_string())?;
            let class_name = HSTRING::from("RabbitControlTerminalWindow");
            let class = WNDCLASSW {
                hInstance: instance,
                lpszClassName: PCWSTR(class_name.as_wide().as_ptr()),
                lpfnWndProc: Some(terminal_wndproc),
                hCursor: LoadCursorW(None, IDC_ARROW).ctx(|| "终端窗口：加载光标".to_string())?,
                hIcon: LoadIconW(instance, PCWSTR(1 as _)).unwrap_or_default(),
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                let err = Error::from_win32();
                if err.code() != windows::core::HRESULT(0x8007_0582u32 as i32) {
                    return Err(err).ctx(|| "终端窗口：注册窗口类".to_string());
                }
            }
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class.lpszClassName,
                "RabbitControl 远程终端",
                WS_POPUP
                    | WS_THICKFRAME
                    | WS_SYSMENU
                    | WS_MINIMIZEBOX
                    | WS_MAXIMIZEBOX
                    | WS_CLIPCHILDREN,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                None,
                None,
                instance,
                std::ptr::null(),
            );
            if hwnd.0 == 0 {
                return Err(Error::from_win32()).ctx(|| "终端窗口：CreateWindowExW".to_string());
            }
            let mut rollback = CreateRollback {
                hwnd,
                source: None,
                armed: true,
            };

            apply_window_icons(instance, hwnd);
            apply_dwm_chrome(hwnd);
            resize_default(hwnd);

            let source =
                DesktopWindowXamlSource::new().ctx(|| "终端窗口：创建 XAML Island".to_string())?;
            rollback.source = Some(source);
            let native: IDesktopWindowXamlSourceNative2 = rollback
                .source
                .as_ref()
                .expect("source initialized")
                .cast()?;

            native
                .AttachToWindow(hwnd)
                .ctx(|| "终端窗口：XAML Island 挂到窗口".to_string())?;
            let island = native
                .WindowHandle()
                .ctx(|| "终端窗口：取 Island 子窗口".to_string())?;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, island.0);
            fit_island(hwnd, island);

            let content = XamlReader::Load(include_str!("assets/terminal_window.xaml"))
                .ctx(|| "终端窗口：解析 XAML".to_string())?;
            let root: FrameworkElement = content
                .cast()
                .ctx(|| "终端窗口：XAML 根节点类型".to_string())?;
            rollback
                .source
                .as_ref()
                .expect("source initialized")
                .SetContent(&root)
                .ctx(|| "终端窗口：装载 XAML".to_string())?;

            let (hwnd, source) = rollback.disarm();
            super::shell::register_aux_xaml_source(hwnd, native);
            let drag_gen = super::title_drag::next_window_gen();
            CLOSE_REQUESTED.store(false, Ordering::SeqCst);
            Ok(Self {
                hwnd,
                drag_gen,
                source,
                root,
                closed: Cell::new(false),
            })
        }
    }

    /// 绑定自定义标题栏拖动区（支持拖动与双击最大化/还原）。
    pub fn bind_title_bar(&self, name: &str) -> Result<()> {
        if self.closed.get() {
            return Ok(());
        }
        let bar =
            super::title_drag::bind_drag_region(&self.root, name, self.hwnd, self.drag_gen, true)?;
        super::title_drag::bind_title_bar_double_tap(&bar, self.hwnd, self.drag_gen)
    }

    /// 是否处于最大化。
    pub fn is_maximized(&self) -> bool {
        if self.closed.get() {
            return false;
        }
        unsafe { IsZoomed(self.hwnd).as_bool() }
    }

    /// 更新系统任务栏与 Alt+Tab 显示的窗口标题。
    pub fn set_title(&self, title: &str) {
        if self.closed.get() {
            return;
        }
        let wide = HSTRING::from(title);
        unsafe {
            let _ = SetWindowTextW(self.hwnd, PCWSTR(wide.as_wide().as_ptr()));
        }
    }

    /// 显示并前置窗口（最小化时还原；已最大化时保持最大化不被还原）。
    pub fn show(&self) {
        if self.closed.get() {
            return;
        }
        unsafe {
            let quiet = crate::ui::no_activate();
            let cmd = if IsIconic(self.hwnd).as_bool() {
                if quiet {
                    SW_SHOWNOACTIVATE
                } else {
                    SW_RESTORE
                }
            } else if IsZoomed(self.hwnd).as_bool() {
                if quiet {
                    SW_SHOWNA
                } else {
                    SW_SHOW
                }
            } else if quiet {
                SW_SHOWNOACTIVATE
            } else {
                SW_SHOWNORMAL
            };
            ShowWindow(self.hwnd, cmd);
            if !quiet {
                let _ = SetForegroundWindow(self.hwnd);
            }
        }
    }

    /// 最小化窗口。
    pub fn minimize(&self) {
        if self.closed.get() {
            return;
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_MINIMIZE);
        }
    }

    /// 切换最大化 / 还原。
    pub fn toggle_maximize(&self) {
        if self.closed.get() {
            return;
        }
        unsafe {
            let cmd = if IsZoomed(self.hwnd).as_bool() {
                SW_RESTORE
            } else {
                SW_MAXIMIZE
            };
            let _ = ShowWindow(self.hwnd, cmd);
        }
    }

    /// 按严格逆序安全销毁窗口与 XAML Island（幂等，可由显式关窗或 `Drop` 调用）。
    pub fn close(&self) {
        if self.closed.replace(true) {
            return;
        }
        super::shell::unregister_aux_xaml_source(self.hwnd);
        super::title_drag::unregister_window_gen(self.hwnd.0, self.drag_gen);
        unsafe {
            if IsWindow(self.hwnd).as_bool() {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            }
            let _ = self.source.Close();
            if IsWindow(self.hwnd).as_bool() {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

impl Drop for TerminalWindow {
    fn drop(&mut self) {
        self.close();
    }
}

unsafe fn apply_window_icons(instance: windows::Win32::Foundation::HINSTANCE, hwnd: HWND) {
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
}

unsafe fn apply_dwm_chrome(hwnd: HWND) {
    let dark_mode: i32 = 1;
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_USE_IMMERSIVE_DARK_MODE,
        &dark_mode as *const i32 as *mut _,
        std::mem::size_of::<i32>() as u32,
    );
    let no_border: u32 = 0xFFFF_FFFE;
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_BORDER_COLOR,
        &no_border as *const u32 as *mut _,
        std::mem::size_of::<u32>() as u32,
    );
    let pref = DWM_WINDOW_CORNER_PREFERENCE(DWMWCP_ROUND.0);
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        &pref as *const _ as *mut _,
        std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
    );
}

unsafe fn resize_default(hwnd: HWND) {
    let dpi = GetDpiForWindow(hwnd).max(96);
    let scale = f64::from(dpi) / 96.0;
    let Some((left, top, right, bottom)) = crate::ui::shell::work_area(hwnd) else {
        return;
    };
    let (work_w, work_h) = (right - left, bottom - top);
    let min_w = MIN_LOGICAL_W * dpi as i32 / 96;
    let min_h = MIN_LOGICAL_H * dpi as i32 / 96;
    let width = ((f64::from(DEFAULT_LOGICAL_W) * scale).round() as i32)
        .min(work_w * 92 / 100)
        .max(min_w.min(work_w));
    let height = ((f64::from(DEFAULT_LOGICAL_H) * scale).round() as i32)
        .min(work_h * 92 / 100)
        .max(min_h.min(work_h));
    SetWindowPos(
        hwnd,
        None,
        left + (work_w - width) / 2,
        top + (work_h - height) / 2,
        width,
        height,
        SWP_NOACTIVATE | SWP_NOZORDER,
    );
}

unsafe fn fit_island(parent: HWND, island: HWND) {
    let mut rect = RECT::default();
    if GetClientRect(parent, &mut rect).as_bool() {
        let _ = SetWindowPos(
            island,
            None,
            0,
            0,
            rect.right,
            rect.bottom,
            SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
        );
    }
}

fn mark_window_state_dirty_once() {
    // 边沿合并唤醒：交互式缩放模态循环期间只投递一次 UI_EVENT，杜绝逐像素消息风暴。
    if !WINDOW_STATE_DIRTY.swap(true, Ordering::AcqRel) {
        wake_main();
    }
}

unsafe extern "system" fn terminal_wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_GETMINMAXINFO => {
            let result = DefWindowProcW(hwnd, msg, w, l);
            let dpi = GetDpiForWindow(hwnd).max(96);
            let limits = &mut *(l.0 as *mut MINMAXINFO);
            limits.ptMinTrackSize = POINT {
                x: MIN_LOGICAL_W * dpi as i32 / 96,
                y: MIN_LOGICAL_H * dpi as i32 / 96,
            };
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(monitor, &mut info).as_bool() {
                limits.ptMaxPosition = POINT {
                    x: info.rcWork.left - info.rcMonitor.left,
                    y: info.rcWork.top - info.rcMonitor.top,
                };
                limits.ptMaxSize = POINT {
                    x: info.rcWork.right - info.rcWork.left,
                    y: info.rcWork.bottom - info.rcWork.top,
                };
            }
            result
        }
        WM_SIZE => {
            if w.0 as u32 != SIZE_MINIMIZED {
                let island = HWND(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as _);
                if island.0 != 0 {
                    fit_island(hwnd, island);
                }
                mark_window_state_dirty_once();
            }
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_DPICHANGED => {
            let rect = l.0 as *const RECT;
            if !rect.is_null() {
                SetWindowPos(
                    hwnd,
                    None,
                    (*rect).left,
                    (*rect).top,
                    (*rect).right - (*rect).left,
                    (*rect).bottom - (*rect).top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            mark_window_state_dirty_once();
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_CLOSE => {
            // 通知 App 先对活跃终端发送 Detach（保留远端后台会话）再安全销毁窗口。
            CLOSE_REQUESTED.store(true, Ordering::SeqCst);
            wake_main();
            LRESULT(0)
        }
        WM_CANCELMODE | WM_ENTERSIZEMOVE | WM_ENTERMENULOOP => {
            super::title_drag::cancel_for_hwnd(hwnd.0);
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_ACTIVATE => {
            let active_code = (w.0 & 0xFFFF) as u32;
            let minimized = ((w.0 >> 16) & 0xFFFF) != 0;
            if active_code == WA_INACTIVE || minimized {
                super::title_drag::cancel_for_hwnd(hwnd.0);
            }
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_DESTROY => {
            super::shell::unregister_aux_xaml_source(hwnd);
            super::title_drag::unregister_hwnd(hwnd.0);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}
