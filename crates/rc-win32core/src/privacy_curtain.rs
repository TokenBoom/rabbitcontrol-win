//! Windows 物理防窥隐私幕布（遮挡本地物理显示器但对 DXGI / WGC 屏幕采集排除）。
//!
//! 实现原理：在独立 UI 消息线程上创建一个跨越虚拟桌面的顶层无激活遮罩窗，
//! 并通过 `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` 让桌面合成器
//! 从抓屏输出中自动剔除该窗口。若系统版本不支持捕获排除，立即销毁并返回错误，
//! 避免控制端画面被意外涂黑。
//!
//! 安全性：`unsafe` 仅限 Win32 窗口、消息泵与 GDI 绘制调用点，所有跨线程状态
//! 通过原子变量与受保护的绘制载荷传递，像素缓冲区仅按自身宽高范围绘制。

#![allow(unsafe_code)]

use std::sync::{mpsc, Mutex, OnceLock};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
    InvalidateRect, SelectObject, SetBkMode, SetStretchBltMode, SetTextColor, StretchDIBits,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH,
    DIB_RGB_COLORS, DT_CENTER, DT_VCENTER, DT_WORDBREAK, FF_DONTCARE, FW_SEMIBOLD, HALFTONE,
    OUT_DEFAULT_PRECIS, PAINTSTRUCT, PROOF_QUALITY, SRCCOPY, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, IsWindow, PostMessageW, RegisterClassW, SetLayeredWindowAttributes,
    SetWindowDisplayAffinity, SetWindowPos, TranslateMessage, CS_HREDRAW, CS_VREDRAW, HWND_TOPMOST,
    LWA_ALPHA, MSG, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_CLOSE, WM_DESTROY,
    WM_ERASEBKGND, WM_PAINT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const CURTAIN_CLASS: &str = "RabbitControlPrivacyCurtainWindow";
const WM_CURTAIN_SYNC: u32 = WM_APP + 0x31;

#[derive(Clone, PartialEq, Eq)]
struct CurtainVisual {
    active: bool,
    mode: String,
    preset: String,
    custom_pbgra: Option<(u32, u32, Vec<u8>)>,
}

impl Default for CurtainVisual {
    fn default() -> Self {
        Self {
            active: false,
            mode: "off".to_string(),
            preset: "default_dark".to_string(),
            custom_pbgra: None,
        }
    }
}

struct CurtainController {
    hwnd_raw: isize,
}

static VISUAL_STATE: OnceLock<Mutex<CurtainVisual>> = OnceLock::new();
static CONTROLLER: OnceLock<Mutex<Option<CurtainController>>> = OnceLock::new();

fn visual_store() -> &'static Mutex<CurtainVisual> {
    VISUAL_STATE.get_or_init(|| Mutex::new(CurtainVisual::default()))
}

fn controller_store() -> &'static Mutex<Option<CurtainController>> {
    CONTROLLER.get_or_init(|| Mutex::new(None))
}

/// 根据预设 ID 解析防窥背景 RGB (`(r, g, b)`) 与中文提示文案。
pub fn preset_appearance(mode: &str, preset: &str) -> ((u8, u8, u8), &'static str) {
    if mode == "black" {
        return ((0, 0, 0), "");
    }
    match preset {
        "guard" => (
            (0x1F, 0x29, 0x37),
            "RabbitControl 隐私保护中\n当前桌面由授权管理员远程操作",
        ),
        "work" => (
            (0x1B, 0x43, 0x32),
            "系统维护进行中\n请稍候，完成后将自动恢复显示",
        ),
        "terminal" => (
            (0x31, 0x1B, 0x58),
            "后台终端与文件运维中\n物理屏幕内容已开启防窥隐藏",
        ),
        "focus" => (
            (0x2B, 0x30, 0x3A),
            "专注办公防窥模式已开启\n仅远程控制端可见当前桌面内容",
        ),
        "bluescreen" => (
            (0x0B, 0x0D, 0x11),
            "设备正在安全升级或运维\n物理屏幕内容已被远程保护遮罩覆盖",
        ),
        _ => (
            (0x1D, 0x35, 0x57),
            "RabbitControl 防窥屏保已开启\n远程桌面控制中，物理屏幕内容已隐藏",
        ),
    }
}

