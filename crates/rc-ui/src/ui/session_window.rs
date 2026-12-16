//! 独立会话窗口（M3.6）：第二 HWND + 第二 XAML Island，同 UI 线程宿主。
//!
//! - 唯一允许自由缩放的窗口（最小 640×400 逻辑尺寸），默认 1280×800 逻辑且不超出工作区；
//! - **没有系统标题栏**（不带 `WS_CAPTION`）：顶部那条状态条自己就是标题栏（拖动 / 双击最大化 /
//!   最小化 · 最大化 · 关闭）。系统的缩放边框（`WS_THICKFRAME`）和最小化 / 最大化样式都留着，
//!   边缘缩放、贴边分屏、Win + 方向键、任务栏菜单里的「最大化 / 还原」都是系统的原生行为；
//! - **不要**为了让界面铺到窗口边缘去接管非客户区（`WM_NCCALCSIZE`）：那之后边缘的命中测试发生在
//!   XAML 的输入站点子窗口上，顶层窗口收不到；2026-11-29 试过把输入站点的窗口过程替换掉来替它回答，
//!   结果系统的输入组件（InputHost.dll）会在进程退出时快速失败（0xc0000409）。现在的做法是保留系统边框、
//!   把边框线设成透明，视觉上一样是「界面到边」；
//! - 标题显示对端设备名；WM_CLOSE → 经主窗口 UI_EVENT 唤醒 App 弹应用内的确认卡片 → 确认后
//!   释放输入并断开会话；
//! - 全屏：去掉缩放边框与最小化 / 最大化样式、铺满当前显示器，Esc 退出；退出后回到全屏前的
//!   位置与最大化状态；
//! - 舞台上的系统光标由消息循环接管（[`super::cursor`]）：XAML 的输入站点自己设光标、
//!   消息不往上冒，派给它的 `WM_SETCURSOR` 在循环里就被换成该显示的那一个；
//! - 消息泵复用主窗口循环（GetMessageW 全线程分发，本窗口消息走默认处理）。

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::{
    core::{Error, Interface, Result, HSTRING, PCWSTR},
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Dwm::{
            DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
            DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND,
            DWM_WINDOW_CORNER_PREFERENCE,
        },
        Graphics::Gdi::{
            GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
    UI::Xaml::{FrameworkElement, Hosting::DesktopWindowXamlSource, Markup::XamlReader},
};

/// 最小逻辑尺寸（WM_GETMINMAXINFO 按 DPI 换算物理值）。
const MIN_LOGICAL_W: i32 = 640;
const MIN_LOGICAL_H: i32 = 400;
/// 默认逻辑尺寸：一台 1080p 的远端按 1:1 放进画面区还有余量放状态条。
const DEFAULT_LOGICAL_W: i32 = 1280;
const DEFAULT_LOGICAL_H: i32 = 800;

/// 主窗口句柄（Shell::new 时登记；跨窗口通知路由用）。
static MAIN_HWND: OnceLock<isize> = OnceLock::new();
/// 用户请求关闭会话窗口（窗口关闭按钮 / Alt+F4 / 任务栏）：App dispatch 每轮取走，释放输入、断开并销毁窗口。
static CLOSE_REQUESTED: AtomicBool = AtomicBool::new(false);
/// 会话顶层窗口当前是否处于非最小化的前台激活态（严格仅由 `WM_ACTIVATE` 与 `WM_DESTROY` 维护）。
static SESSION_WINDOW_ACTIVE: AtomicBool = AtomicBool::new(false);
/// 会话顶层窗口当前是否处于 Win32 模态移动/缩放或系统菜单循环（`WM_ENTER/EXITSIZEMOVE`、`WM_ENTER/EXITMENULOOP`）。
static SESSION_IN_MODAL_LOOP: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// 会话窗口 FIFO 输入/失焦事件通道（仅 UI 线程访问，借用期零 Win32 调用）。
    static SESSION_INPUT_BRIDGE: RefCell<
        Option<(
            crate::app::actions::Events,
            crate::app::session_pointer::SessionPointerBridge,
            u64,
        )>,
    > = const { RefCell::new(None) };
}

