//! 全屏沉浸窗口（纯 Win32 `WS_POPUP` HWND + Raw Input + 低级系统键钩子 + 相对鼠标锁定）。

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};

use rc_appcore::perf_flags::PerfFlags;
use windows58::core::w;
use windows58::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows58::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, ScreenToClient, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows58::Win32::System::LibraryLoader::GetModuleHandleW;
use windows58::Win32::UI::HiDpi::GetDpiForWindow;
use windows58::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_ESCAPE, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT, VK_TAB,
};
use windows58::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, MOUSE_MOVE_ABSOLUTE,
    MOUSE_VIRTUAL_DESKTOP, RAWINPUT, RAWINPUTDEVICE, RAWINPUTDEVICE_FLAGS, RAWINPUTHEADER,
    RAWMOUSE, RID_INPUT, RIM_TYPEMOUSE,
};
use windows58::Win32::UI::WindowsAndMessaging::*;

/// 沉浸窗口抛给主 UI 线程的事件。
#[derive(Debug, Clone, Copy)]
pub(crate) enum ImmersiveEvent {
    PointerMove {
        x: f64,
        y: f64,
    },
    /// 相对鼠标模式原始增量，同时附带映射后的虚拟绝对坐标。
    RelativeMove {
        #[allow(dead_code)] // 保留给核心协议相对位移扩展
        dx: i32,
        #[allow(dead_code)]
        dy: i32,
        mapped_x: f64,
        mapped_y: f64,
    },
    PointerButton {
        x: f64,
        y: f64,
        button: u8,
        pressed: bool,
    },
    Wheel {
        delta: i32,
    },
    Key {
        vk: u16,
        pressed: bool,
    },
    ExitFullscreen,
    ToggleRelativeMouse(bool),
    FocusLost,
    Resized {
        width: u32,
        height: u32,
    },
}

struct ImmersiveContext {
    hwnd_raw: isize,
    imm_gen: u64,
    raw_input: bool,
    relative_mode: bool,
    virtual_cursor: (f64, f64),
    phys_size: (u32, u32),
    scale: f64,
    events: Vec<ImmersiveEvent>,
}

static NEXT_IMMERSIVE_GEN: AtomicU64 = AtomicU64::new(1);
static ACTIVE_HWND: AtomicIsize = AtomicIsize::new(0);
static ACTIVE_GEN: AtomicU64 = AtomicU64::new(0);
static ACTIVE_HOOK: AtomicIsize = AtomicIsize::new(0);
static RELATIVE_LOCK_ACTIVE: AtomicBool = AtomicBool::new(false);

thread_local! {
    static CTX: RefCell<Option<ImmersiveContext>> = const { RefCell::new(None) };
    static CLASS_REGISTERED: Cell<bool> = const { Cell::new(false) };
    static RELATIVE_CURSOR_HIDDEN: Cell<bool> = const { Cell::new(false) };
}

fn is_active_hwnd(hwnd: HWND) -> bool {
    let raw = hwnd.0 as isize;
    raw != 0 && ACTIVE_HWND.load(Ordering::SeqCst) == raw
}

/// 纯 Win32 顶层沉浸全屏窗口，绕过 XAML 合成层以启用 DirectFlip / Independent Flip。
///
/// 遵循 §5.4 两阶段退役：[`Self::stop_input_and_hide`] 按 `(hwnd, imm_gen)` 幂等停止输入/钩子/光标锁并隐藏，
/// 待渲染端释放最后一个 HWND 交换链引用后再由 [`Self::destroy_window`] 销毁 HWND；进程异常收尾时走
/// [`Self::abandon_without_destroy`] 避免向仍在使用的交换链强制销毁窗口。
pub(crate) struct ImmersiveWindow {
    hwnd: HWND,
    imm_gen: u64,
    target_gen: u64,
    phys_size: (u32, u32),
    logical_size: (f64, f64),
    input_stopped: bool,
    destroyed: bool,
}

