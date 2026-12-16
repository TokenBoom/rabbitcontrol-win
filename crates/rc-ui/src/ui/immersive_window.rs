//! 全屏沉浸窗口（纯 Win32 `WS_POPUP` HWND + Raw Input + 统一 FIFO 投递 + 相对鼠标锁定）。
//!
//! - 所有输入、失焦、释放按键与尺寸变更事件均直接按硬件到达顺序投递至主 UI `Events` FIFO 队列
//!   （`Event::Immersive { imm_gen, event }`），与 `shortcut_hook` 共享同一条全序通道，杜绝乱序与批尾延迟；
//! - 相对鼠标锁定态由 [`crate::ui::shortcut_hook`] 持有唯一原子真值源，低级键盘钩子统一由 `shortcut_hook` 托管；
//! - `SetCapture` / `ReleaseCapture` 与 `events.send(...)` 严格在释放 `CTX` 借用后执行，且先发触发事件再改捕获，
//!   全路径使用 `try_borrow_mut()`，杜绝重入 `WM_CAPTURECHANGED` 引发 `RefCell` 借用 panic 或 FIFO 乱序。

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};

use rc_appcore::perf_flags::PerfFlags;
use windows58::core::w;
use windows58::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows58::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, ScreenToClient, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows58::Win32::System::LibraryLoader::GetModuleHandleW;
use windows58::Win32::UI::HiDpi::GetDpiForWindow;
use windows58::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, GetKeyState, ReleaseCapture, SetCapture, VK_CAPITAL, VK_CONTROL, VK_ESCAPE, VK_F4,
    VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows58::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, MOUSE_MOVE_ABSOLUTE,
    MOUSE_VIRTUAL_DESKTOP, RAWINPUT, RAWINPUTDEVICE, RAWINPUTDEVICE_FLAGS, RAWINPUTHEADER,
    RAWMOUSE, RIDEV_REMOVE, RID_INPUT, RIM_TYPEMOUSE,
};
use windows58::Win32::UI::WindowsAndMessaging::*;

use crate::app::actions::{Event, Events};

/// 沉浸窗口抛给主 UI 线程的 FIFO 事件。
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
        scancode: u16,
        was_key_down: bool,
        pressed: bool,
        from_hook: bool,
    },
    ExitFullscreen,
    ToggleRelativeMouse(bool),
    FocusGained,
    FocusLost,
    /// `WM_CAPTURECHANGED` 专用：仅释放已按住的鼠标按键，绝不把光标瞬移到 `(0, 0)`，也不误释键盘。
    ReleaseButtons,
    Resized {
        width: u32,
        height: u32,
        scale: f64,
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
    buttons_down_mask: u8,
    events: Events,
}

static NEXT_IMMERSIVE_GEN: AtomicU64 = AtomicU64::new(1);
static ACTIVE_HWND: AtomicIsize = AtomicIsize::new(0);
static ACTIVE_GEN: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static CTX: RefCell<Option<ImmersiveContext>> = const { RefCell::new(None) };
    static CLASS_REGISTERED: Cell<bool> = const { Cell::new(false) };
    static RELATIVE_CURSOR_HIDDEN: Cell<bool> = const { Cell::new(false) };
}

fn is_active_hwnd(hwnd: HWND) -> bool {
    let raw = hwnd.0 as isize;
    raw != 0 && ACTIVE_HWND.load(Ordering::Acquire) == raw
}

fn send_event_for_hwnd(hwnd: HWND, event: ImmersiveEvent) {
    let raw = hwnd.0 as isize;
    let payload = CTX.with(|slot| {
        slot.try_borrow().ok().and_then(|g| {
            g.as_ref()
                .filter(|c| c.hwnd_raw == raw)
                .map(|c| (c.events.clone(), c.imm_gen))
        })
    });
    if let Some((events, imm_gen)) = payload {
        events.send(Event::Immersive { imm_gen, event });
    }
}

unsafe fn release_capture_if_owned(hwnd: HWND) {
    if GetCapture() == hwnd {
        let _ = ReleaseCapture();
    }
}

unsafe fn unregister_raw_input_mouse() {
    let rid = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x02,
        dwFlags: RIDEV_REMOVE,
        hwndTarget: HWND::default(),
    };
    let _ = RegisterRawInputDevices(&[rid], std::mem::size_of::<RAWINPUTDEVICE>() as u32);
}