/// 开启或更新物理防窥隐私幕布（`mode`: `"off"` | `"privacy"` | `"black"`）。
pub fn set_privacy_curtain(
    mode: &str,
    preset: &str,
    custom_image_bytes: Option<&[u8]>,
) -> Result<(), String> {
    let normalized = mode.trim();
    if normalized == "off" || normalized.is_empty() {
        clear_privacy_curtain();
        return Ok(());
    }
    if crate::power::is_secure_desktop_or_locked() {
        return Err("当前处于锁屏或 UAC 安全桌面，防窥隐私幕布暂不可开启".to_string());
    }
    let decoded = if normalized == "privacy" && preset == "custom" {
        custom_image_bytes.and_then(crate::image::decode_image_to_pbgra)
    } else {
        None
    };

    {
        let mut visual = visual_store().lock().unwrap_or_else(|e| e.into_inner());
        visual.active = true;
        visual.mode = normalized.to_string();
        visual.preset = preset.to_string();
        visual.custom_pbgra = decoded;
    }

    let hwnd_raw = ensure_curtain_window()?;
    unsafe {
        let _ = PostMessageW(
            HWND(hwnd_raw as *mut core::ffi::c_void),
            WM_CURTAIN_SYNC,
            WPARAM(1),
            LPARAM(0),
        );
    }
    Ok(())
}

fn lifecycle_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// 关闭并销毁被控端全部物理防窥隐私幕布（幂等）。
pub fn clear_privacy_curtain() {
    let _lifecycle = lifecycle_lock().lock().unwrap_or_else(|e| e.into_inner());
    {
        let mut visual = visual_store().lock().unwrap_or_else(|e| e.into_inner());
        *visual = CurtainVisual::default();
    }
    let existing = {
        controller_store()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    };
    if let Some(ctrl) = existing {
        unsafe {
            let _ = PostMessageW(
                HWND(ctrl.hwnd_raw as *mut core::ffi::c_void),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

fn ensure_curtain_window() -> Result<isize, String> {
    // 锁顺序严格单向：lifecycle_lock -> controller_store；WM_DESTROY 仅触碰 controller_store，
    // 创建线程等待 ready 期间不持有 controller_store，彻底杜绝初始化失败 DestroyWindow 的 AB-BA 死锁。
    let _lifecycle = lifecycle_lock().lock().unwrap_or_else(|e| e.into_inner());
    {
        let mut slot = controller_store().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ctrl) = slot.as_ref() {
            let hwnd = HWND(ctrl.hwnd_raw as *mut core::ffi::c_void);
            if unsafe { IsWindow(hwnd).as_bool() } {
                return Ok(ctrl.hwnd_raw);
            }
            // 既有窗口已意外销毁时清空陈旧句柄并重建，避免后续配置投递失效
            *slot = None;
        }
    }
    let (tx, rx) = mpsc::channel::<Result<isize, String>>();
    std::thread::Builder::new()
        .name("rc-privacy-curtain".to_string())
        .spawn(move || run_curtain_thread(tx))
        .map_err(|e| format!("启动隐私幕布线程失败：{e}"))?;

    let hwnd_raw = rx
        .recv()
        .map_err(|_| "隐私幕布窗口初始化意外中断".to_string())??;
    let mut slot = controller_store().lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some(CurtainController { hwnd_raw });
    Ok(hwnd_raw)
}

fn run_curtain_thread(ready: mpsc::Sender<Result<isize, String>>) {
    let class_w: Vec<u16> = CURTAIN_CLASS
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let hinstance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(curtain_wndproc),
        hInstance: hinstance.into(),
        lpszClassName: PCWSTR(class_w.as_ptr()),
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let (vx, vy, vw, vh) = virtual_screen_bounds();
    let title_w: Vec<u16> = "RabbitControl 防窥保护"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let hwnd = match unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            PCWSTR(class_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WS_POPUP,
            vx,
            vy,
            vw,
            vh,
            None,
            None,
            hinstance,
            None,
        )
    } {
        Ok(hwnd) if !hwnd.0.is_null() => hwnd,
        Ok(_) => {
            let _ = ready.send(Err("创建防窥隐私幕布窗口返回空句柄".to_string()));
            return;
        }
        Err(err) => {
            let _ = ready.send(Err(format!("创建防窥隐私幕布窗口失败：{err}")));
            return;
        }
    };

    // WS_EX_LAYERED 窗口初始 alpha 为 0（完全透明），必须立即设定为不透明 255 遮挡物理屏
    if unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) }.is_err() {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        let _ = ready.send(Err("设置防窥隐私幕布不透明度失败".to_string()));
        return;
    }

    // 关键门控：仅当 DWM 确认从抓屏中剔除该遮罩窗时才允许展示，绝不遮黑远程画面
    if unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) }.is_err() {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        let _ = ready.send(Err(
            "当前 Windows 版本或会话不支持采集排除（需 Windows 10 2004 及以上桌面会话）"
                .to_string(),
        ));
        return;
    }

    unsafe {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            vx,
            vy,
            vw,
            vh,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
    let _ = ready.send(Ok(hwnd.0 as isize));

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn virtual_screen_bounds() -> (i32, i32, i32, i32) {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(640);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(480);
        (x, y, w, h)
    }
}