impl ImmersiveWindow {
    /// 创建并铺满 `anchor` 所在显示器的沉浸全屏窗口（全局单例，上一扇未停用前拒绝重建）。
    pub(crate) fn open_on_monitor(
        anchor: windows::Win32::Foundation::HWND,
        target_gen: u64,
    ) -> Result<Self, String> {
        if ACTIVE_HWND.load(Ordering::SeqCst) != 0 {
            return Err("上一个沉浸全屏窗口尚未停用，拒绝并发创建".into());
        }
        let raw_input = PerfFlags::from_env().raw_input;
        let anchor_58 = HWND(anchor.0 as *mut core::ffi::c_void);
        let mon_rect = monitor_rect_for(anchor_58);
        let phys_w = (mon_rect.right - mon_rect.left).max(1) as u32;
        let phys_h = (mon_rect.bottom - mon_rect.top).max(1) as u32;
        let imm_gen = NEXT_IMMERSIVE_GEN.fetch_add(1, Ordering::Relaxed);

        unsafe {
            ensure_class_registered()?;
            let hinst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("RabbitControlImmersiveWindow"),
                w!("RabbitControl 全屏会话"),
                WS_POPUP | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                mon_rect.left,
                mon_rect.top,
                phys_w as i32,
                phys_h as i32,
                None,
                None,
                hinst,
                None,
            )
            .map_err(|e| format!("创建沉浸窗口失败：{e}"))?;

            let dpi = GetDpiForWindow(hwnd).max(96);
            let scale = f64::from(dpi) / 96.0;
            let logical = (f64::from(phys_w) / scale, f64::from(phys_h) / scale);

            CTX.with(|slot| {
                *slot.borrow_mut() = Some(ImmersiveContext {
                    hwnd_raw: hwnd.0 as isize,
                    imm_gen,
                    raw_input,
                    relative_mode: false,
                    virtual_cursor: (logical.0 * 0.5, logical.1 * 0.5),
                    phys_size: (phys_w, phys_h),
                    scale,
                    events: Vec::with_capacity(64),
                });
            });

            ACTIVE_GEN.store(imm_gen, Ordering::SeqCst);
            ACTIVE_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
            RELATIVE_LOCK_ACTIVE.store(false, Ordering::SeqCst);

            if raw_input {
                let rid = RAWINPUTDEVICE {
                    usUsagePage: 0x01,
                    usUsage: 0x02,
                    dwFlags: RAWINPUTDEVICE_FLAGS(0),
                    hwndTarget: hwnd,
                };
                if let Err(err) =
                    RegisterRawInputDevices(&[rid], std::mem::size_of::<RAWINPUTDEVICE>() as u32)
                {
                    tracing::warn!("[input] Raw Input 注册失败，降级普通指针消息：{err}");
                    CTX.with(|slot| {
                        if let Some(ctx) = slot.borrow_mut().as_mut() {
                            if ctx.imm_gen == imm_gen {
                                ctx.raw_input = false;
                            }
                        }
                    });
                }
            }

            if !crate::ui::no_activate() {
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
                install_keyboard_hook();
            } else {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }

            Ok(Self {
                hwnd,
                imm_gen,
                target_gen,
                phys_size: (phys_w, phys_h),
                logical_size: logical,
                input_stopped: false,
                destroyed: false,
            })
        }
    }

    /// 原生窗口句柄数值（供渲染目标绑定）。
    pub(crate) fn hwnd_raw(&self) -> usize {
        self.hwnd.0 as usize
    }

    /// 本次全屏对应的目标代次（用于核对渲染端 `is_hwnd_released` 确认）。
    pub(crate) fn target_gen(&self) -> u64 {
        self.target_gen
    }

    /// 当前窗口物理像素尺寸。
    pub(crate) fn physical_size(&self) -> (u32, u32) {
        self.phys_size
    }

    /// 当前窗口逻辑像素尺寸（供坐标归一化计算）。
    pub(crate) fn logical_size(&self) -> (f64, f64) {
        self.logical_size
    }

    /// 取出当前帧累积的所有输入与状态事件（仅当仍属于当前活跃代次时读取）。
    pub(crate) fn poll_events(&mut self) -> Vec<ImmersiveEvent> {
        if self.input_stopped {
            return Vec::new();
        }
        let expected_gen = self.imm_gen;
        let expected_hwnd = self.hwnd.0 as isize;
        CTX.with(|slot| {
            let mut borrow = slot.borrow_mut();
            let Some(ctx) = borrow
                .as_mut()
                .filter(|c| c.imm_gen == expected_gen && c.hwnd_raw == expected_hwnd)
            else {
                return Vec::new();
            };
            self.phys_size = ctx.phys_size;
            self.logical_size = (
                f64::from(ctx.phys_size.0) / ctx.scale,
                f64::from(ctx.phys_size.1) / ctx.scale,
            );
            std::mem::take(&mut ctx.events)
        })
    }

    /// 退役第 1 步（幂等、按 `(hwnd, imm_gen)` 校验）：解除相对鼠标锁与低级键盘钩子、清空本代事件上下文并隐藏窗口。
    pub(crate) fn stop_input_and_hide(&mut self) {
        if self.input_stopped {
            return;
        }
        self.input_stopped = true;
        let my_hwnd = self.hwnd.0 as isize;
        let my_gen = self.imm_gen;
        if ACTIVE_HWND.load(Ordering::SeqCst) == my_hwnd
            && ACTIVE_GEN.load(Ordering::SeqCst) == my_gen
        {
            release_relative_lock();
            uninstall_keyboard_hook();
            ACTIVE_HWND.store(0, Ordering::SeqCst);
            ACTIVE_GEN.store(0, Ordering::SeqCst);
            CTX.with(|slot| {
                let matches = slot
                    .borrow()
                    .as_ref()
                    .is_some_and(|c| c.imm_gen == my_gen && c.hwnd_raw == my_hwnd);
                if matches {
                    *slot.borrow_mut() = None;
                }
            });
        }
        if !self.destroyed {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    /// 退役第 2 步（渲染端已确认释放 HWND 交换链后调用）：执行幂等停止输入并销毁底层 HWND。
    pub(crate) fn destroy_window(mut self) {
        self.stop_input_and_hide();
        if !self.destroyed {
            self.destroyed = true;
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }

    /// 进程退出异常兜底（渲染端未确认释放且消息泵已结束/超时）：仅停输入与隐藏，不强制销毁仍被引用的 HWND（§5.4.3）。
    pub(crate) fn abandon_without_destroy(mut self) {
        self.stop_input_and_hide();
        self.destroyed = true;
    }
}

impl Drop for ImmersiveWindow {
    fn drop(&mut self) {
        self.stop_input_and_hide();
        if !self.destroyed {
            self.destroyed = true;
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

unsafe fn ensure_class_registered() -> Result<(), String> {
    if CLASS_REGISTERED.with(Cell::get) {
        return Ok(());
    }
    let hinst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_OWNDC,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinst.into(),
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        lpszClassName: w!("RabbitControlImmersiveWindow"),
        ..Default::default()
    };
    if RegisterClassExW(&wc) == 0 {
        let err = windows::core::Error::from_win32();
        if err.code().0 as u32 != 0x8007_0582 {
            return Err(format!("注册沉浸窗口类失败：{err}"));
        }
    }
    CLASS_REGISTERED.with(|c| c.set(true));
    Ok(())
}

fn monitor_rect_for(hwnd: HWND) -> RECT {
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(mon, &mut info).as_bool() {
            info.rcMonitor
        } else {
            RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }
        }
    }
}

fn install_keyboard_hook() {
    if ACTIVE_HOOK.load(Ordering::SeqCst) != 0 {
        return;
    }
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        if let Ok(hook) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hinst, 0) {
            if !hook.is_invalid() {
                ACTIVE_HOOK.store(hook.0 as isize, Ordering::SeqCst);
            }
        }
    }
}

