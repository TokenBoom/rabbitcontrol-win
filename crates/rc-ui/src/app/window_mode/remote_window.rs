//! 控制端独立原生多窗口宿主（Win32 HWND + 输入路由 + 本地 IME Unicode 透传 + 文件拖入）。
//!
//! - 通过栈上 `CreateParams` 在 `WM_NCCREATE` 的 `DefWindowProcW` 成功返回后再转移 `Box<WindowUserData>` 所有权，
//!   并在 `WM_NCDESTROY` 单次回收，无论何阶段失败均保证零双重释放、零内存泄漏；
//! - 每次访问 `GWLP_USERDATA` 均通过短作用域闭包完成，绝不跨 `DefWindowProcW` / `SetCapture` / `ReleaseCapture` 持引用，
//!   杜绝重入 `WM_NCDESTROY` 时的别名 UB；
//! - `WindowUserData` 持有 `Cell<u8>` 的 `stream_id`（拓扑切流时即时同步）与 5 键鼠标 `buttons_down_mask`；
//! - 全路径使用 `crate::ui::shell::post_ui_event` 合并唤醒主线程，避免 1000 Hz 鼠标移动淹没消息队列；
//! - 完整覆盖 `WM_ACTIVATE(WA_INACTIVE)` / `WM_KILLFOCUS` / `WM_CANCELMODE` / `WM_ENTERSIZEMOVE` /
//!   `WM_ENTERMENULOOP`（FIFO `ReleaseHeld`）、`WM_CAPTURECHANGED`（FIFO `ReleaseButtons`，零光标瞬移）与
//!   `WM_SYSCHAR`（拦截系统菜单劫持与错误提示音），复用 `held_input::normalize_win_scancode`、`MapVirtualKeyW`
//!   软键盘回落、`CapsLock` 重复过滤及无锁原子 `Alt+F4`/`Alt+Space` 例外放行。

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::OnceLock;

use rc_client_core::display_ctrl::{WindowTopologyItem, WindowTopologyState};
use rc_input::{InputEvent, MouseButton};
use windows58::core::{HSTRING, PCWSTR};
use windows58::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows58::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows58::Win32::System::LibraryLoader::GetModuleHandleW;
use windows58::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};
use windows58::Win32::UI::Input::Ime::{
    ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, GCS_RESULTSTR,
};
use windows58::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, GetKeyState, MapVirtualKeyW, ReleaseCapture, SetCapture, MAPVK_VK_TO_VSC_EX,
    VK_CAPITAL, VK_CONTROL, VK_F4, VK_PROCESSKEY, VK_SHIFT, VK_SPACE,
};
use windows58::Win32::UI::Shell::{
    DragAcceptFiles, DragFinish, DragQueryFileW, DragQueryPoint, HDROP,
};
use windows58::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetForegroundWindow,
    GetWindowLongPtrW, GetWindowRect, IsChild, LoadCursorW, RegisterClassW, SetWindowLongPtrW,
    SetWindowTextW, ShowWindow, CREATESTRUCTW, CW_USEDEFAULT, GWLP_USERDATA, IDC_ARROW,
    SIZE_MINIMIZED, SW_HIDE, SW_MINIMIZE, SW_SHOWNA, SW_SHOWNOACTIVATE, WA_INACTIVE, WHEEL_DELTA,
    WM_ACTIVATE, WM_CANCELMODE, WM_CAPTURECHANGED, WM_CLOSE, WM_DROPFILES, WM_ENTERMENULOOP,
    WM_ENTERSIZEMOVE, WM_EXITSIZEMOVE, WM_IME_COMPOSITION, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_NCCREATE, WM_NCDESTROY, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETFOCUS, WM_SIZE,
    WM_SYSCHAR, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