unsafe extern "system" fn curtain_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_CURTAIN_SYNC => {
            let (vx, vy, vw, vh) = virtual_screen_bounds();
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                vx,
                vy,
                vw,
                vh,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = InvalidateRect(hwnd, None, true);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !hdc.is_invalid() {
                let visual = visual_store()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                let ((r, g, b), text) = preset_appearance(&visual.mode, &visual.preset);
                let color = COLORREF(u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16));
                let brush = CreateSolidBrush(color);
                if !brush.is_invalid() {
                    let _ = FillRect(hdc, &ps.rcPaint, brush);
                    let _ = DeleteObject(brush);
                }
                let width = ps.rcPaint.right - ps.rcPaint.left;
                let height = ps.rcPaint.bottom - ps.rcPaint.top;
                if visual.mode == "privacy" {
                    if let Some((img_w, img_h, pbgra)) = visual.custom_pbgra.as_ref() {
                        if *img_w > 0 && *img_h > 0 && width > 0 && height > 0 {
                            let bmi = BITMAPINFO {
                                bmiHeader: BITMAPINFOHEADER {
                                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                                    biWidth: *img_w as i32,
                                    // 负高度表示自顶向下的光栅顺序
                                    biHeight: -(*img_h as i32),
                                    biPlanes: 1,
                                    biBitCount: 32,
                                    biCompression: BI_RGB.0,
                                    ..Default::default()
                                },
                                ..Default::default()
                            };
                            let _ = SetStretchBltMode(hdc, HALFTONE);
                            let _ = StretchDIBits(
                                hdc,
                                ps.rcPaint.left,
                                ps.rcPaint.top,
                                width,
                                height,
                                0,
                                0,
                                *img_w as i32,
                                *img_h as i32,
                                Some(pbgra.as_ptr().cast()),
                                &bmi,
                                DIB_RGB_COLORS,
                                SRCCOPY,
                            );
                        }
                    } else if !text.is_empty() {
                        let font_name: Vec<u16> = "Microsoft YaHei UI"
                            .encode_utf16()
                            .chain(std::iter::once(0))
                            .collect();
                        let font = CreateFontW(
                            32,
                            0,
                            0,
                            0,
                            FW_SEMIBOLD.0 as i32,
                            0,
                            0,
                            0,
                            DEFAULT_CHARSET.0 as u32,
                            OUT_DEFAULT_PRECIS.0 as u32,
                            CLIP_DEFAULT_PRECIS.0 as u32,
                            PROOF_QUALITY.0 as u32,
                            DEFAULT_PITCH.0 as u32 | FF_DONTCARE.0 as u32,
                            PCWSTR(font_name.as_ptr()),
                        );
                        let old_font = if !font.is_invalid() {
                            Some(SelectObject(hdc, font))
                        } else {
                            None
                        };
                        let _ = SetBkMode(hdc, TRANSPARENT);
                        let _ = SetTextColor(hdc, COLORREF(0x00F4_ECF4));
                        let mut text_w: Vec<u16> = text.encode_utf16().collect();
                        let mut rect = RECT {
                            left: ps.rcPaint.left + 48,
                            top: ps.rcPaint.top + (height / 2).saturating_sub(80),
                            right: ps.rcPaint.right - 48,
                            bottom: ps.rcPaint.top + (height / 2) + 80,
                        };
                        let _ = DrawTextW(
                            hdc,
                            &mut text_w,
                            &mut rect,
                            DT_CENTER | DT_VCENTER | DT_WORDBREAK,
                        );
                        if let Some(prev) = old_font {
                            let _ = SelectObject(hdc, prev);
                        }
                        if !font.is_invalid() {
                            let _ = DeleteObject(font);
                        }
                    }
                }
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            // 窗口销毁时清理全局句柄，避免下次复用已经失效的 HWND
            let mut slot = controller_store().lock().unwrap_or_else(|e| e.into_inner());
            if slot.as_ref().is_some_and(|c| c.hwnd_raw == hwnd.0 as isize) {
                *slot = None;
            }
            windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privacy_appearance_maps_black_and_named_presets() {
        let (rgb, label) = preset_appearance("black", "default_dark");
        assert_eq!(rgb, (0, 0, 0));
        assert!(label.is_empty());

        let (rgb2, label2) = preset_appearance("privacy", "guard");
        assert_eq!(rgb2, (0x1F, 0x29, 0x37));
        assert!(label2.contains("隐私保护中"));
    }
}
