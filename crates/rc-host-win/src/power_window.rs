//! 独立的远程重启 / 关机本地倒计时确认窗（对齐 [`crate::approval_window`]）。
//!
//! 当活跃未锁屏桌面收到同账号其他设备下发的远程重启/关机指令，且本机未关闭
//! 「活跃桌面弹出倒计时确认」时，由后台代理（而非主界面）在屏幕右下角弹出原生置顶小窗：
//! 展示发起方与动作类型、每秒刷新剩余倒计时、提供「取消」与「立即执行」按钮。
//!
//! 安全约定：键盘 `Esc` 或关闭窗口一律等同于「取消」；**不绑定 `Enter` 键**，
//! 防止用户正在其他应用打字敲回车时误触发立即关机或重启。

#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(unsafe_op_in_unsafe_fn)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;

use rc_client_core::platform::PowerActionKind;
use windows::core::{Error, Result, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
    FrameRect, InvalidateRect, SelectObject, SetBkMode, SetTextColor, CLEARTYPE_QUALITY,
    DEFAULT_CHARSET, DRAW_TEXT_FORMAT, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX,
    DT_SINGLELINE, DT_VCENTER, FW_NORMAL, FW_SEMIBOLD, HBRUSH, HDC, HFONT, HGDIOBJ, PAINTSTRUCT,
    TRANSPARENT,
};
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, FlashWindowEx, IsWindowVisible, LoadCursorW, PostMessageW,
    RegisterClassW, SetWindowPos, ShowWindow, SystemParametersInfoW, FLASHWINFO, FLASHW_ALL,
    FLASHW_TIMERNOFG, HWND_TOPMOST, IDC_ARROW, SPI_GETWORKAREA, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    SW_HIDE, SW_SHOWNA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WM_APP, WM_CLOSE, WM_KEYDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::win::{exe_instance, x_param, y_param};

/// `WM_MOUSELEAVE` 常量。
const WM_MOUSELEAVE: u32 = 0x02A3;

/// 电源确认结果消息（发往后台主窗口；实际 `(request_id, confirm_now)` 经 [`take_result`] 取出）。
pub const RESULT_MSG: u32 = WM_APP + 3;
/// 窗口类名。
const CLASS: &str = "RabbitControlPowerPromptWindow";

// 设计令牌（COLORREF 布局为 0x00BBGGRR）
const COLOR_CARD: u32 = 0xFF_FF_FF; // #FFFFFF
const COLOR_BORDER: u32 = 0xD7_CC_F2; // 柔和警示描边
const COLOR_TEXT: u32 = 0x31_1E_15; // #151E31
const COLOR_TEXT_SECONDARY: u32 = 0x78_62_51; // #516278
const COLOR_DANGER: u32 = 0x3A_3D_D9; // #D93D3A
const COLOR_DANGER_HOVER: u32 = 0x2F_32_BE; // #BE322F
const COLOR_TEXT_ON_DANGER: u32 = 0xFF_FF_FF; // #FFFFFF
const COLOR_SECONDARY_BORDER: u32 = 0xD9_C8_BB; // #BBC8D9
const COLOR_SECONDARY_HOVER: u32 = 0xFB_F8_F6; // #F6F8FB

const WIN_W: i32 = 388;
const WIN_H: i32 = 204;
const PAD: i32 = 20;
const BTN_W: i32 = 108;
const BTN_H: i32 = 34;
const BTN_GAP: i32 = 12;
const EDGE: i32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Button {
    Cancel,
    ConfirmNow,
}

/// 倒计时确认窗展示内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerPrompt {
    /// 远端电源请求 ID。
    pub request_id: String,
    /// 发起方可读名称。
    pub requester_label: String,
    /// 电源动作类型（重启或关机）。
    pub action: PowerActionKind,
    /// 当前剩余秒数。
    pub remaining_secs: u16,
}

struct UiState {
    prompt: Option<PowerPrompt>,
    hover: Option<Button>,
}

static UI: Mutex<UiState> = Mutex::new(UiState {
    prompt: None,
    hover: None,
});
static PENDING_RESULTS: Mutex<VecDeque<(String, bool)>> = Mutex::new(VecDeque::new());
static WINDOW: AtomicIsize = AtomicIsize::new(0);
static AGENT_WINDOW: AtomicIsize = AtomicIsize::new(0);
static CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);