fn uninstall_keyboard_hook() {
    let raw = ACTIVE_HOOK.swap(0, Ordering::SeqCst);
    if raw != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(raw as *mut core::ffi::c_void));
        }
    }
}

fn set_relative_lock(enable: bool, hwnd: HWND) {
    if enable {
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok() {
            let cx = (rect.left + rect.right) / 2;
            let cy = (rect.top + rect.bottom) / 2;
            let lock_rect = RECT {
                left: cx - 1,
                top: cy - 1,
                right: cx + 1,
                bottom: cy + 1,
            };
            let _ = unsafe { ClipCursor(Some(&lock_rect)) };
            if !RELATIVE_CURSOR_HIDDEN.with(Cell::get) {
                unsafe { ShowCursor(false) };
                RELATIVE_CURSOR_HIDDEN.with(|c| c.set(true));
            }
            RELATIVE_LOCK_ACTIVE.store(true, Ordering::SeqCst);
        }
    } else {
        release_relative_lock();
    }
}

fn release_relative_lock() {
    RELATIVE_LOCK_ACTIVE.store(false, Ordering::SeqCst);
    let _ = unsafe { ClipCursor(None) };
    if RELATIVE_CURSOR_HIDDEN.with(Cell::get) {
        unsafe { ShowCursor(true) };
        RELATIVE_CURSOR_HIDDEN.with(|c| c.set(false));
    }
}

unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }
    let active_hwnd = ACTIVE_HWND.load(Ordering::SeqCst);
    if active_hwnd == 0 || GetForegroundWindow().0 as isize != active_hwnd {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
    // 忽略本程序或辅助工具自身注入的按键，避免死循环。
    if (kb.flags.0 & LLKHF_INJECTED.0) != 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let pressed = (kb.flags.0 & LLKHF_UP.0) == 0;
    let vk = kb.vkCode as u16;
    let alt_down =
        (kb.flags.0 & LLKHF_ALTDOWN.0) != 0 || (GetAsyncKeyState(i32::from(VK_MENU.0)) < 0);
    let ctrl_down = GetAsyncKeyState(i32::from(VK_CONTROL.0)) < 0;
    let shift_down = GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0;

    // Ctrl+Alt+Shift+G 切换相对鼠标锁定。
    if pressed && ctrl_down && alt_down && shift_down && vk == 0x47 {
        let next = !RELATIVE_LOCK_ACTIVE.load(Ordering::SeqCst);
        set_relative_lock(next, HWND(active_hwnd as *mut core::ffi::c_void));
        CTX.with(|slot| {
            if let Some(ctx) = slot.borrow_mut().as_mut() {
                ctx.relative_mode = next;
                ctx.events.push(ImmersiveEvent::ToggleRelativeMouse(next));
            }
        });
        return LRESULT(1);
    }

    if pressed && vk == VK_ESCAPE.0 && !ctrl_down && !alt_down && !shift_down {
        if RELATIVE_LOCK_ACTIVE.load(Ordering::SeqCst) {
            set_relative_lock(false, HWND(active_hwnd as *mut core::ffi::c_void));
            CTX.with(|slot| {
                if let Some(ctx) = slot.borrow_mut().as_mut() {
                    ctx.relative_mode = false;
                    ctx.events.push(ImmersiveEvent::ToggleRelativeMouse(false));
                }
            });
            return LRESULT(1);
        }
        CTX.with(|slot| {
            if let Some(ctx) = slot.borrow_mut().as_mut() {
                ctx.events.push(ImmersiveEvent::ExitFullscreen);
            }
        });
        return LRESULT(1);
    }

    // 截获 Win、Alt+Tab、Alt+Esc 转发给远端桌面，防止被本机外壳切走。
    let intercept =
        vk == VK_LWIN.0 || vk == VK_RWIN.0 || (alt_down && (vk == VK_TAB.0 || vk == VK_ESCAPE.0));
    if intercept {
        CTX.with(|slot| {
            if let Some(ctx) = slot.borrow_mut().as_mut() {
                ctx.events.push(ImmersiveEvent::Key { vk, pressed });
            }
        });
        return LRESULT(1);
    }

    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CLOSE => {
            // 拦截 Alt+F4 / 任务栏关闭，经两阶段退役先释清 DXGI 交换链再销毁 HWND
            if is_active_hwnd(hwnd) {
                CTX.with(|slot| {
                    if let Some(ctx) = slot
                        .borrow_mut()
                        .as_mut()
                        .filter(|c| c.hwnd_raw == hwnd.0 as isize)
                    {
                        ctx.events.push(ImmersiveEvent::ExitFullscreen);
                    }
                });
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if !is_active_hwnd(hwnd) {
                return LRESULT(0);
            }
            let state = (wparam.0 & 0xFFFF) as u32;
            if state == WA_INACTIVE {
                release_relative_lock();
                uninstall_keyboard_hook();
                CTX.with(|slot| {
                    if let Some(ctx) = slot
                        .borrow_mut()
                        .as_mut()
                        .filter(|c| c.hwnd_raw == hwnd.0 as isize)
                    {
                        ctx.relative_mode = false;
                        ctx.events.push(ImmersiveEvent::FocusLost);
                    }
                });
            } else {
                install_keyboard_hook();
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            if !is_active_hwnd(hwnd) {
                return LRESULT(0);
            }
            let rect = monitor_rect_for(hwnd);
            let phys_w = (rect.right - rect.left).max(1) as u32;
            let phys_h = (rect.bottom - rect.top).max(1) as u32;
            let _ = SetWindowPos(
                hwnd,
                None,
                rect.left,
                rect.top,
                phys_w as i32,
                phys_h as i32,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let dpi = GetDpiForWindow(hwnd).max(96);
            let scale = f64::from(dpi) / 96.0;
            CTX.with(|slot| {
                if let Some(ctx) = slot
                    .borrow_mut()
                    .as_mut()
                    .filter(|c| c.hwnd_raw == hwnd.0 as isize)
                {
                    ctx.phys_size = (phys_w, phys_h);
                    ctx.scale = scale;
                    ctx.events.push(ImmersiveEvent::Resized {
                        width: phys_w,
                        height: phys_h,
                    });
                }
            });
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let hit = (lparam.0 as usize) & 0xFFFF;
            if is_active_hwnd(hwnd)
                && hit == 1
                && crate::ui::cursor::swallow(hwnd.0 as isize, msg, lparam.0)
            {
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_INPUT => {
            if is_active_hwnd(hwnd) {
                drain_raw_input(hwnd, lparam);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP
        | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_MOUSEWHEEL => {
            if is_active_hwnd(hwnd) {
                let raw_on = CTX.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .is_some_and(|c| c.hwnd_raw == hwnd.0 as isize && c.raw_input)
                });
                if !raw_on || matches!(msg, WM_MOUSEWHEEL) {
                    handle_fallback_mouse(hwnd, msg, wparam, lparam);
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            if is_active_hwnd(hwnd) {
                let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
                let vk = (wparam.0 & 0xFFFF) as u16;
                CTX.with(|slot| {
                    if let Some(ctx) = slot
                        .borrow_mut()
                        .as_mut()
                        .filter(|c| c.hwnd_raw == hwnd.0 as isize)
                    {
                        ctx.events.push(ImmersiveEvent::Key { vk, pressed });
                    }
                });
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // 仅当本窗口仍是当前活跃窗口时才清理钩子与锁，防止旧窗口延迟销毁误伤新窗口（R01）
            if is_active_hwnd(hwnd) {
                release_relative_lock();
                uninstall_keyboard_hook();
                ACTIVE_HWND.store(0, Ordering::SeqCst);
                ACTIVE_GEN.store(0, Ordering::SeqCst);
                CTX.with(|slot| {
                    if slot
                        .borrow()
                        .as_ref()
                        .is_some_and(|c| c.hwnd_raw == hwnd.0 as isize)
                    {
                        *slot.borrow_mut() = None;
                    }
                });
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn drain_raw_input(hwnd: HWND, lparam: LPARAM) {
    let hraw = HRAWINPUT(lparam.0 as *mut core::ffi::c_void);
    let header_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
    let mut size = 0u32;
    if GetRawInputData(hraw, RID_INPUT, None, &mut size, header_size) != 0 || size == 0 {
        return;
    }
    let mut buf = vec![0u8; size as usize];
    let read = GetRawInputData(
        hraw,
        RID_INPUT,
        Some(buf.as_mut_ptr().cast()),
        &mut size,
        header_size,
    );
    if read != u32::MAX && (read as usize) >= std::mem::size_of::<RAWINPUTHEADER>() {
        let raw = &*(buf.as_ptr() as *const RAWINPUT);
        if raw.header.dwType == RIM_TYPEMOUSE.0 {
            process_raw_mouse(hwnd, &raw.data.mouse);
        }
    }
}

unsafe fn process_raw_mouse(hwnd: HWND, mouse: &RAWMOUSE) {
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = ScreenToClient(hwnd, &mut pt);

    CTX.with(|slot| {
        let mut borrow = slot.borrow_mut();
        let Some(ctx) = borrow.as_mut() else {
            return;
        };
        let scale = ctx.scale.max(0.5);
        let (x, y) = if (mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0) != 0 {
            let virtual_desktop = (mouse.usFlags.0 & MOUSE_VIRTUAL_DESKTOP.0) != 0;
            let (sw, sh) = if virtual_desktop {
                (
                    GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
                )
            } else {
                (
                    GetSystemMetrics(SM_CXSCREEN).max(1),
                    GetSystemMetrics(SM_CYSCREEN).max(1),
                )
            };
            let px = f64::from(mouse.lLastX) / 65535.0 * f64::from(sw);
            let py = f64::from(mouse.lLastY) / 65535.0 * f64::from(sh);
            (px / scale, py / scale)
        } else {
            (f64::from(pt.x) / scale, f64::from(pt.y) / scale)
        };

        if ctx.relative_mode && (mouse.lLastX != 0 || mouse.lLastY != 0) {
            let logical_w = (f64::from(ctx.phys_size.0) / scale).max(1.0);
            let logical_h = (f64::from(ctx.phys_size.1) / scale).max(1.0);
            ctx.virtual_cursor.0 =
                (ctx.virtual_cursor.0 + f64::from(mouse.lLastX) / scale).clamp(0.0, logical_w);
            ctx.virtual_cursor.1 =
                (ctx.virtual_cursor.1 + f64::from(mouse.lLastY) / scale).clamp(0.0, logical_h);
            ctx.events.push(ImmersiveEvent::RelativeMove {
                dx: mouse.lLastX,
                dy: mouse.lLastY,
                mapped_x: ctx.virtual_cursor.0,
                mapped_y: ctx.virtual_cursor.1,
            });
        } else if mouse.lLastX != 0 || mouse.lLastY != 0 {
            ctx.virtual_cursor = (x, y);
            ctx.events.push(ImmersiveEvent::PointerMove { x, y });
        }

        let flags = u32::from(mouse.Anonymous.Anonymous.usButtonFlags);
        let btn_x = if ctx.relative_mode {
            ctx.virtual_cursor.0
        } else {
            x
        };
        let btn_y = if ctx.relative_mode {
            ctx.virtual_cursor.1
        } else {
            y
        };
        for (bit, button, pressed) in [
            (RI_MOUSE_LEFT_BUTTON_DOWN, 0u8, true),
            (RI_MOUSE_LEFT_BUTTON_UP, 0, false),
            (RI_MOUSE_RIGHT_BUTTON_DOWN, 1, true),
            (RI_MOUSE_RIGHT_BUTTON_UP, 1, false),
            (RI_MOUSE_MIDDLE_BUTTON_DOWN, 2, true),
            (RI_MOUSE_MIDDLE_BUTTON_UP, 2, false),
        ] {
            if (flags & bit) != 0 {
                ctx.events.push(ImmersiveEvent::PointerButton {
                    x: btn_x,
                    y: btn_y,
                    button,
                    pressed,
                });
            }
        }
        if (flags & RI_MOUSE_WHEEL) != 0 {
            let delta = i32::from(mouse.Anonymous.Anonymous.usButtonData as i16);
            if delta != 0 {
                ctx.events.push(ImmersiveEvent::Wheel { delta });
            }
        }
    });
}

unsafe fn handle_fallback_mouse(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) {
    let px = (lparam.0 & 0xFFFF) as i16;
    let py = ((lparam.0 >> 16) & 0xFFFF) as i16;
    let mut pt = POINT {
        x: i32::from(px),
        y: i32::from(py),
    };
    if msg == WM_MOUSEWHEEL {
        let _ = ScreenToClient(hwnd, &mut pt);
    }
    CTX.with(|slot| {
        let mut borrow = slot.borrow_mut();
        let Some(ctx) = borrow.as_mut() else {
            return;
        };
        let scale = ctx.scale.max(0.5);
        let x = f64::from(pt.x) / scale;
        let y = f64::from(pt.y) / scale;
        match msg {
            WM_MOUSEMOVE => ctx.events.push(ImmersiveEvent::PointerMove { x, y }),
            WM_LBUTTONDOWN => ctx.events.push(ImmersiveEvent::PointerButton {
                x,
                y,
                button: 0,
                pressed: true,
            }),
            WM_LBUTTONUP => ctx.events.push(ImmersiveEvent::PointerButton {
                x,
                y,
                button: 0,
                pressed: false,
            }),
            WM_RBUTTONDOWN => ctx.events.push(ImmersiveEvent::PointerButton {
                x,
                y,
                button: 1,
                pressed: true,
            }),
            WM_RBUTTONUP => ctx.events.push(ImmersiveEvent::PointerButton {
                x,
                y,
                button: 1,
                pressed: false,
            }),
            WM_MBUTTONDOWN => ctx.events.push(ImmersiveEvent::PointerButton {
                x,
                y,
                button: 2,
                pressed: true,
            }),
            WM_MBUTTONUP => ctx.events.push(ImmersiveEvent::PointerButton {
                x,
                y,
                button: 2,
                pressed: false,
            }),
            WM_MOUSEWHEEL => {
                let delta = i32::from(((wparam.0 >> 16) & 0xFFFF) as i16);
                if delta != 0 {
                    ctx.events.push(ImmersiveEvent::Wheel { delta });
                }
            }
            _ => {}
        }
    });
}