pub(crate) struct BoundRemoteWindow {
    pub(crate) stream_id: u8,
    pub(crate) hwnd: usize,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

#[derive(Debug, Clone)]
pub(crate) enum RemoteWindowAction {
    Input {
        window_id: u32,
        event: InputEvent,
    },
    MouseButton {
        window_id: u32,
        x: u16,
        y: u16,
        button: MouseButton,
        pressed: bool,
    },
    Key {
        window_id: u32,
        scancode: u16,
        pressed: bool,
    },
    UnicodeText {
        window_id: u32,
        text: String,
    },
    Focus(u32),
    /// 失焦 / 模态移动缩放 / 系统菜单 / 取消模式：按窗口粒度 LIFO 释放全部鼠标键与键盘键。
    ReleaseHeld(u32),
    /// `WM_CAPTURECHANGED` 专用：仅释放单扇窗口按住的鼠标键，不移动光标也不误释键盘。
    ReleaseButtons(u32),
    Resize {
        window_id: u32,
        /// 目标逻辑宽度（已按控制端本窗实时 DPI 换算，P0-1）。
        width: u32,
        /// 目标逻辑高度（已按控制端本窗实时 DPI 换算，P0-1）。
        height: u32,
    },
    ClientResize {
        stream_id: u8,
        width: u32,
        height: u32,
    },
    /// 本地关闭镜像窗口：仅脱离镜像（解除本地绑定），不关远端窗口；
    /// 按住 Shift 关闭则触发 [`Self::CloseRemote`] 请求安全关闭远端单窗。
    Detach(u32),
    /// 按住 Shift 关闭镜像窗口：发送 `WindowCloseReq` 安全关闭远端单窗并脱离本地镜像。
    CloseRemote(u32),
    FileDrop {
        window_id: u32,
        x: i32,
        y: i32,
        path: PathBuf,
    },
}

struct WindowUserData {
    window_id: u32,
    stream_id: Cell<u8>,
    /// 5 键按压位掩码（Left=bit0, Right=bit1, Middle=bit2, X1=bit3, X2=bit4），仅 UI 线程访问。
    buttons_down_mask: Cell<u8>,
    tx: Sender<RemoteWindowAction>,
}

/// 栈上建窗参数包：仅在 `WM_NCCREATE` 的 `DefWindowProcW` 成功返回后通过 `.take()` 转移所有权至 `GWLP_USERDATA`，
/// 无论 `CreateWindowExW` 在 `WM_NCCREATE` 之前、期间还是之后失败，均保证精确释放一次（零双重释放、零泄漏）。
struct CreateParams {
    user_data: Option<Box<WindowUserData>>,
}

static MAIN_HWND: OnceLock<isize> = OnceLock::new();

pub(crate) fn set_main_hwnd_for_remote_windows(hwnd: isize) {
    let _ = MAIN_HWND.set(hwnd);
}

fn wake_ui() {
    if let Some(&main) = MAIN_HWND.get() {
        crate::ui::shell::post_ui_event(main);
    }
}

unsafe fn with_user_data<R>(hwnd: HWND, f: impl FnOnce(&WindowUserData) -> R) -> Option<R> {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WindowUserData;
    if ptr.is_null() {
        return None;
    }
    Some(f(&*ptr))
}

unsafe fn emit_for_hwnd(hwnd: HWND, build: impl FnOnce(&WindowUserData) -> RemoteWindowAction) {
    let sent = with_user_data(hwnd, |data| {
        let _ = data.tx.send(build(data));
    })
    .is_some();
    if sent {
        wake_ui();
    }
}

unsafe fn release_capture_if_owned(hwnd: HWND) {
    if GetCapture() == hwnd {
        let _ = ReleaseCapture();
    }
}

unsafe fn clear_window_capture_state(hwnd: HWND) {
    let _ = with_user_data(hwnd, |data| data.buttons_down_mask.set(0));
    release_capture_if_owned(hwnd);
}

unsafe fn update_window_stream_id(hwnd: HWND, stream_id: u8) {
    let _ = with_user_data(hwnd, |data| data.stream_id.set(stream_id));
}

fn mouse_button_bit(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1 << 0,
        MouseButton::Right => 1 << 1,
        MouseButton::Middle => 1 << 2,
        MouseButton::X1 => 1 << 3,
        MouseButton::X2 => 1 << 4,
    }
}

thread_local! {
    static CLASS_REGISTERED: RefCell<bool> = const { RefCell::new(false) };
}