struct FontCache {
    dpi: u32,
    title: isize,
    body: isize,
    button: isize,
}

static FONTS: Mutex<FontCache> = Mutex::new(FontCache {
    dpi: 0,
    title: 0,
    body: 0,
    button: 0,
});

/// 记下后台主窗口（按钮结果消息发往此处）。
pub fn set_agent_window(hwnd: HWND) {
    AGENT_WINDOW.store(hwnd.0 as isize, Ordering::SeqCst);
}

/// 取出一条待处理的电源确认结果 `(request_id, confirm_now)`。
pub fn take_result() -> Option<(String, bool)> {
    PENDING_RESULTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pop_front()
}

/// 弹出电源倒计时确认窗（须在界面线程调用）。
pub fn show(prompt: PowerPrompt) -> Result<()> {
    register_class()?;
    let hwnd = match current_window() {
        hwnd if hwnd.0.is_null() => create_window()?,
        hwnd => hwnd,
    };
    {
        let mut ui = UI.lock().unwrap_or_else(|e| e.into_inner());
        ui.prompt = Some(prompt);
        ui.hover = None;
    }
    layout(hwnd)?;
    let rounded: i32 = 2; // DWMWCP_ROUND
                          // SAFETY: `hwnd` 是本模块刚创建/复用的有效顶层窗口句柄，`rounded` 指向有效 `i32` 栈变量。
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &rounded as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        let _ = ShowWindow(hwnd, SW_SHOWNA);
        let _ = InvalidateRect(hwnd, None, false);
    }
    flash(hwnd);
    Ok(())
}

/// 更新正在展示的倒计时秒数（若 `request_id` 匹配则重绘）。
pub fn update_countdown(request_id: &str, remaining_secs: u16) {
    let updated = {
        let mut ui = UI.lock().unwrap_or_else(|e| e.into_inner());
        match ui.prompt.as_mut() {
            Some(prompt) if prompt.request_id == request_id => {
                prompt.remaining_secs = remaining_secs;
                true
            }
            _ => false,
        }
    };
    if updated {
        let hwnd = current_window();
        // SAFETY: `hwnd` 非空且由本模块界面线程持有，`IsWindowVisible`/`InvalidateRect` 无内存所有权转移。
        if !hwnd.0.is_null() && unsafe { IsWindowVisible(hwnd) }.as_bool() {
            // SAFETY: 同上，请求重绘当前可见窗口。
            unsafe {
                let _ = InvalidateRect(hwnd, None, false);
            }
        }
    }
}

/// 收起确认窗（可选按 `request_id` 精确匹配，传 `None` 时无条件收起）。
pub fn hide_matching(request_id: Option<&str>) {
    let should_hide = {
        let mut ui = UI.lock().unwrap_or_else(|e| e.into_inner());
        match (request_id, ui.prompt.as_ref()) {
            (None, _) => {
                ui.prompt = None;
                true
            }
            (Some(target), Some(p)) if p.request_id == target => {
                ui.prompt = None;
                true
            }
            _ => false,
        }
    };
    if should_hide {
        let hwnd = current_window();
        if !hwnd.0.is_null() {
            // SAFETY: `hwnd` 为本模块界面线程持有的有效窗口句柄。
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
    }
}

/// 无条件收起电源确认窗。
pub fn hide() {
    hide_matching(None);
}

fn register_class() -> Result<()> {
    if CLASS_REGISTERED.load(Ordering::SeqCst) {
        return Ok(());
    }
    let class_name = crate::win::wide(CLASS);
    // SAFETY: `IDC_ARROW` 为系统预定义标准光标常量。
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW)? };
    let wndclass = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: exe_instance(),
        hCursor: cursor,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    // SAFETY: `class_name` 缓冲在 `RegisterClassW` 返回前始终存活，`window_proc` 符合 Win32 ABI。
    if unsafe { RegisterClassW(&wndclass) } == 0 {
        return Err(Error::from_win32());
    }
    CLASS_REGISTERED.store(true, Ordering::SeqCst);
    Ok(())
}

fn create_window() -> Result<HWND> {
    let class_name = crate::win::wide(CLASS);
    // SAFETY: `class_name` 已在当前线程注册，所有参数有效。
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            exe_instance(),
            None,
        )?
    };
    WINDOW.store(hwnd.0 as isize, Ordering::SeqCst);
    Ok(hwnd)
}