/// 全屏前的窗口几何与是否最大化。
#[derive(Clone, Copy)]
struct RestoreRect {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
    maximized: bool,
}
static RESTORE_RECT: Mutex<Option<RestoreRect>> = Mutex::new(None);

/// 登记主窗口句柄（App 通知路由）。
pub fn set_main_hwnd(hwnd: HWND) {
    let _ = MAIN_HWND.set(hwnd.0);
}

/// 查询会话窗口是否处于非最小化前台激活态（供快捷键钩子无锁读取）。
pub fn is_session_window_active() -> bool {
    SESSION_WINDOW_ACTIVE.load(Ordering::Acquire)
}

/// 查询会话窗口是否处于 Win32 模态拖动/缩放/系统菜单循环（供快捷键钩子无锁读取）。
pub fn is_session_in_modal_loop() -> bool {
    SESSION_IN_MODAL_LOOP.load(Ordering::Acquire)
}

/// 绑定当前会话窗口的 FIFO 事件转发桥（`wire_session_window` 调用，确保失焦释放与键鼠严格共队列保序）。
pub(crate) fn attach_input_bridge(
    events: crate::app::actions::Events,
    bridge: crate::app::session_pointer::SessionPointerBridge,
    window_gen: u64,
) {
    SESSION_INPUT_BRIDGE.with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            *guard = Some((events, bridge, window_gen));
        }
    });
}

/// 解绑当前会话窗口的 FIFO 事件转发桥（`WM_DESTROY` 与显式关窗调用）。
pub(crate) fn detach_input_bridge() {
    SESSION_INPUT_BRIDGE.with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            *guard = None;
        }
    });
}

/// 取出并清除关闭会话窗口请求（App dispatch 每轮调用）。
pub fn take_close_request() -> bool {
    CLOSE_REQUESTED.swap(false, Ordering::SeqCst)
}

/// 唤醒主窗口的 UI 线程（经 `shell::post_ui_event` 合并防消息风暴）。
fn wake_main(_reason: usize) {
    if let Some(main) = MAIN_HWND.get() {
        crate::ui::shell::post_ui_event(*main);
    }
}

fn snapshot_input_bridge() -> Option<(
    crate::app::actions::Events,
    crate::app::session_pointer::SessionPointerBridge,
    u64,
)> {
    SESSION_INPUT_BRIDGE.with(|slot| slot.try_borrow().ok().and_then(|g| g.clone()))
}

fn enqueue_session_release_all() {
    if let Some((events, bridge, _)) = snapshot_input_bridge() {
        let ctx = bridge.snapshot();
        // 独立沉浸全屏活跃期间，隐藏的 SessionWindow 收到失焦/隐藏消息不得误清沉浸窗口的在按输入或钩子状态。
        if ctx.immersive_active {
            return;
        }
        super::shortcut_hook::clear_swallowed_remote_keys();
        bridge.clear_capture_ledger();
        events.send(crate::app::actions::Event::SessionPointer(
            crate::app::actions::SessionPointerEvent::ReleaseAll { target: ctx.target },
        ));
    }
}

fn enqueue_session_focus_gained() {
    if let Some((events, _, window_gen)) = snapshot_input_bridge() {
        events.send(crate::app::actions::Event::SessionFocusGained { window_gen });
    }
}

fn enqueue_session_active_changed(active: bool) {
    if let Some((events, _, window_gen)) = snapshot_input_bridge() {
        events.send(crate::app::actions::Event::SessionWindowActiveChanged { window_gen, active });
    }
}

/// 会话窗口宿主。
pub struct SessionWindow {
    hwnd: HWND,
    drag_gen: u64,
    _source: DesktopWindowXamlSource,
    /// 会话 UI 根（FindName 的第二查找根）。
    pub root: FrameworkElement,
}