fn ensure_class_registered() -> Result<(), String> {
    CLASS_REGISTERED.with(|done| {
        if *done.borrow() {
            return Ok(());
        }
        unsafe {
            let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            let class_name = HSTRING::from("RabbitControlRemoteAppWindow");
            let cursor = LoadCursorW(None, IDC_ARROW).map_err(|e| e.to_string())?;
            let wc = WNDCLASSW {
                hInstance: instance.into(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                lpfnWndProc: Some(remote_wndproc),
                hCursor: cursor,
                ..Default::default()
            };
            if RegisterClassW(&wc) == 0 {
                let err = windows58::core::Error::from_win32();
                // ERROR_CLASS_ALREADY_EXISTS (0x80070582)
                if err.code().0 != 0x8007_0582u32 as i32 {
                    return Err(format!("注册远端窗口类失败：{err}"));
                }
            }
        }
        *done.borrow_mut() = true;
        Ok(())
    })
}

struct ManagedWindow {
    hwnd: HWND,
    stream_id: u8,
    title: String,
    state: WindowTopologyState,
}

/// 管理控制端为各远端应用窗口创建的原生 Win32 宿主窗口。
pub(crate) struct RemoteWindowManager {
    windows: HashMap<u32, ManagedWindow>,
    tx: Sender<RemoteWindowAction>,
    rx: Receiver<RemoteWindowAction>,
}

impl RemoteWindowManager {
    pub(crate) fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            windows: HashMap::new(),
            tx,
            rx,
        }
    }

    pub(crate) fn drain_actions(&self) -> Vec<RemoteWindowAction> {
        let mut out = Vec::new();
        while let Ok(a) = self.rx.try_recv() {
            out.push(a);
        }
        out
    }

    /// 检查 `window_id` 当前是否仍由本地托管（用于丢弃 `Detach`/移除后的尾随动作）。
    pub(crate) fn contains_window(&self, window_id: u32) -> bool {
        self.windows.contains_key(&window_id)
    }

    /// 是否存在至少一扇活跃的远端镜像应用窗口（不含选择器弹窗本身）。
    pub(crate) fn has_active_windows(&self) -> bool {
        !self.windows.is_empty()
    }

    /// 检查当前前台窗口是否为任意一扇托管中的单应用镜像窗（供 `on_tick` 锁屏自愈使用）。
    pub(crate) fn is_any_window_foreground(&self) -> bool {
        if self.windows.is_empty() {
            return false;
        }
        let fg = unsafe { GetForegroundWindow() };
        !fg.0.is_null() && self.windows.values().any(|w| w.hwnd == fg)
    }

    /// 计算在最新拓扑中即将被移除的窗口 ID（供调用方在销毁本地 HWND 前先向远端释放其按压态）。
    pub(crate) fn removed_window_ids(&self, items: &[WindowTopologyItem]) -> Vec<u32> {
        let mut removed: Vec<u32> = self
            .windows
            .keys()
            .copied()
            .filter(|id| !items.iter().any(|w| w.stream_id > 0 && w.window_id == *id))
            .collect();
        removed.sort_unstable();
        removed
    }

    /// 清空全部托管镜像窗的按压掩码并释放鼠标捕获（本机锁屏、切只读观看与会话级全释放共用）。
    pub(crate) fn reset_all_captures(&self) {
        for win in self.windows.values() {
            unsafe {
                clear_window_capture_state(win.hwnd);
            }
        }
    }

    /// 按拓扑快照增量同步本地原生窗口，返回 `(新增绑定列表, 已移除流 ID 列表)`。
    pub(crate) fn sync_topology(
        &mut self,
        items: &[WindowTopologyItem],
    ) -> (Vec<BoundRemoteWindow>, Vec<u8>) {
        let mut bound = Vec::new();
        let mut unbound = Vec::new();

        let active_ids: HashMap<u32, &WindowTopologyItem> = items
            .iter()
            .filter(|w| w.stream_id > 0)
            .map(|w| (w.window_id, w))
            .collect();

        let to_remove: Vec<u32> = self
            .windows
            .keys()
            .copied()
            .filter(|id| !active_ids.contains_key(id))
            .collect();
        for id in to_remove {
            if let Some(win) = self.windows.remove(&id) {
                unbound.push(win.stream_id);
                unsafe {
                    clear_window_capture_state(win.hwnd);
                    let _ = DestroyWindow(win.hwnd);
                }
            }
        }

        for (&window_id, item) in &active_ids {
            if let Some(existing) = self.windows.get_mut(&window_id) {
                if existing.title != item.title {
                    existing.title = item.title.clone();
                    let title_w = HSTRING::from(&item.title);
                    unsafe {
                        let _ = SetWindowTextW(existing.hwnd, &title_w);
                    }
                }
                if existing.state != item.state {
                    existing.state = item.state;
                    unsafe {
                        let _ = match item.state {
                            WindowTopologyState::Minimized => {
                                ShowWindow(existing.hwnd, SW_MINIMIZE)
                            }
                            WindowTopologyState::Suppressed | WindowTopologyState::OffSpace => {
                                ShowWindow(existing.hwnd, SW_HIDE)
                            }
                            WindowTopologyState::Normal => ShowWindow(existing.hwnd, SW_SHOWNA),
                        };
                    }
                }
                if existing.stream_id != item.stream_id {
                    unbound.push(existing.stream_id);
                    existing.stream_id = item.stream_id;
                    unsafe {
                        update_window_stream_id(existing.hwnd, item.stream_id);
                    }
                    let (cw, ch) = client_size_of(existing.hwnd);
                    bound.push(BoundRemoteWindow {
                        stream_id: item.stream_id,
                        hwnd: existing.hwnd.0 as usize,
                        width: cw,
                        height: ch,
                    });
                }
                continue;
            }

            if let Ok(hwnd) = create_remote_window(item, self.tx.clone()) {
                let (cw, ch) = client_size_of(hwnd);
                bound.push(BoundRemoteWindow {
                    stream_id: item.stream_id,
                    hwnd: hwnd.0 as usize,
                    width: cw,
                    height: ch,
                });
                self.windows.insert(
                    window_id,
                    ManagedWindow {
                        hwnd,
                        stream_id: item.stream_id,
                        title: item.title.clone(),
                        state: item.state,
                    },
                );
            }
        }

        (bound, unbound)
    }

    pub(crate) fn remove_window(&mut self, window_id: u32) -> Option<u8> {
        if let Some(win) = self.windows.remove(&window_id) {
            unsafe {
                clear_window_capture_state(win.hwnd);
                let _ = DestroyWindow(win.hwnd);
            }
            Some(win.stream_id)
        } else {
            None
        }
    }

    pub(crate) fn close_all(&mut self) {
        for (_, win) in self.windows.drain() {
            unsafe {
                clear_window_capture_state(win.hwnd);
                let _ = DestroyWindow(win.hwnd);
            }
        }
    }
}