/// 纯 Win32 顶层沉浸全屏窗口，绕过 XAML 合成层以启用 DirectFlip / Independent Flip。
///
/// 遵循 §5.4 两阶段退役：[`Self::stop_input_and_hide`] 按 `(hwnd, imm_gen)` 幂等停止输入/光标锁并隐藏，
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
        events: Events,
    ) -> Result<Self, String> {
        if ACTIVE_HWND.load(Ordering::Acquire) != 0 {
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
                if let Ok(mut guard) = slot.try_borrow_mut() {
                    *guard = Some(ImmersiveContext {
                        hwnd_raw: hwnd.0 as isize,
                        imm_gen,
                        raw_input,
                        relative_mode: false,
                        virtual_cursor: (logical.0 * 0.5, logical.1 * 0.5),
                        phys_size: (phys_w, phys_h),
                        scale,
                        buttons_down_mask: 0,
                        events,
                    });
                }
            });

            ACTIVE_GEN.store(imm_gen, Ordering::Release);
            ACTIVE_HWND.store(hwnd.0 as isize, Ordering::Release);
            crate::ui::shortcut_hook::set_relative_lock_active(false);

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
                        if let Ok(mut guard) = slot.try_borrow_mut() {
                            if let Some(ctx) = guard.as_mut() {
                                if ctx.imm_gen == imm_gen {
                                    ctx.raw_input = false;
                                }
                            }
                        }
                    });
                }
            }

            if !crate::ui::no_activate() {
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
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

    /// 原生窗口句柄数值（供渲染目标绑定与系统快捷键钩子登记）。
    pub(crate) fn hwnd_raw(&self) -> usize {
        self.hwnd.0 as usize
    }

    /// 本次沉浸全屏实例的单调代次（用于过滤退役/旧窗的过期 FIFO 事件）。
    pub(crate) fn imm_gen(&self) -> u64 {
        self.imm_gen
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

    /// 消费 `ImmersiveEvent::Resized` 后刷新本地物理/逻辑尺寸快照。
    pub(crate) fn update_geometry(&mut self, phys: (u32, u32), scale: f64) {
        let safe_scale = scale.max(0.5);
        self.phys_size = phys;
        self.logical_size = (
            f64::from(phys.0) / safe_scale,
            f64::from(phys.1) / safe_scale,
        );
    }

    /// 检查当前沉浸窗口是否仍处于前台且光标位于客户区内（供静止光标形态更新即时生效而不误伤副屏）。
    pub(crate) fn is_foreground_with_cursor_in_bounds(&self) -> bool {
        if self.input_stopped || self.destroyed {
            return false;
        }
        unsafe {
            if GetForegroundWindow() != self.hwnd {
                return false;
            }
            let mut pt = POINT::default();
            if GetCursorPos(&mut pt).is_err() || !ScreenToClient(self.hwnd, &mut pt).as_bool() {
                return false;
            }
            pt.x >= 0
                && pt.x < self.phys_size.0 as i32
                && pt.y >= 0
                && pt.y < self.phys_size.1 as i32
        }
    }

    /// 前台激活当前沉浸窗口（支持从最小化恢复，供 `focus_session_window` 在全屏态下聚焦，遵守 `no_activate()`）。
    pub(crate) fn bring_to_foreground(&self) {
        if self.input_stopped || self.destroyed {
            return;
        }
        unsafe {
            if crate::ui::no_activate() {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            } else {
                if IsIconic(self.hwnd).as_bool() {
                    let _ = ShowWindow(self.hwnd, SW_RESTORE);
                } else {
                    let _ = ShowWindow(self.hwnd, SW_SHOW);
                }
                let _ = SetForegroundWindow(self.hwnd);
            }
        }
    }

    /// 在主 UI 线程安全应用相对鼠标锁定开关（绝不在 `WH_KEYBOARD_LL` 内调 `ClipCursor`/`ShowCursor`），返回实际生效状态。
    ///
    /// 开启前同时校验 Raw Input 可用且本窗口仍为前台窗口，防止失焦后被旧 FIFO 锁死光标或在非 Raw Input 下冻住鼠标。
    pub(crate) fn apply_relative_lock(&self, enable: bool) -> bool {
        let my_hwnd = self.hwnd.0 as isize;
        let my_gen = self.imm_gen;
        let raw_input_ok = CTX.with(|slot| {
            slot.try_borrow()
                .ok()
                .and_then(|g| {
                    g.as_ref()
                        .filter(|c| c.imm_gen == my_gen && c.hwnd_raw == my_hwnd)
                        .map(|c| c.raw_input)
                })
                .unwrap_or(false)
        });
        let can_enable = enable
            && !self.input_stopped
            && !self.destroyed
            && raw_input_ok
            && unsafe { GetForegroundWindow() == self.hwnd };

        let actual = if can_enable {
            set_relative_lock(true, self.hwnd)
        } else {
            release_relative_lock();
            false
        };
        CTX.with(|slot| {
            if let Ok(mut guard) = slot.try_borrow_mut() {
                if let Some(ctx) = guard
                    .as_mut()
                    .filter(|c| c.imm_gen == my_gen && c.hwnd_raw == my_hwnd)
                {
                    ctx.relative_mode = actual;
                }
            }
        });
        actual
    }

    /// 本机锁屏（`WM_WTSSESSION_CHANGE(WTS_SESSION_LOCK)`）时显式清理沉浸窗口光标隐藏/相对锁/捕获/按键掩码，
    /// 防止安全桌面切换未下发 `WM_ACTIVATE(WA_INACTIVE)` 导致解锁后光标隐身或状态失步。
    pub(crate) fn reset_input_state_on_os_lock(&self) {
        release_relative_lock();
        let my_hwnd = self.hwnd.0 as isize;
        let my_gen = self.imm_gen;
        CTX.with(|slot| {
            if let Ok(mut guard) = slot.try_borrow_mut() {
                if let Some(ctx) = guard
                    .as_mut()
                    .filter(|c| c.imm_gen == my_gen && c.hwnd_raw == my_hwnd)
                {
                    ctx.relative_mode = false;
                    ctx.buttons_down_mask = 0;
                }
            }
        });
        unsafe {
            release_capture_if_owned(self.hwnd);
        }
    }

    /// 退役第 1 步（幂等、按 `(hwnd, imm_gen)` 校验）：解除相对鼠标锁、清除活跃标识与钩子目标、释放捕获并隐藏窗口。
    pub(crate) fn stop_input_and_hide(&mut self) {
        if self.input_stopped {
            return;
        }
        self.input_stopped = true;
        let my_hwnd = self.hwnd.0 as isize;
        let my_gen = self.imm_gen;
        if ACTIVE_HWND.load(Ordering::Acquire) == my_hwnd
            && ACTIVE_GEN.load(Ordering::Acquire) == my_gen
        {
            release_relative_lock();
            crate::ui::shortcut_hook::clear_immersive_target(my_hwnd);
            // 先清活跃句柄与上下文再释放捕获与注销 Raw Input，避免同步 WM_CAPTURECHANGED 投递无效事件。
            ACTIVE_HWND.store(0, Ordering::Release);
            ACTIVE_GEN.store(0, Ordering::Release);
            let had_raw_input = CTX.with(|slot| {
                if let Ok(mut guard) = slot.try_borrow_mut() {
                    if guard
                        .as_ref()
                        .is_some_and(|c| c.imm_gen == my_gen && c.hwnd_raw == my_hwnd)
                    {
                        let raw_on = guard.as_ref().is_some_and(|c| c.raw_input);
                        *guard = None;
                        return raw_on;
                    }
                }
                false
            });
            unsafe {
                if had_raw_input {
                    unregister_raw_input_mouse();
                }
                release_capture_if_owned(self.hwnd);
            }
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

fn set_relative_lock(enable: bool, hwnd: HWND) -> bool {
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
            if unsafe { ClipCursor(Some(&lock_rect)) }.is_ok() {
                if !RELATIVE_CURSOR_HIDDEN.with(Cell::get) {
                    unsafe { ShowCursor(false) };
                    RELATIVE_CURSOR_HIDDEN.with(|c| c.set(true));
                }
                crate::ui::shortcut_hook::set_relative_lock_active(true);
                return true;
            }
        }
        release_relative_lock();
        false
    } else {
        release_relative_lock();
        false
    }
}

fn release_relative_lock() {
    crate::ui::shortcut_hook::set_relative_lock_active(false);
    let _ = unsafe { ClipCursor(None) };
    if RELATIVE_CURSOR_HIDDEN.with(Cell::get) {
        unsafe { ShowCursor(true) };
        RELATIVE_CURSOR_HIDDEN.with(|c| c.set(false));
    }
}

unsafe fn handle_focus_loss(hwnd: HWND) {
    release_relative_lock();
    let raw = hwnd.0 as isize;
    let payload = CTX.with(|slot| {
        slot.try_borrow_mut().ok().and_then(|mut guard| {
            guard.as_mut().filter(|c| c.hwnd_raw == raw).map(|ctx| {
                ctx.relative_mode = false;
                ctx.buttons_down_mask = 0;
                (ctx.events.clone(), ctx.imm_gen)
            })
        })
    });
    // 清空 buttons_down_mask 后再释放捕获，避免同步 WM_CAPTURECHANGED 重复投递 ReleaseButtons。
    release_capture_if_owned(hwnd);
    crate::ui::shortcut_hook::clear_swallowed_remote_keys();
    if let Some((events, imm_gen)) = payload {
        events.send(Event::Immersive {
            imm_gen,
            event: ImmersiveEvent::FocusLost,
        });
    }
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
                send_event_for_hwnd(hwnd, ImmersiveEvent::ExitFullscreen);
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if is_active_hwnd(hwnd) {
                let state = (wparam.0 & 0xFFFF) as u32;
                let minimized = ((wparam.0 >> 16) & 0xFFFF) != 0;
                if state == WA_INACTIVE || minimized {
                    handle_focus_loss(hwnd);
                } else {
                    crate::ui::cursor::refresh_immersive();
                    send_event_for_hwnd(hwnd, ImmersiveEvent::FocusGained);
                }
            }
            // 必须交回 DefWindowProcW 让 Win32 在 WA_ACTIVE / WA_CLICKACTIVE 时为沉浸窗口调用 SetFocus，
            // 否则 WM_SETFOCUS 与全部普通 WM_KEYDOWN / WM_KEYUP 均无法送达本窗口。
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SETFOCUS => {
            if is_active_hwnd(hwnd) {
                crate::ui::cursor::refresh_immersive();
                send_event_for_hwnd(hwnd, ImmersiveEvent::FocusGained);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_KILLFOCUS | WM_CANCELMODE => {
            if is_active_hwnd(hwnd) {
                handle_focus_loss(hwnd);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CAPTURECHANGED => {
            if is_active_hwnd(hwnd) {
                let raw = hwnd.0 as isize;
                let payload = CTX.with(|slot| {
                    slot.try_borrow_mut().ok().and_then(|mut guard| {
                        guard.as_mut().filter(|c| c.hwnd_raw == raw).map(|ctx| {
                            let had_buttons = ctx.buttons_down_mask != 0;
                            ctx.buttons_down_mask = 0;
                            (ctx.events.clone(), ctx.imm_gen, had_buttons)
                        })
                    })
                });
                if let Some((events, imm_gen, had_buttons)) = payload {
                    if had_buttons {
                        events.send(Event::Immersive {
                            imm_gen,
                            event: ImmersiveEvent::ReleaseButtons,
                        });
                    }
                }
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
            let raw = hwnd.0 as isize;
            let payload = CTX.with(|slot| {
                slot.try_borrow_mut().ok().and_then(|mut guard| {
                    guard.as_mut().filter(|c| c.hwnd_raw == raw).map(|ctx| {
                        ctx.phys_size = (phys_w, phys_h);
                        ctx.scale = scale;
                        (ctx.events.clone(), ctx.imm_gen, ctx.relative_mode)
                    })
                })
            });
            if let Some((events, imm_gen, was_relative)) = payload {
                if was_relative && !set_relative_lock(true, hwnd) {
                    CTX.with(|slot| {
                        if let Ok(mut guard) = slot.try_borrow_mut() {
                            if let Some(ctx) = guard.as_mut().filter(|c| c.hwnd_raw == raw) {
                                ctx.relative_mode = false;
                            }
                        }
                    });
                }
                events.send(Event::Immersive {
                    imm_gen,
                    event: ImmersiveEvent::Resized {
                        width: phys_w,
                        height: phys_h,
                        scale,
                    },
                });
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            if is_active_hwnd(hwnd) && crate::ui::cursor::on_immersive_set_cursor(lparam.0) {
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_INPUT => {
            // Raw Input (dwFlags=0) 在同进程任意窗口（如主窗口/单应用窗）位于前台时也会送达本 HWND；
            // 仅当沉浸窗口自身为前台窗口时才消费，防止误转发并抢占 SetCapture。
            if is_active_hwnd(hwnd) && GetForegroundWindow() == hwnd {
                drain_raw_input(hwnd, lparam);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP
        | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_MOUSEWHEEL => {
            if is_active_hwnd(hwnd) {
                let raw = hwnd.0 as isize;
                let raw_on = CTX.with(|slot| {
                    slot.try_borrow()
                        .ok()
                        .and_then(|g| g.as_ref().map(|c| c.hwnd_raw == raw && c.raw_input))
                        .unwrap_or(false)
                });
                if !raw_on || matches!(msg, WM_MOUSEWHEEL) {
                    handle_fallback_mouse(hwnd, msg, wparam, lparam);
                }
            }
            LRESULT(0)
        }
        WM_SYSCHAR => {
            // TranslateMessage 在派发 WM_SYSKEYDOWN 前生成 WM_SYSCHAR；无菜单栏的 WS_POPUP 交给
            // DefWindowProcW 会对每次 Alt+<键> 触发 MessageBeep 错误提示音，在此静默吞掉。
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            if is_active_hwnd(hwnd) {
                let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
                let vk = (wparam.0 & 0xFFFF) as u16;
                let raw_scan = ((lparam.0 >> 16) & 0xFF) as u16;
                let is_extended = ((lparam.0 >> 24) & 1) != 0;
                let alt_down = ((lparam.0 >> 29) & 1) != 0;
                let was_key_down = ((lparam.0 >> 30) & 1) != 0;

                // 例外放行的纯本地 Alt+F4（不误拦 Ctrl+Alt+F4 / Shift+Alt+F4）：
                // 交回 DefWindowProcW 触发 WM_CLOSE，经两阶段退役安全退出沉浸全屏。
                if msg == WM_SYSKEYDOWN
                    && vk == VK_F4.0
                    && alt_down
                    && crate::app::held_input::is_alt_f4_local_by_policy()
                {
                    let ctrl_down = (GetKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0;
                    let shift_down = (GetKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0;
                    if !ctrl_down && !shift_down {
                        return DefWindowProcW(hwnd, msg, wparam, lparam);
                    }
                }

                // 兜底：若低级快捷键钩子未安装（如安装失败或 --no-activate 调试），裸 Esc 仍可解除相对锁或退出沉浸全屏。
                if pressed
                    && !was_key_down
                    && vk == VK_ESCAPE.0
                    && !crate::ui::shortcut_hook::is_installed()
                {
                    let ctrl = (GetKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0;
                    let shift = (GetKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0;
                    let alt = alt_down || (GetKeyState(i32::from(VK_MENU.0)) as u16 & 0x8000) != 0;
                    let win = (GetKeyState(i32::from(VK_LWIN.0)) as u16 & 0x8000) != 0
                        || (GetKeyState(i32::from(VK_RWIN.0)) as u16 & 0x8000) != 0;
                    if !ctrl && !shift && !alt && !win {
                        let rel = CTX.with(|slot| {
                            slot.try_borrow()
                                .ok()
                                .and_then(|g| {
                                    g.as_ref()
                                        .filter(|c| c.hwnd_raw == hwnd.0 as isize)
                                        .map(|c| c.relative_mode)
                                })
                                .unwrap_or(false)
                        });
                        send_event_for_hwnd(
                            hwnd,
                            if rel {
                                ImmersiveEvent::ToggleRelativeMouse(false)
                            } else {
                                ImmersiveEvent::ExitFullscreen
                            },
                        );
                        return LRESULT(0);
                    }
                }

                // CapsLock 边沿翻转脉冲协议：过滤长按自动重复 KeyDown。
                if pressed && was_key_down && vk == VK_CAPITAL.0 {
                    return LRESULT(0);
                }

                let scancode =
                    crate::app::held_input::normalize_win_scancode(vk, raw_scan, is_extended);
                send_event_for_hwnd(
                    hwnd,
                    ImmersiveEvent::Key {
                        vk,
                        scancode,
                        was_key_down,
                        pressed,
                        from_hook: false,
                    },
                );
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // 仅当本窗口仍是当前活跃窗口时才清理锁与目标，防止旧窗口延迟销毁误伤新窗口（R01）
            if is_active_hwnd(hwnd) {
                release_relative_lock();
                crate::ui::shortcut_hook::clear_immersive_target(hwnd.0 as isize);
                ACTIVE_HWND.store(0, Ordering::Release);
                ACTIVE_GEN.store(0, Ordering::Release);
                let had_raw_input = CTX.with(|slot| {
                    if let Ok(mut guard) = slot.try_borrow_mut() {
                        if guard
                            .as_ref()
                            .is_some_and(|c| c.hwnd_raw == hwnd.0 as isize)
                        {
                            let raw_on = guard.as_ref().is_some_and(|c| c.raw_input);
                            *guard = None;
                            return raw_on;
                        }
                    }
                    false
                });
                if had_raw_input {
                    unregister_raw_input_mouse();
                }
                release_capture_if_owned(hwnd);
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
    let raw_hwnd = hwnd.0 as isize;
    let is_absolute = (mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0) != 0;

    // 所有 Win32 坐标换算放在 CTX 借用之外；绝对坐标设备（触控/数位板/虚拟机指针）
    // 叠加虚拟桌面原点并转换为本沉浸窗口客户区坐标，确保多屏与负偏移显示器准确命中。
    let mut client_pt = POINT::default();
    if is_absolute {
        let virtual_desktop = (mouse.usFlags.0 & MOUSE_VIRTUAL_DESKTOP.0) != 0;
        let (ox, oy, sw, sh) = if virtual_desktop {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
                GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
            )
        } else {
            (
                0,
                0,
                GetSystemMetrics(SM_CXSCREEN).max(1),
                GetSystemMetrics(SM_CYSCREEN).max(1),
            )
        };
        let max_x = f64::from((sw - 1).max(0));
        let max_y = f64::from((sh - 1).max(0));
        client_pt.x = ox + (f64::from(mouse.lLastX) / 65535.0 * max_x).round() as i32;
        client_pt.y = oy + (f64::from(mouse.lLastY) / 65535.0 * max_y).round() as i32;
        let _ = ScreenToClient(hwnd, &mut client_pt);
    } else {
        let _ = GetCursorPos(&mut client_pt);
        let _ = ScreenToClient(hwnd, &mut client_pt);
    }

    let mut out_events: Vec<ImmersiveEvent> = Vec::with_capacity(4);
    let mut capture_action: Option<bool> = None;

    let sender_pair = CTX.with(|slot| {
        let Ok(mut borrow) = slot.try_borrow_mut() else {
            return None;
        };
        let ctx = borrow.as_mut().filter(|c| c.hwnd_raw == raw_hwnd)?;
        let in_bounds = client_pt.x >= 0
            && client_pt.x < ctx.phys_size.0 as i32
            && client_pt.y >= 0
            && client_pt.y < ctx.phys_size.1 as i32;

        // 多显示器非相对模式下，光标落在其他显示器且当前没有按住拖曳时直接忽略：
        // 绝不劫持副屏点击（禁止 SetCapture）也不把远端光标拖到边缘。
        if !ctx.relative_mode && !in_bounds && ctx.buttons_down_mask == 0 {
            return None;
        }

        let scale = ctx.scale.max(0.5);
        let x = f64::from(client_pt.x) / scale;
        let y = f64::from(client_pt.y) / scale;

        if ctx.relative_mode && !is_absolute && (mouse.lLastX != 0 || mouse.lLastY != 0) {
            let logical_w = (f64::from(ctx.phys_size.0) / scale).max(1.0);
            let logical_h = (f64::from(ctx.phys_size.1) / scale).max(1.0);
            ctx.virtual_cursor.0 =
                (ctx.virtual_cursor.0 + f64::from(mouse.lLastX) / scale).clamp(0.0, logical_w);
            ctx.virtual_cursor.1 =
                (ctx.virtual_cursor.1 + f64::from(mouse.lLastY) / scale).clamp(0.0, logical_h);
            out_events.push(ImmersiveEvent::RelativeMove {
                dx: mouse.lLastX,
                dy: mouse.lLastY,
                mapped_x: ctx.virtual_cursor.0,
                mapped_y: ctx.virtual_cursor.1,
            });
        } else if is_absolute || mouse.lLastX != 0 || mouse.lLastY != 0 {
            ctx.virtual_cursor = (x, y);
            out_events.push(ImmersiveEvent::PointerMove { x, y });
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
        let prev_mask = ctx.buttons_down_mask;
        for (bit, button, pressed) in [
            (RI_MOUSE_LEFT_BUTTON_DOWN, 0u8, true),
            (RI_MOUSE_LEFT_BUTTON_UP, 0, false),
            (RI_MOUSE_RIGHT_BUTTON_DOWN, 1, true),
            (RI_MOUSE_RIGHT_BUTTON_UP, 1, false),
            (RI_MOUSE_MIDDLE_BUTTON_DOWN, 2, true),
            (RI_MOUSE_MIDDLE_BUTTON_UP, 2, false),
        ] {
            if (flags & bit) != 0 {
                // 窗外仅允许结束已按住拖曳的松键，绝不在窗外开启新按下或抢占捕获。
                if pressed && !ctx.relative_mode && !in_bounds {
                    continue;
                }
                let mask_bit = 1u8 << button;
                if pressed {
                    ctx.buttons_down_mask |= mask_bit;
                } else {
                    ctx.buttons_down_mask &= !mask_bit;
                }
                out_events.push(ImmersiveEvent::PointerButton {
                    x: btn_x,
                    y: btn_y,
                    button,
                    pressed,
                });
            }
        }
        if prev_mask == 0 && ctx.buttons_down_mask != 0 {
            capture_action = Some(true);
        } else if prev_mask != 0 && ctx.buttons_down_mask == 0 {
            capture_action = Some(false);
        }
        // 注：滚轮统一由 WM_MOUSEWHEEL 处理（原生支持 Precision Touchpad 平滑滚动，且避免与 RI_MOUSE_WHEEL 双倍滚轮）。
        Some((ctx.events.clone(), ctx.imm_gen))
    });

    // 先将本次触发事件压入 FIFO，再在 CTX 借用外执行 SetCapture / ReleaseCapture，
    // 确保同步触发的 WM_CAPTURECHANGED 绝不会排在本次 PointerButton 之前。
    if let Some((events, imm_gen)) = sender_pair {
        for event in out_events {
            events.send(Event::Immersive { imm_gen, event });
        }
    }
    match capture_action {
        Some(true) => {
            let _ = SetCapture(hwnd);
        }
        Some(false) => {
            release_capture_if_owned(hwnd);
        }
        None => {}
    }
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
    let raw_hwnd = hwnd.0 as isize;
    let mut out_event: Option<ImmersiveEvent> = None;
    let mut capture_action: Option<bool> = None;

    let sender_pair = CTX.with(|slot| {
        let Ok(mut borrow) = slot.try_borrow_mut() else {
            return None;
        };
        let ctx = borrow.as_mut().filter(|c| c.hwnd_raw == raw_hwnd)?;
        let scale = ctx.scale.max(0.5);
        let x = f64::from(pt.x) / scale;
        let y = f64::from(pt.y) / scale;
        let prev_mask = ctx.buttons_down_mask;
        match msg {
            WM_MOUSEMOVE => {
                ctx.virtual_cursor = (x, y);
                out_event = Some(ImmersiveEvent::PointerMove { x, y });
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                let button = match msg {
                    WM_LBUTTONDOWN => 0u8,
                    WM_RBUTTONDOWN => 1,
                    _ => 2,
                };
                ctx.buttons_down_mask |= 1u8 << button;
                out_event = Some(ImmersiveEvent::PointerButton {
                    x,
                    y,
                    button,
                    pressed: true,
                });
            }
            WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
                let button = match msg {
                    WM_LBUTTONUP => 0u8,
                    WM_RBUTTONUP => 1,
                    _ => 2,
                };
                ctx.buttons_down_mask &= !(1u8 << button);
                out_event = Some(ImmersiveEvent::PointerButton {
                    x,
                    y,
                    button,
                    pressed: false,
                });
            }
            WM_MOUSEWHEEL => {
                let delta = i32::from(((wparam.0 >> 16) & 0xFFFF) as i16);
                if delta != 0 {
                    out_event = Some(ImmersiveEvent::Wheel { delta });
                }
            }
            _ => {}
        }
        if prev_mask == 0 && ctx.buttons_down_mask != 0 {
            capture_action = Some(true);
        } else if prev_mask != 0 && ctx.buttons_down_mask == 0 {
            capture_action = Some(false);
        }
        Some((ctx.events.clone(), ctx.imm_gen))
    });

    if let (Some((events, imm_gen)), Some(event)) = (sender_pair, out_event) {
        events.send(Event::Immersive { imm_gen, event });
    }
    match capture_action {
        Some(true) => {
            let _ = SetCapture(hwnd);
        }
        Some(false) => {
            release_capture_if_owned(hwnd);
        }
        None => {}
    }
}