impl SessionWindow {
    /// 创建并装载会话 XAML（不显示）。
    pub fn new() -> Result<Self> {
        unsafe {
            use crate::app::WithContext;
            let instance = GetModuleHandleW(None).ctx(|| "会话窗口：取模块实例".to_string())?;
            let name = HSTRING::from("RabbitControlSessionWindow");
            let class = WNDCLASSW {
                hInstance: instance,
                lpszClassName: PCWSTR(name.as_wide().as_ptr()),
                lpfnWndProc: Some(session_wndproc),
                hCursor: LoadCursorW(None, IDC_ARROW).ctx(|| "会话窗口：加载光标".to_string())?,
                hIcon: LoadIconW(instance, PCWSTR(1 as _)).unwrap_or_default(),
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                let err = Error::from_win32();
                // 同一进程里只该注册一次；「类已存在」说明之前注册过、可以直接用，不算失败
                if err.code() != windows::core::HRESULT(0x8007_0582u32 as i32) {
                    return Err(err).ctx(|| "会话窗口：注册窗口类".to_string());
                }
            }
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                class.lpszClassName,
                "RabbitControl 远程",
                // 没有系统标题栏（WS_CAPTION），但保留系统的缩放边框与最小化 / 最大化：
                // 标题栏的活由界面顶部的状态条来干（见文件头的说明）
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
                return Err(Error::from_win32()).ctx(|| "会话窗口：CreateWindowExW".to_string());
            }
            // 任务栏 / Alt+Tab 的图标：build.rs 嵌入的 exe 资源（ID 1）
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
            // 缩放边框留给系统画，但别让它抢眼：Win10 上让边框跟着内容走深色，Win11 上干脆把边框线设成透明
            // （只留看不见的缩放区域和阴影）。Win11 的圆角也显式要一下（它只默认给带标题栏的窗口）。
            let dark_mode: i32 = 1;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &(dark_mode) as *const i32 as *mut _,
                std::mem::size_of::<i32>() as u32,
            );
            // DWMWA_COLOR_NONE（Win11 才认，Win10 上调用失败、无妨）
            let no_border: u32 = 0xFFFF_FFFE;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR,
                &(no_border) as *const u32 as *mut _,
                std::mem::size_of::<u32>() as u32,
            );
            set_corner_rounding(hwnd, true);
            resize_default(hwnd);

            let source =
                DesktopWindowXamlSource::new().ctx(|| "会话窗口：创建 XAML Island".to_string())?;
            let native: windows::Win32::System::WinRT::Xaml::IDesktopWindowXamlSourceNative2 =
                source.cast()?;
            native
                .AttachToWindow(hwnd)
                .ctx(|| "会话窗口：XAML Island 挂到窗口".to_string())?;
            let island = native
                .WindowHandle()
                .ctx(|| "会话窗口：取 Island 子窗口".to_string())?;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, island.0);
            fit_island(hwnd, island);
            // 舞台上的系统光标在消息循环里接管，要知道输入站点在哪个窗口里
            super::cursor::attach_session_window(hwnd);
            let content = XamlReader::Load(include_str!("assets/session_window.xaml"))
                .ctx(|| "会话窗口：解析 XAML".to_string())?;
            let root: FrameworkElement = content
                .cast()
                .ctx(|| "会话窗口：XAML 根节点类型".to_string())?;
            source
                .SetContent(&root)
                .ctx(|| "会话窗口：装载 XAML".to_string())?;
            let drag_gen = super::title_drag::next_window_gen();
            Ok(Self {
                hwnd,
                drag_gen,
                _source: source,
                root,
            })
        }
    }

    /// 窗口句柄。
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// 本会话窗口实例的单调唯一代次（用于隔离旧窗口的拖动、布局与输入通知）。
    pub fn window_gen(&self) -> u64 {
        self.drag_gen
    }

    /// 是否处于最大化。
    pub fn is_maximized(&self) -> bool {
        unsafe { IsZoomed(self.hwnd).as_bool() }
    }

    /// 客户区宽度（逻辑像素，即 XAML 的单位）。
    pub fn client_width(&self) -> f64 {
        self.client_logical_size().0
    }

    /// 客户区逻辑尺寸 `(width, height)`。
    pub fn client_logical_size(&self) -> (f64, f64) {
        unsafe {
            let mut rect = RECT::default();
            if !GetClientRect(self.hwnd, &mut rect).as_bool() {
                return (f64::from(DEFAULT_LOGICAL_W), f64::from(DEFAULT_LOGICAL_H));
            }
            let scale = 96.0 / f64::from(GetDpiForWindow(self.hwnd).max(96));
            (
                f64::from(rect.right - rect.left) * scale,
                f64::from(rect.bottom - rect.top) * scale,
            )
        }
    }

    /// 将非全屏会话窗口等比缩放为与远端画面严密贴合，消除左右或上下黑边。
    pub fn fit_to_video(&self, video_w: u32, video_h: u32, toolbar_h: f64) -> bool {
        if video_w == 0 || video_h == 0 {
            return false;
        }
        unsafe {
            let style = GetWindowLongW(self.hwnd, GWL_STYLE) as u32;
            if style & WS_THICKFRAME.0 == 0 {
                return false;
            }
            if IsZoomed(self.hwnd).as_bool() {
                ShowWindow(self.hwnd, SW_RESTORE);
            }
            let dpi = GetDpiForWindow(self.hwnd).max(96);
            let scale = f64::from(dpi) / 96.0;
            let Some((left, top, right, bottom)) = crate::ui::shell::work_area(self.hwnd) else {
                return false;
            };
            let mon_logical_w = f64::from(right - left) / scale;
            let mon_logical_h = f64::from(bottom - top) / scale;
            let current = self.client_logical_size();
            let (target_w, target_h) = compute_fit_session_window_size(
                video_w,
                video_h,
                mon_logical_w,
                mon_logical_h,
                Some(current),
                toolbar_h,
            );
            let phys_w = (target_w * scale).round() as i32;
            let phys_h = (target_h * scale).round() as i32;
            let mut rect = RECT::default();
            let (mut x, mut y) = if GetWindowRect(self.hwnd, &mut rect).as_bool() {
                (rect.left, rect.top)
            } else {
                (
                    left + (right - left - phys_w) / 2,
                    top + (bottom - top - phys_h) / 2,
                )
            };
            x = x.clamp(left, (right - phys_w).max(left));
            y = y.clamp(top, (bottom - phys_h).max(top));
            SetWindowPos(
                self.hwnd,
                None,
                x,
                y,
                phys_w,
                phys_h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )
            .as_bool()
        }
    }

    /// 设置标题（对端设备名；显示在任务栏和 Alt+Tab 里，窗口顶部的状态条显示的是界面里的名字）。
    pub fn set_title(&self, title: &str) {
        unsafe {
            let wide = HSTRING::from(title);
            let _ = SetWindowTextW(self.hwnd, PCWSTR(wide.as_wide().as_ptr()));
        }
    }

    /// 把界面里的一个元素当成标题栏：按住拖动、双击最大化 / 还原。
    pub fn bind_title_bar(&self, root: &FrameworkElement, name: &str) -> Result<()> {
        let bar = super::title_drag::bind_drag_region(root, name, self.hwnd, self.drag_gen, true)?;
        super::title_drag::bind_title_bar_double_tap(&bar, self.hwnd, self.drag_gen)
    }

    /// 显示并前置。
    pub fn show(&self) {
        unsafe {
            let quiet = crate::ui::no_activate();
            ShowWindow(
                self.hwnd,
                if quiet {
                    SW_SHOWNOACTIVATE
                } else {
                    SW_SHOWNORMAL
                },
            );
            if !quiet {
                let _ = SetForegroundWindow(self.hwnd);
            }
        }
    }

    /// 销毁窗口（会话状态清理由调用方负责）。
    pub fn close(&self) {
        super::title_drag::unregister_window_gen(self.hwnd.0, self.drag_gen);
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }

    /// 查询宿主会话窗口当前是否处于原窗无边框全屏态。
    pub fn is_fullscreen(&self) -> bool {
        unsafe {
            let style = GetWindowLongW(self.hwnd, GWL_STYLE) as u32;
            let frame_bits = WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0;
            (style & frame_bits) == 0
        }
    }

    /// 幂等设置原窗无边框全屏态（`want` 与当前一致时无操作，避免状态不同步时反向翻转）。
    pub fn set_fullscreen(&self, want: bool) -> bool {
        if self.is_fullscreen() == want {
            return want;
        }
        self.toggle_fullscreen()
    }

    /// 切换全屏（去掉边框铺满当前显示器 ↔ 还原）。返回切换后是否处于全屏。
    pub fn toggle_fullscreen(&self) -> bool {
        unsafe {
            let style = GetWindowLongW(self.hwnd, GWL_STYLE) as u32;
            let frame_bits = WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0;
            if style & frame_bits != 0 {
                // 进入全屏：记下现在的样子；最大化的窗口先还原（不然系统会把它按「最大化」处理）
                let maximized = IsZoomed(self.hwnd).as_bool();
                if maximized {
                    ShowWindow(self.hwnd, SW_RESTORE);
                }
                let mut rect = RECT::default();
                if GetWindowRect(self.hwnd, &mut rect).as_bool() {
                    if let Ok(mut guard) = RESTORE_RECT.lock() {
                        *guard = Some(RestoreRect {
                            left: rect.left,
                            top: rect.top,
                            width: rect.right - rect.left,
                            height: rect.bottom - rect.top,
                            maximized,
                        });
                    }
                }
                SetWindowLongW(self.hwnd, GWL_STYLE, (style & !frame_bits) as i32);
                set_corner_rounding(self.hwnd, false);
                let monitor = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                let mut info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(monitor, &mut info).as_bool() {
                    SetWindowPos(
                        self.hwnd,
                        None,
                        info.rcMonitor.left,
                        info.rcMonitor.top,
                        info.rcMonitor.right - info.rcMonitor.left,
                        info.rcMonitor.bottom - info.rcMonitor.top,
                        SWP_NOZORDER | SWP_FRAMECHANGED,
                    );
                }
                true
            } else {
                // 退出全屏：先把边框样式放回去，再回到全屏前的位置（之前是最大化的就重新最大化）
                SetWindowLongW(self.hwnd, GWL_STYLE, (style | frame_bits) as i32);
                set_corner_rounding(self.hwnd, true);
                if let Some(r) = RESTORE_RECT.lock().ok().and_then(|g| *g) {
                    SetWindowPos(
                        self.hwnd,
                        None,
                        r.left,
                        r.top,
                        r.width,
                        r.height,
                        SWP_NOZORDER | SWP_FRAMECHANGED,
                    );
                    if r.maximized {
                        ShowWindow(self.hwnd, SW_MAXIMIZE);
                    }
                }
                false
            }
        }
    }
}