impl Drop for RemoteWindowManager {
    fn drop(&mut self) {
        self.close_all();
    }
}

fn client_size_of(hwnd: HWND) -> (u32, u32) {
    let mut rc = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut rc) }.is_ok() {
        (
            (rc.right - rc.left).max(1) as u32,
            (rc.bottom - rc.top).max(1) as u32,
        )
    } else {
        (800, 600)
    }
}

fn create_remote_window(
    item: &WindowTopologyItem,
    tx: Sender<RemoteWindowAction>,
) -> Result<HWND, String> {
    ensure_class_registered()?;
    let instance = unsafe { GetModuleHandleW(None) }.map_err(|e| e.to_string())?;
    let class_name = HSTRING::from("RabbitControlRemoteAppWindow");
    let title = if item.title.is_empty() {
        format!("远端窗口 #{}", item.window_id)
    } else {
        item.title.clone()
    };
    let title_w = HSTRING::from(&title);
    // item.rel_w / item.rel_h 为逻辑点尺寸（对齐 macOS 语义，P0-1），建窗时按控制端本机 DPI 换算物理像素
    let local_dpi = unsafe { GetDpiForSystem() }.max(96);
    let local_scale = f64::from(local_dpi) / 96.0;
    let w = (f64::from(item.rel_w) * local_scale)
        .round()
        .clamp(320.0, 3840.0) as i32;
    let h = (f64::from(item.rel_h) * local_scale)
        .round()
        .clamp(240.0, 2160.0) as i32;
    let no_activate = crate::ui::no_activate();
    let style = if no_activate {
        WS_OVERLAPPEDWINDOW
    } else {
        WS_OVERLAPPEDWINDOW | WS_VISIBLE
    };

    let mut params = CreateParams {
        user_data: Some(Box::new(WindowUserData {
            window_id: item.window_id,
            stream_id: Cell::new(item.stream_id),
            buttons_down_mask: Cell::new(0),
            tx,
        })),
    };

    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            w,
            h,
            None,
            None,
            instance,
            Some((&raw mut params).cast()),
        )
    }
    .map_err(|e| format!("CreateWindowExW 失败：{e}"))?;

    unsafe {
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            std::mem::size_of::<i32>() as u32,
        );
        DragAcceptFiles(hwnd, true);
        if no_activate {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
    }
    Ok(hwnd)
}