fn current_window() -> HWND {
    HWND(WINDOW.load(Ordering::SeqCst) as *mut core::ffi::c_void)
}

fn flash(hwnd: HWND) {
    let info = FLASHWINFO {
        cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
        hwnd,
        dwFlags: FLASHW_ALL | FLASHW_TIMERNOFG,
        uCount: 3,
        dwTimeout: 0,
    };
    // SAFETY: `info.cbSize` 严格等于 `size_of::<FLASHWINFO>()`，`hwnd` 有效。
    unsafe {
        let _ = FlashWindowEx(&info);
    }
}

fn layout(hwnd: HWND) -> Result<()> {
    // SAFETY: `GetDpiForSystem` 无前置指针参数。
    let dpi = unsafe { GetDpiForSystem() };
    let width = scale(WIN_W, dpi);
    let height = scale(WIN_H, dpi);
    let mut work = RECT::default();
    // SAFETY: `work` 为有效可变 `RECT` 栈缓冲，符合 `SPI_GETWORKAREA` 契约。
    unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut RECT as *mut core::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )?;
    }
    let x = work.right - width - scale(EDGE, dpi);
    let y = work.bottom - height - scale(EDGE, dpi);
    // SAFETY: `hwnd` 为有效顶层窗口句柄。
    unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        )?;
    }
    Ok(())
}