/// 默认尺寸：1280×800 逻辑，按缩放换算；工作区装不下时缩到工作区的 92%，再居中。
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
        .max(min_w);
    let height = ((f64::from(DEFAULT_LOGICAL_H) * scale).round() as i32)
        .min(work_h * 92 / 100)
        .max(min_h);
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

/// Win11 的窗口圆角：平时要，全屏铺满显示器时不要（否则四角会露出桌面）。
unsafe fn set_corner_rounding(hwnd: HWND, round: bool) {
    let pref = DWM_WINDOW_CORNER_PREFERENCE(if round {
        DWMWCP_ROUND.0
    } else {
        DWMWCP_DONOTROUND.0
    });
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        &pref as *const _ as *mut _,
        std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
    );
}

/// Island 跟随客户区。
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

unsafe extern "system" fn session_wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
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
            result
        }
        WM_SIZE => {
            let island = HWND(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as _);
            if island.0 != 0 {
                fit_island(hwnd, island);
            }
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_DPICHANGED => {
            // 系统建议矩形（l 指向 RECT）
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
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_CLOSE => {
            // 直接通知 App 断开会话并销毁窗口（不再弹关闭确认卡片）。
            CLOSE_REQUESTED.store(true, Ordering::SeqCst);
            wake_main(2);
            LRESULT(0)
        }
        WM_SETFOCUS => {
            // 窗口回到前台、指针没动：把舞台上该显示的光标再设一遍（见 `ui::cursor::refresh`）；
            // 键盘焦点回来时经同一 FIFO 通道对齐锁定态（被控端可能在自己的键盘上翻过 CapsLock）
            super::cursor::refresh();
            enqueue_session_focus_gained();
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_KILLFOCUS => {
            // XAML Island 子窗口（InputSite）接管焦点时会向宿主窗口发 WM_KILLFOCUS，必须排除子窗口；
            // 仅当焦点离开本窗口树时按 FIFO 释放按压态，且绝不在此修改 SESSION_WINDOW_ACTIVE（防弹窗回点卡死钩子）。
            let new_focus = HWND(w.0 as _);
            let leaving_tree =
                new_focus.0 == 0 || (new_focus != hwnd && !IsChild(hwnd, new_focus).as_bool());
            if leaving_tree {
                enqueue_session_release_all();
            }
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_CANCELMODE => {
            super::title_drag::cancel_for_hwnd(hwnd.0);
            enqueue_session_release_all();
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_ENTERSIZEMOVE | WM_ENTERMENULOOP => {
            SESSION_IN_MODAL_LOOP.store(true, Ordering::Release);
            super::title_drag::cancel_for_hwnd(hwnd.0);
            enqueue_session_release_all();
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_EXITSIZEMOVE | WM_EXITMENULOOP => {
            SESSION_IN_MODAL_LOOP.store(false, Ordering::Release);
            enqueue_session_active_changed(SESSION_WINDOW_ACTIVE.load(Ordering::Acquire));
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_ACTIVATE => {
            let active_code = (w.0 & 0xFFFF) as u32;
            let minimized = ((w.0 >> 16) & 0xFFFF) != 0;
            if active_code == WA_INACTIVE || minimized {
                SESSION_WINDOW_ACTIVE.store(false, Ordering::Release);
                SESSION_IN_MODAL_LOOP.store(false, Ordering::Release);
                super::title_drag::cancel_for_hwnd(hwnd.0);
                enqueue_session_release_all();
                enqueue_session_active_changed(false);
            } else {
                SESSION_WINDOW_ACTIVE.store(true, Ordering::Release);
                super::cursor::refresh();
                enqueue_session_focus_gained();
                enqueue_session_active_changed(true);
            }
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_SETCURSOR => {
            // 兜底：消息循环已经把派给输入站点的那一份吃掉了；有谁把这条消息送到顶层窗口
            // （指针在舞台上）也按策略设。其余交给默认处理（状态条、缩放边框）
            if super::cursor::on_set_cursor(l) {
                super::cursor::HANDLED
            } else {
                DefWindowProcW(hwnd, msg, w, l)
            }
        }
        WM_DESTROY => {
            SESSION_WINDOW_ACTIVE.store(false, Ordering::Release);
            SESSION_IN_MODAL_LOOP.store(false, Ordering::Release);
            super::shortcut_hook::clear_session_target(hwnd.0);
            detach_input_bridge();
            super::title_drag::unregister_hwnd(hwnd.0);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            // 远端光标形状不再有人用：光标回系统默认，句柄全销毁
            super::cursor::reset();
            super::cursor::detach_session_window();
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

/// 根据视频分辨率与显示器工作区计算贴合无黑边的逻辑窗口尺寸。
pub(crate) fn compute_fit_session_window_size(
    video_w: u32,
    video_h: u32,
    work_w: f64,
    work_h: f64,
    current_client: Option<(f64, f64)>,
    toolbar_h: f64,
) -> (f64, f64) {
    let vw = f64::from(video_w.max(1));
    let vh = f64::from(video_h.max(1));
    let aspect = vw / vh;
    let min_w = f64::from(MIN_LOGICAL_W);
    let min_h = f64::from(MIN_LOGICAL_H);
    let max_w = (work_w * 0.96).max(min_w);
    let max_h = (work_h * 0.96).max(min_h);
    let max_stage_w = max_w;
    let max_stage_h = (max_h - toolbar_h).max(min_h - toolbar_h);
    let min_stage_w = min_w;
    let min_stage_h = (min_h - toolbar_h).max(1.0);

    let (mut stage_w, mut stage_h) = match current_client {
        Some((cw, ch)) if cw > 100.0 && ch > toolbar_h + 100.0 => {
            let cur_stage_w = cw;
            let cur_stage_h = ch - toolbar_h;
            if cur_stage_w / cur_stage_h > aspect {
                (cur_stage_h * aspect, cur_stage_h)
            } else {
                (cur_stage_w, cur_stage_w / aspect)
            }
        }
        _ => {
            let base_w = f64::from(DEFAULT_LOGICAL_W).min(max_stage_w);
            (base_w, base_w / aspect)
        }
    };

    if stage_w < min_stage_w {
        let scale = min_stage_w / stage_w;
        if stage_h * scale <= max_stage_h {
            stage_w = min_stage_w;
            stage_h *= scale;
        }
    }
    if stage_h < min_stage_h {
        let scale = min_stage_h / stage_h;
        if stage_w * scale <= max_stage_w {
            stage_h = min_stage_h;
            stage_w *= scale;
        }
    }
    if stage_w > max_stage_w {
        let scale = max_stage_w / stage_w;
        stage_w *= scale;
        stage_h *= scale;
    }
    if stage_h > max_stage_h {
        let scale = max_stage_h / stage_h;
        stage_w *= scale;
        stage_h *= scale;
    }

    if aspect >= 1.0 {
        let mut win_h = (stage_h + toolbar_h).round().clamp(min_h, max_h);
        let mut win_w = ((win_h - toolbar_h).max(1.0) * aspect).round();
        if win_w > max_w {
            win_h = ((max_w / aspect).floor() + toolbar_h).clamp(min_h, max_h);
            win_w = ((win_h - toolbar_h).max(1.0) * aspect).round().min(max_w);
        } else if win_w < min_w {
            win_h = ((min_w / aspect).ceil() + toolbar_h).clamp(min_h, max_h);
            win_w = ((win_h - toolbar_h).max(1.0) * aspect)
                .round()
                .clamp(min_w, max_w);
        }
        (win_w.clamp(min_w, max_w), win_h)
    } else {
        let mut win_w = stage_w.round().clamp(min_w, max_w);
        let mut win_h = (win_w / aspect + toolbar_h).round();
        if win_h > max_h {
            win_w = ((max_h - toolbar_h).max(1.0) * aspect)
                .floor()
                .clamp(min_w, max_w);
            win_h = (win_w / aspect + toolbar_h).round().min(max_h);
        } else if win_h < min_h {
            win_w = ((min_h - toolbar_h).max(1.0) * aspect)
                .ceil()
                .clamp(min_w, max_w);
            win_h = (win_w / aspect + toolbar_h).round().clamp(min_h, max_h);
        }
        (win_w, win_h.clamp(min_h, max_h))
    }
}

#[cfg(test)]
mod tests {
    use super::compute_fit_session_window_size;

    #[test]
    fn fit_window_eliminates_aspect_mismatch_and_respects_bounds() {
        let (w, h) = compute_fit_session_window_size(
            1920,
            1080,
            1920.0,
            1040.0,
            Some((1280.0, 900.0)),
            40.0,
        );
        assert_eq!((w, h), (1280.0, 760.0));
        let stage_aspect = w / (h - 40.0);
        assert!((stage_aspect - (16.0 / 9.0)).abs() < 0.01);

        let (pw, ph) = compute_fit_session_window_size(1080, 1920, 1920.0, 1040.0, None, 40.0);
        assert!(pw >= 640.0 && ph <= 1040.0 * 0.96 + 0.5);
    }
}