fn normalize_client_point(hwnd: HWND, lparam: LPARAM) -> (u16, u16) {
    let x = (lparam.0 & 0xFFFF) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
    let mut rc = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut rc) }.is_err() {
        return (0, 0);
    }
    let w = (rc.right - rc.left).max(1) as f64;
    let h = (rc.bottom - rc.top).max(1) as f64;
    let nx = ((x as f64 / w).clamp(0.0, 1.0) * 65535.0).round() as u16;
    let ny = ((y as f64 / h).clamp(0.0, 1.0) * 65535.0).round() as u16;
    (nx, ny)
}

unsafe fn normalize_key_message_scancode(vk: u16, raw_scan: u16, is_extended: bool) -> u16 {
    let sc = crate::app::held_input::normalize_win_scancode(vk, raw_scan, is_extended);
    if sc != 0 || raw_scan != 0 {
        return sc;
    }
    // 软键盘 / SendInput 未填扫描码时通过 MapVirtualKeyW(MAPVK_VK_TO_VSC_EX) 回落补全硬件扫描码。
    let vsc = MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX);
    if vsc == 0 {
        return 0;
    }
    let mapped_scan = (vsc & 0xFF) as u16;
    let mapped_ext = is_extended || ((vsc >> 8) & 0xFF) == 0xE0;
    crate::app::held_input::normalize_win_scancode(vk, mapped_scan, mapped_ext)
}

