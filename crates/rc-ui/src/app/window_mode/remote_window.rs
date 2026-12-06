//! 控制端独立原生多窗口宿主（Win32 HWND + 输入路由 + 本地 IME Unicode 透传 + 文件拖入）。

use std::cell::RefCell;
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
use windows58::Win32::UI::Input::Ime::{
    ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext, GCS_RESULTSTR,
};
use windows58::Win32::UI::Input::KeyboardAndMouse::VK_PROCESSKEY;
use windows58::Win32::UI::Shell::{
    DragAcceptFiles, DragFinish, DragQueryFileW, DragQueryPoint, HDROP,
};
use windows58::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetWindowRect, LoadCursorW,
    PostMessageW, RegisterClassW, SetWindowTextW, ShowWindow, CREATESTRUCTW, CW_USEDEFAULT,
    GWLP_USERDATA, IDC_ARROW, SIZE_MINIMIZED, SW_HIDE, SW_MINIMIZE, SW_SHOWNA, WHEEL_DELTA,
    WM_CLOSE, WM_CREATE, WM_DROPFILES, WM_EXITSIZEMOVE, WM_IME_COMPOSITION, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_NCDESTROY, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETFOCUS, WM_SIZE, WM_SYSKEYDOWN,
    WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

use crate::ui::shell::UI_EVENT;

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
    UnicodeText {
        window_id: u32,
        text: String,
    },
    Focus(u32),
    Resize {
        window_id: u32,
        width: u32,
        height: u32,
        x: i32,
        y: i32,
    },
    ClientResize {
        stream_id: u8,
        width: u32,
        height: u32,
    },
    /// 本地关闭镜像窗口：仅脱离镜像（解除本地绑定），不关远端窗口——显式关闭远端走
    /// 选择器的「关闭应用」（对齐 macOS v0.2.52 的语义分离）。
    Detach(u32),
    FileDrop {
        window_id: u32,
        x: i32,
        y: i32,
        path: PathBuf,
    },
}

struct WindowUserData {
    window_id: u32,
    stream_id: u8,
    tx: Sender<RemoteWindowAction>,
}

static MAIN_HWND: OnceLock<isize> = OnceLock::new();

pub(crate) fn set_main_hwnd_for_remote_windows(hwnd: isize) {
    let _ = MAIN_HWND.set(hwnd);
}

fn wake_ui() {
    if let Some(&main) = MAIN_HWND.get() {
        unsafe {
            let _ = PostMessageW(HWND(main as *mut _), UI_EVENT, WPARAM(0x77), LPARAM(0));
        }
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
    let w = item.rel_w.clamp(320, 2560) as i32;
    let h = item.rel_h.clamp(240, 1600) as i32;

    let user_data = Box::new(WindowUserData {
        window_id: item.window_id,
        stream_id: item.stream_id,
        tx,
    });
    let user_ptr = Box::into_raw(user_data);

    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            w,
            h,
            None,
            None,
            instance,
            Some(user_ptr.cast()),
        )
    }
    .map_err(|e| {
        unsafe { drop(Box::from_raw(user_ptr)) };
        format!("CreateWindowExW 失败：{e}")
    })?;

    unsafe {
        let dark: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            std::mem::size_of::<i32>() as u32,
        );
        DragAcceptFiles(hwnd, true);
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

fn extract_scancode(lparam: LPARAM) -> u16 {
    let raw = ((lparam.0 >> 16) & 0xFF) as u16;
    let extended = ((lparam.0 >> 24) & 1) != 0;
    if extended {
        0xE000 | raw
    } else {
        raw
    }
}

unsafe extern "system" fn remote_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        let cs = &*(lparam.0 as *const CREATESTRUCTW);
        let ptr = cs.lpCreateParams as isize;
        windows58::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr);
        return LRESULT(0);
    }

    let ptr = windows58::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, GWLP_USERDATA)
        as *mut WindowUserData;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let data = &*ptr;
    let send = |act: RemoteWindowAction| {
        let _ = data.tx.send(act);
        wake_ui();
    };

    match msg {
        WM_MOUSEMOVE => {
            let (nx, ny) = normalize_client_point(hwnd, lparam);
            send(RemoteWindowAction::Input {
                window_id: data.window_id,
                event: InputEvent::MouseMove { x: nx, y: ny },
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let (nx, ny) = normalize_client_point(hwnd, lparam);
            send(RemoteWindowAction::Input {
                window_id: data.window_id,
                event: InputEvent::MouseMove { x: nx, y: ny },
            });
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
            send(RemoteWindowAction::Input {
                window_id: data.window_id,
                event: InputEvent::MouseButton { button, pressed },
            });
            LRESULT(0)
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
            let steps = (i32::from(delta) / WHEEL_DELTA as i32).clamp(-32, 32) as i16;
            if steps != 0 {
                send(RemoteWindowAction::Input {
                    window_id: data.window_id,
                    event: InputEvent::MouseWheel {
                        delta: steps,
                        horizontal: msg == WM_MOUSEHWHEEL,
                    },
                });
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            if wparam.0 as u16 == VK_PROCESSKEY.0 {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let pressed = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let scancode = extract_scancode(lparam);
            if scancode != 0 {
                send(RemoteWindowAction::Input {
                    window_id: data.window_id,
                    event: InputEvent::Key {
                        scancode,
                        pressed,
                        modifiers: 0,
                    },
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
                                send(RemoteWindowAction::UnicodeText {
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
        WM_SETFOCUS => {
            send(RemoteWindowAction::Focus(data.window_id));
            LRESULT(0)
        }
        WM_EXITSIZEMOVE => {
            let mut rc = RECT::default();
            if GetWindowRect(hwnd, &mut rc).is_ok() {
                send(RemoteWindowAction::Resize {
                    window_id: data.window_id,
                    width: (rc.right - rc.left).max(160) as u32,
                    height: (rc.bottom - rc.top).max(120) as u32,
                    x: rc.left,
                    y: rc.top,
                });
            }
            LRESULT(0)
        }
        WM_SIZE => {
            if wparam.0 != SIZE_MINIMIZED as usize {
                let cw = (lparam.0 & 0xFFFF) as u32;
                let ch = ((lparam.0 >> 16) & 0xFFFF) as u32;
                if cw > 0 && ch > 0 {
                    send(RemoteWindowAction::ClientResize {
                        stream_id: data.stream_id,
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
                        send(RemoteWindowAction::FileDrop {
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
            // 本地关闭只脱离镜像：远端应用继续运行，需要时从选择器重新打开/聚焦（显式
            // 关闭远端窗口走选择器的「关闭应用」）——对齐 macOS v0.2.52 的语义分离
            send(RemoteWindowAction::Detach(data.window_id));
            LRESULT(0)
        }
        WM_NCDESTROY => {
            windows58::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(ptr));
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