fn scale(px: i32, dpi: u32) -> i32 {
    ((i64::from(px) * i64::from(dpi) + 48) / 96) as i32
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let hovered = hit_test(hwnd, x_param(lparam), y_param(lparam));
            let changed = {
                let mut ui = UI.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::replace(&mut ui.hover, hovered) != hovered
            };
            let mut track = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            // SAFETY: `track` 栈结构完整初始化，`hwnd` 有效。
            unsafe {
                let _ = TrackMouseEvent(&mut track);
            }
            if changed {
                // SAFETY: `hwnd` 有效。
                unsafe {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let had_hover = UI
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .hover
                .take()
                .is_some();
            if had_hover {
                // SAFETY: `hwnd` 有效。
                unsafe {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some(button) = hit_test(hwnd, x_param(lparam), y_param(lparam)) {
                submit(button);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let key = wparam.0 & 0xffff;
            // 安全约定：仅允许 Esc 取消，不响应 Enter 避免误触立即关机/重启。
            if key == VK_ESCAPE.0 as usize {
                submit(Button::Cancel);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            submit(Button::Cancel);
            LRESULT(0)
        }
        // SAFETY: 透传其余消息给 Win32 默认窗口过程。
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn hit_test(hwnd: HWND, x: i32, y: i32) -> Option<Button> {
    let (cancel, confirm) = button_rects(hwnd);
    if contains(confirm, x, y) {
        Some(Button::ConfirmNow)
    } else if contains(cancel, x, y) {
        Some(Button::Cancel)
    } else {
        None
    }
}

fn submit(button: Button) {
    let request_id = {
        let ui = UI.lock().unwrap_or_else(|e| e.into_inner());
        ui.prompt.as_ref().map(|p| p.request_id.clone())
    };
    let Some(request_id) = request_id else {
        return;
    };
    let confirm_now = button == Button::ConfirmNow;
    enqueue_result(request_id, confirm_now);
    let agent = HWND(AGENT_WINDOW.load(Ordering::SeqCst) as *mut core::ffi::c_void);
    if !agent.0.is_null() {
        // SAFETY: `agent` 为后台主线程创建并注册的有效消息窗口句柄。
        unsafe {
            let _ = PostMessageW(
                agent,
                RESULT_MSG,
                WPARAM(usize::from(confirm_now)),
                LPARAM(0),
            );
        }
    }
    hide();
}

fn enqueue_result(request_id: String, confirm_now: bool) {
    let mut queue = PENDING_RESULTS.lock().unwrap_or_else(|e| e.into_inner());
    if queue.len() >= 16 {
        queue.pop_front();
    }
    queue.push_back((request_id, confirm_now));
}

fn contains(rect: RECT, x: i32, y: i32) -> bool {
    x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
}

fn button_rects(hwnd: HWND) -> (RECT, RECT) {
    // SAFETY: `hwnd` 有效。
    layout_buttons(unsafe { GetDpiForWindow(hwnd) })
}

fn layout_buttons(dpi: u32) -> (RECT, RECT) {
    let (width, height) = (scale(WIN_W, dpi), scale(WIN_H, dpi));
    let (button_w, button_h) = (scale(BTN_W, dpi), scale(BTN_H, dpi));
    let (pad, gap) = (scale(PAD, dpi), scale(BTN_GAP, dpi));
    let confirm = RECT {
        left: width - pad - button_w,
        top: height - pad - button_h,
        right: width - pad,
        bottom: height - pad,
    };
    let cancel = RECT {
        left: confirm.left - gap - button_w,
        top: confirm.top,
        right: confirm.left - gap,
        bottom: confirm.bottom,
    };
    (cancel, confirm)
}

fn paint(hwnd: HWND) {
    let mut paint_struct = PAINTSTRUCT::default();
    // SAFETY: `BeginPaint` 与函数末尾 `EndPaint` 成对调用，`hwnd` 有效。
    let hdc = unsafe { BeginPaint(hwnd, &mut paint_struct) };
    // SAFETY: `hwnd` 有效。
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let (title, requester, detail, confirm_label, hover) = {
        let ui = UI.lock().unwrap_or_else(|e| e.into_inner());
        match ui.prompt.as_ref() {
            Some(p) => {
                let action_zh = match p.action {
                    PowerActionKind::Reboot => "重启",
                    PowerActionKind::Shutdown => "关机",
                };
                let title = format!("收到远程{action_zh}指令");
                let requester = format!("发起设备：{}", p.requester_label);
                let detail = format!(
                    "将在 {} 秒后自动{action_zh}，请及时保存未保存的工作",
                    p.remaining_secs
                );
                let confirm_label = format!("立即{action_zh}");
                (title, requester, detail, confirm_label, ui.hover)
            }
            None => (
                String::new(),
                String::new(),
                String::new(),
                "立即执行".to_string(),
                None,
            ),
        }
    };

    let client = RECT {
        left: 0,
        top: 0,
        right: scale(WIN_W, dpi),
        bottom: scale(WIN_H, dpi),
    };
    with_brush(COLOR_CARD, |brush| {
        // SAFETY: `hdc` 与 `brush` 在当前 `BeginPaint`..`EndPaint` 作用域内有效。
        unsafe {
            let _ = FillRect(hdc, &client, brush);
        }
    });
    with_brush(COLOR_BORDER, |brush| {
        // SAFETY: 同上。
        unsafe {
            let _ = FrameRect(hdc, &client, brush);
        }
    });

    let pad = scale(PAD, dpi);
    let (title_font, body_font, button_font) = fonts(dpi);
    text(
        hdc,
        &title,
        RECT {
            left: pad,
            top: scale(18, dpi),
            right: client.right - pad,
            bottom: scale(42, dpi),
        },
        title_font,
        COLOR_TEXT,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    text(
        hdc,
        &requester,
        RECT {
            left: pad,
            top: scale(50, dpi),
            right: client.right - pad,
            bottom: scale(74, dpi),
        },
        button_font,
        COLOR_TEXT,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    text(
        hdc,
        &detail,
        RECT {
            left: pad,
            top: scale(82, dpi),
            right: client.right - pad,
            bottom: scale(106, dpi),
        },
        body_font,
        COLOR_TEXT_SECONDARY,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
    );

    let (cancel_rect, confirm_rect) = button_rects(hwnd);
    let cancel_fill = if hover == Some(Button::Cancel) {
        COLOR_SECONDARY_HOVER
    } else {
        COLOR_CARD
    };
    paint_button(
        hdc,
        cancel_rect,
        "取消",
        cancel_fill,
        Some(COLOR_SECONDARY_BORDER),
        COLOR_TEXT,
        button_font,
    );
    let confirm_fill = if hover == Some(Button::ConfirmNow) {
        COLOR_DANGER_HOVER
    } else {
        COLOR_DANGER
    };
    paint_button(
        hdc,
        confirm_rect,
        &confirm_label,
        confirm_fill,
        None,
        COLOR_TEXT_ON_DANGER,
        button_font,
    );

    // SAFETY: 与 `BeginPaint` 成对结束绘制。
    unsafe {
        let _ = EndPaint(hwnd, &paint_struct);
    }
}

fn paint_button(
    hdc: HDC,
    rect: RECT,
    label: &str,
    fill: u32,
    border: Option<u32>,
    label_color: u32,
    font: HFONT,
) {
    with_brush(fill, |brush| {
        // SAFETY: `hdc` 与 `brush` 有效。
        unsafe {
            let _ = FillRect(hdc, &rect, brush);
        }
    });
    if let Some(border) = border {
        with_brush(border, |brush| {
            // SAFETY: `hdc` 与 `brush` 有效。
            unsafe {
                let _ = FrameRect(hdc, &rect, brush);
            }
        });
    }
    text(
        hdc,
        label,
        rect,
        font,
        label_color,
        DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
}

fn text(hdc: HDC, value: &str, mut rect: RECT, font: HFONT, color: u32, format: DRAW_TEXT_FORMAT) {
    let mut units: Vec<u16> = value.encode_utf16().collect();
    // SAFETY: `hdc` 与 `font` 有效，`units` 为连续 UTF-16 切片，调用完毕后恢复原字体对象。
    unsafe {
        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, COLORREF(color));
        let previous = SelectObject(hdc, HGDIOBJ(font.0));
        let _ = DrawTextW(hdc, &mut units, &mut rect, format);
        let _ = SelectObject(hdc, previous);
    }
}

fn with_brush<R>(color: u32, body: impl FnOnce(HBRUSH) -> R) -> R {
    // SAFETY: `CreateSolidBrush` 返回的新 GDI 画刷在闭包结束后立即 `DeleteObject` 释放。
    let brush = unsafe { CreateSolidBrush(COLORREF(color)) };
    let result = body(brush);
    // SAFETY: `brush` 由上方创建且未再选入任何 DC。
    unsafe {
        let _ = DeleteObject(HGDIOBJ(brush.0));
    }
    result
}

fn fonts(dpi: u32) -> (HFONT, HFONT, HFONT) {
    let mut cache = FONTS.lock().unwrap_or_else(|e| e.into_inner());
    if cache.dpi != dpi {
        for old in [cache.title, cache.body, cache.button] {
            if old != 0 {
                // SAFETY: `old` 是先前由 `make_font` 创建且不再选入 DC 的 `HFONT`。
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(old as *mut core::ffi::c_void));
                }
            }
        }
        cache.dpi = dpi;
        cache.title = make_font(16, FW_SEMIBOLD, dpi).0 as isize;
        cache.body = make_font(13, FW_NORMAL, dpi).0 as isize;
        cache.button = make_font(13, FW_SEMIBOLD, dpi).0 as isize;
    }
    (
        HFONT(cache.title as *mut core::ffi::c_void),
        HFONT(cache.body as *mut core::ffi::c_void),
        HFONT(cache.button as *mut core::ffi::c_void),
    )
}

fn make_font(size_px: i32, weight: windows::Win32::Graphics::Gdi::FONT_WEIGHT, dpi: u32) -> HFONT {
    let face = crate::win::wide("Microsoft YaHei UI");
    // SAFETY: `face` 为以 NUL 结尾的 UTF-16 字体名缓冲。
    unsafe {
        CreateFontW(
            -scale(size_px, dpi),
            0,
            0,
            0,
            weight.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            0,
            0,
            CLEARTYPE_QUALITY.0 as u32,
            0,
            PCWSTR(face.as_ptr()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_queue_roundtrips_fifo() {
        while take_result().is_some() {}
        enqueue_result("pwr-1".to_string(), false);
        enqueue_result("pwr-2".to_string(), true);
        assert_eq!(take_result(), Some(("pwr-1".to_string(), false)));
        assert_eq!(take_result(), Some(("pwr-2".to_string(), true)));
        assert_eq!(take_result(), None);
    }

    #[test]
    fn buttons_are_placed_bottom_right_without_overlap() {
        for dpi in [96u32, 120, 144, 192, 288] {
            let (cancel, confirm) = layout_buttons(dpi);
            assert!(cancel.right < confirm.left, "两颗按钮不能重叠");
            assert!(cancel.left >= 0);
            assert!(confirm.right <= scale(WIN_W, dpi));
            assert!(confirm.bottom <= scale(WIN_H, dpi));
            assert!(cancel.top > scale(106, dpi), "按钮不能压住说明文字");
        }
    }
}