unsafe extern "system" fn remote_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            // 必须先让 DefWindowProcW(WM_NCCREATE) 成功返回 TRUE 再转移所有权：
            // 若 DefWindowProcW 返回 FALSE，Windows 不会派发 WM_NCDESTROY，留给栈上 CreateParams 自动析构，零泄漏。
            let res = DefWindowProcW(hwnd, msg, wparam, lparam);
            if res.0 == 0 {
                return res;
            }
            if lparam.0 != 0 {
                let cs = &*(lparam.0 as *const CREATESTRUCTW);
                let create_params = cs.lpCreateParams as *mut CreateParams;
                if !create_params.is_null() {
                    if let Some(boxed) = (*create_params).user_data.take() {
                        let ptr = Box::into_raw(boxed);
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
                    }
                }
            }
            res
        }
        WM_NCDESTROY => {
            // 先归零 GWLP_USERDATA 再释放捕获并 drop Box，且绝不在此之前构造 &WindowUserData，杜绝别名 UB。
            let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut WindowUserData;
            release_capture_if_owned(hwnd);
            if !ptr.is_null() {
                drop(Box::from_raw(ptr));
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE => {
            let (nx, ny) = normalize_client_point(hwnd, lparam);
            emit_for_hwnd(hwnd, |data| RemoteWindowAction::Input {
                window_id: data.window_id,
                event: InputEvent::MouseMove { x: nx, y: ny },
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let (nx, ny) = normalize_client_point(hwnd, lparam);
            let (button, pressed) = match msg {
                WM_LBUTTONDOWN => (MouseButton::Left, true),
                WM_LBUTTONUP => (MouseButton::Left, false),
                WM_RBUTTONDOWN => (MouseButton::Right, true),
                WM_RBUTTONUP => (MouseButton::Right, false),
                WM_MBUTTONDOWN => (MouseButton::Middle, true),
                WM_MBUTTONUP => (MouseButton::Middle, false),
                WM_XBUTTONDOWN => {
                    let xbtn = ((wparam.0 >> 16) & 0xFFFF) as u16;
                    (
                        if xbtn == 1 {
                            MouseButton::X1
                        } else {
                            MouseButton::X2
                        },
                        true,
                    )
                }
                _ => {
                    let xbtn = ((wparam.0 >> 16) & 0xFFFF) as u16;
                    (
                        if xbtn == 1 {
                            MouseButton::X1
                        } else {
                            MouseButton::X2
                        },
                        false,
                    )
                }
            };
            let bit = mouse_button_bit(button);
            let capture_action = with_user_data(hwnd, |data| {
                let prev_mask = data.buttons_down_mask.get();
                let next_mask = if pressed {
                    prev_mask | bit
                } else {
                    prev_mask & !bit
                };
                data.buttons_down_mask.set(next_mask);
                let _ = data.tx.send(RemoteWindowAction::MouseButton {
                    window_id: data.window_id,
                    x: nx,
                    y: ny,
                    button,
                    pressed,
                });
                if prev_mask == 0 && next_mask != 0 {
                    Some(true)
                } else if prev_mask != 0 && next_mask == 0 {
                    Some(false)
                } else {
                    None
                }
            });
            if let Some(action) = capture_action {
                wake_ui();
                // 严格在释放 &WindowUserData 并入队按键后再改鼠标捕获，防止同步 WM_CAPTURECHANGED 乱序或别名冲突。
                match action {
                    Some(true) => {
                        let _ = SetCapture(hwnd);
                    }
                    Some(false) => {
                        release_capture_if_owned(hwnd);
                    }
                    None => {}
                }
            }
            if matches!(msg, WM_XBUTTONDOWN | WM_XBUTTONUP) {
                LRESULT(1)
            } else {
                LRESULT(0)
            }
        }
        WM_CAPTURECHANGED => {
            let sent = with_user_data(hwnd, |data| {
                if data.buttons_down_mask.replace(0) != 0 {
                    let _ = data
                        .tx
                        .send(RemoteWindowAction::ReleaseButtons(data.window_id));
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
            if sent {
                wake_ui();
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
            let steps = (i32::from(delta) / WHEEL_DELTA as i32).clamp(-32, 32) as i16;
            if steps != 0 {
                emit_for_hwnd(hwnd, |data| RemoteWindowAction::Input {
                    window_id: data.window_id,
                    event: InputEvent::MouseWheel {
                        delta: steps,
                        horizontal: msg == WM_MOUSEHWHEEL,
                    },
                });
            }
            LRESULT(0)
        }
        WM_SYSCHAR => {
            // TranslateMessage 在派发 WM_SYSKEYDOWN 前就已生成 WM_SYSCHAR；
            // 仅当系统快捷键转发关闭且为纯 Alt+Space 时放行 DefWindowProcW 弹本地系统菜单，
            // 其余全部拦截（防止 Alt+Space 劫持焦捕，以及 Alt+<字母> 触发系统错误提示音 MessageBeep）。
            if wparam.0 == usize::from(VK_SPACE.0)
                && !crate::app::held_input::shortcut_policy_snapshot().0
            {
                let ctrl_down = (GetKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0;
                let shift_down = (GetKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0;
                if !ctrl_down && !shift_down {
                    return DefWindowProcW(hwnd, msg, wparam, lparam);
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            let vk = (wparam.0 & 0xFFFF) as u16;
            if vk == VK_PROCESSKEY.0 {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let pressed = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let raw_scan = ((lparam.0 >> 16) & 0xFF) as u16;
            let is_extended = ((lparam.0 >> 24) & 1) != 0;
            let alt_down = ((lparam.0 >> 29) & 1) != 0;
            let was_key_down = ((lparam.0 >> 30) & 1) != 0;

            // 无锁原子策略放行纯本地 Alt+F4（触发 WM_CLOSE → Detach）与本地 Alt+Space（系统菜单）。
            if msg == WM_SYSKEYDOWN && alt_down {
                let ctrl_down = (GetKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0;
                let shift_down = (GetKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0;
                if !ctrl_down && !shift_down {
                    if vk == VK_F4.0 && crate::app::held_input::is_alt_f4_local_by_policy() {
                        return DefWindowProcW(hwnd, msg, wparam, lparam);
                    }
                    if vk == VK_SPACE.0 && !crate::app::held_input::shortcut_policy_snapshot().0 {
                        return DefWindowProcW(hwnd, msg, wparam, lparam);
                    }
                }
            }

            // CapsLock 边沿翻转脉冲协议：过滤长按自动重复 KeyDown。
            if pressed && was_key_down && vk == VK_CAPITAL.0 {
                return LRESULT(0);
            }

            let scancode = normalize_key_message_scancode(vk, raw_scan, is_extended);
            if scancode != 0 {
                emit_for_hwnd(hwnd, |data| RemoteWindowAction::Key {
                    window_id: data.window_id,
                    scancode,
                    pressed,
                });
            }
            LRESULT(0)
        }
        WM_IME_COMPOSITION => {
            if (lparam.0 as u32 & GCS_RESULTSTR.0) != 0 {
                let himc = ImmGetContext(hwnd);
                if !himc.is_invalid() {
                    let bytes = ImmGetCompositionStringW(himc, GCS_RESULTSTR, None, 0);
                    if bytes > 0 {
                        let count = (bytes as usize) / 2;
                        let mut buf = vec![0u16; count];
                        let read = ImmGetCompositionStringW(
                            himc,
                            GCS_RESULTSTR,
                            Some(buf.as_mut_ptr().cast()),
                            bytes as u32,
                        );
                        if read > 0 {
                            let chars = (read as usize) / 2;
                            let text = String::from_utf16_lossy(&buf[..chars]);
                            if !text.is_empty() {
                                emit_for_hwnd(hwnd, |data| RemoteWindowAction::UnicodeText {
                                    window_id: data.window_id,
                                    text,
                                });
                            }
                        }
                    }
                    let _ = ImmReleaseContext(hwnd, himc);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_ACTIVATE => {
            let active_code = (wparam.0 & 0xFFFF) as u32;
            let minimized = ((wparam.0 >> 16) & 0xFFFF) != 0;
            if active_code == WA_INACTIVE || minimized {
                clear_window_capture_state(hwnd);
                emit_for_hwnd(hwnd, |data| RemoteWindowAction::ReleaseHeld(data.window_id));
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SETFOCUS => {
            emit_for_hwnd(hwnd, |data| RemoteWindowAction::Focus(data.window_id));
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_KILLFOCUS => {
            let new_focus = HWND(wparam.0 as *mut _);
            let leaving_tree =
                new_focus.0.is_null() || (new_focus != hwnd && !IsChild(hwnd, new_focus).as_bool());
            if leaving_tree {
                clear_window_capture_state(hwnd);
                emit_for_hwnd(hwnd, |data| RemoteWindowAction::ReleaseHeld(data.window_id));
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CANCELMODE | WM_ENTERSIZEMOVE | WM_ENTERMENULOOP => {
            clear_window_capture_state(hwnd);
            emit_for_hwnd(hwnd, |data| RemoteWindowAction::ReleaseHeld(data.window_id));
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_EXITSIZEMOVE => {
            let mut rc = RECT::default();
            if GetWindowRect(hwnd, &mut rc).is_ok() {
                // P0-1：将控制端物理窗口尺寸按当前显示器 DPI 换算为逻辑点回传，且不发控制端本地屏幕坐标 (x, y)
                let dpi = GetDpiForWindow(hwnd).max(96);
                let scale = f64::from(dpi) / 96.0;
                let logical_w = (f64::from((rc.right - rc.left).max(1)) / scale)
                    .round()
                    .max(160.0) as u32;
                let logical_h = (f64::from((rc.bottom - rc.top).max(1)) / scale)
                    .round()
                    .max(120.0) as u32;
                emit_for_hwnd(hwnd, |data| RemoteWindowAction::Resize {
                    window_id: data.window_id,
                    width: logical_w,
                    height: logical_h,
                });
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SIZE => {
            if wparam.0 != SIZE_MINIMIZED as usize {
                let cw = (lparam.0 & 0xFFFF) as u32;
                let ch = ((lparam.0 >> 16) & 0xFFFF) as u32;
                if cw > 0 && ch > 0 {
                    emit_for_hwnd(hwnd, |data| RemoteWindowAction::ClientResize {
                        stream_id: data.stream_id.get(),
                        width: cw,
                        height: ch,
                    });
                }
            }
            LRESULT(0)
        }
        WM_DROPFILES => {
            let hdrop = HDROP(wparam.0 as *mut _);
            let mut pt = POINT::default();
            let _ = DragQueryPoint(hdrop, &mut pt);
            let count = DragQueryFileW(hdrop, u32::MAX, None);
            for idx in 0..count {
                let len = DragQueryFileW(hdrop, idx, None);
                if len > 0 {
                    let mut buf = vec![0u16; len as usize + 1];
                    let got = DragQueryFileW(hdrop, idx, Some(&mut buf));
                    if got > 0 {
                        let path = PathBuf::from(String::from_utf16_lossy(&buf[..got as usize]));
                        emit_for_hwnd(hwnd, |data| RemoteWindowAction::FileDrop {
                            window_id: data.window_id,
                            x: pt.x,
                            y: pt.y,
                            path,
                        });
                    }
                }
            }
            DragFinish(hdrop);
            LRESULT(0)
        }
        WM_CLOSE => {
            // 普通关闭只脱离镜像；按住 Shift 关闭时请求安全关闭远端单窗（WindowCloseReq）
            let shift_held = (GetKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0;
            emit_for_hwnd(hwnd, |data| {
                if shift_held {
                    RemoteWindowAction::CloseRemote(data.window_id)
                } else {
                    RemoteWindowAction::Detach(data.window_id)
                }
            });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
