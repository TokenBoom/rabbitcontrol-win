//! Windows 物理防窥隐私幕布（遮挡所有本地物理显示器，对 DXGI / WGC 屏幕采集排除）。
//!
//! # 实现机制（与 macOS `privacy_and_virtual.rs` 保持一致）
//!
//! - **预设与视觉对齐**：严格使用 `preset-1..=preset-6` / `custom` 预设 ID 及 `off` / `privacy` /
//!   `black` 模式，配色渐变与两行居中提示文案与 macOS 1:1 一致；
//! - **每物理屏独立幕布窗口**：专属消息泵线程启用 `Per-Monitor DPI Aware V2`，经
//!   `EnumDisplayMonitors` 为每块物理显示器创建独立无边框顶层窗口，各屏按自身几何与 DPI 居中绘制
//!   提示文案或等比缩放自定义图片，彻底避免跨屏拼接错位；
//! - **严格 Fail-Closed 采集排除**：
//!   1. 前置校验 OS 构建号 `>= 10.0.19041`（Windows 10 2004），防止旧版系统上
//!      `WDA_EXCLUDEFROMCAPTURE` 静默退化为 `WDA_MONITOR` 把远程画面涂黑；
//!   2. 严格按「不可见建窗 → `SetLayeredWindowAttributes(255)` → `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`
//!      → 全部屏幕通过后再 `ShowWindow`」顺序执行，杜绝首帧泄漏入远控流；任一屏失败立即销毁全部窗口；
//! - **全穿透与事件驱动保活**：`WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED |
//!   WS_EX_TRANSPARENT` 配合 `WM_MOUSEACTIVATE => MA_NOACTIVATE`、`WM_NCHITTEST => HTTRANSPARENT`，
//!   远端 `SendInput` 100% 穿透；隐藏控制窗监听 `WM_DISPLAYCHANGE`（120 ms 定时器防抖重建）与
//!   `WM_WTSSESSION_CHANGE(WTS_SESSION_UNLOCK)`（解锁返回桌面后无重绘重申置顶），**不使用**
//!   `SetWinEventHook` 抢占焦点，杜绝 Z-order 死循环与 DXGI 假脏帧；
//! - **零死锁并发模型**：外部 API 仅经 `LIFECYCLE_LOCK` 串行并通过 `mpsc` + 2s 有界等待向 UI 线程
//!   发送 `Apply` / `Shutdown` 命令；视觉状态由 UI 线程 `thread_local!` 独占持有（无全局视觉锁），
//!   UI 线程永不触碰 `LIFECYCLE_LOCK`，从结构上杜绝 AB-BA 死锁与乱序覆写。
//!
//! 安全性：`unsafe` 仅限 Win32 窗口、消息泵、显示枚举、WTS 通知与 GDI 绘制调用点，所有跨线程载荷
//! 经所有权通道传递，`WM_PAINT` 绝不在持 `RefCell` 借用期间调用可能重入 `WndProc` 的 Win32 API。

#![allow(unsafe_code)]

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{BOOL, COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint,
    EnumDisplayMonitors, FillRect, GetMonitorInfoW, InvalidateRect, SelectObject, SetBkMode,
    SetBrushOrgEx, SetStretchBltMode, SetTextColor, StretchDIBits, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER,
    DT_NOPREFIX, DT_VCENTER, DT_WORDBREAK, FF_DONTCARE, FW_NORMAL, FW_SEMIBOLD, HALFTONE, HDC,
    HMONITOR, MONITORINFO, MONITORINFOEXW, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PROOF_QUALITY, SRCCOPY,
    TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    IsWindow, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW, SetLayeredWindowAttributes,
    SetTimer, SetWindowDisplayAffinity, SetWindowPos, TranslateMessage, CS_HREDRAW, CS_VREDRAW,
    HTTRANSPARENT, HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE, MSG, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOREDRAW, SWP_NOSIZE, SWP_SHOWWINDOW, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_CLOSE, WM_DESTROY,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT,
    WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WTS_SESSION_UNLOCK,
};

const CURTAIN_CLASS: &str = "RabbitControlPrivacyCurtainWindow";
const CTRL_CLASS: &str = "RabbitControlPrivacyCurtainCtrl";
const WM_CURTAIN_CMD: u32 = WM_APP + 0x31;
const TIMER_REBUILD_DISPLAYS: usize = 1;
const DISPLAY_CHANGE_DEBOUNCE_MS: u32 = 120;
const CMD_TIMEOUT: Duration = Duration::from_secs(2);
const MIN_EXCLUDE_CAPTURE_MAJOR: u32 = 10;
const MIN_EXCLUDE_CAPTURE_BUILD: u32 = 19041;
const GRADIENT_TILE_SIZE: i32 = 128;
const CURTAIN_SUBTITLE: &str = "RabbitControl 正在进行远程控制，屏幕内容已受保护";

/// 虚拟显示器设备名过滤回调类型（返回 `true` 的设备名跳过物理防窥幕布覆盖）。
pub type VirtualMonitorFilter = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// 可选虚拟显示器名称过滤器（返回 `true` 的设备名跳过物理防窥幕布覆盖，与 macOS 保持一致）。
static VIRTUAL_MONITOR_FILTER: OnceLock<VirtualMonitorFilter> = OnceLock::new();

/// 注册虚拟显示器名称过滤回调（如 `rc_vdd_win::registry::is_managed_device_name`）。
///
/// 仅需在进程启动初始化阶段注册一次；过滤器必须为无阻塞微秒级纯内存查询。
pub fn register_virtual_monitor_filter(filter: VirtualMonitorFilter) {
    let _ = VIRTUAL_MONITOR_FILTER.set(filter);
}

/// 单个物理防窥预设的视觉外观规格（与 macOS `tokens.css` 与 `privacy_and_virtual.rs` 对齐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CurtainPresetSpec {
    /// 规范化后的预设 ID（`"preset-1"`..`"preset-6"`）。
    pub id: &'static str,
    /// 135° 渐变左上起始色 `(r, g, b)`。
    pub start_rgb: (u8, u8, u8),
    /// 135° 渐变右下终止色 `(r, g, b)`。
    pub end_rgb: (u8, u8, u8),
    /// 第一行主标题文案（`black` 模式为空串）。
    pub title: &'static str,
}

/// 归一化防窥预设 ID（兼容 `"custom"` 与 `"preset-1"`..`"preset-6"`，非法/旧值统一回退 `"preset-1"`）。
pub fn normalize_privacy_preset(preset: &str) -> &'static str {
    match preset.trim() {
        "preset-2" => "preset-2",
        "preset-3" => "preset-3",
        "preset-4" => "preset-4",
        "preset-5" => "preset-5",
        "preset-6" => "preset-6",
        "custom" => "custom",
        _ => "preset-1",
    }
}

/// 根据模式与预设 ID 解析防窥背景渐变与主标题文案（与 macOS 1:1 一致）。
pub fn preset_spec(mode: &str, preset: &str) -> CurtainPresetSpec {
    if mode.trim() == "black" {
        return CurtainPresetSpec {
            id: "black",
            start_rgb: (0, 0, 0),
            end_rgb: (0, 0, 0),
            title: "",
        };
    }
    match normalize_privacy_preset(preset) {
        "preset-2" => CurtainPresetSpec {
            id: "preset-2",
            start_rgb: (0x17, 0x1C, 0x29),
            end_rgb: (0x27, 0x31, 0x4A),
            title: "深邃星空 · 远程隐私保护中",
        },
        "preset-3" => CurtainPresetSpec {
            id: "preset-3",
            start_rgb: (0x0F, 0x26, 0x21),
            end_rgb: (0x19, 0x45, 0x3B),
            title: "静谧森绿 · 远程隐私保护中",
        },
        "preset-4" => CurtainPresetSpec {
            id: "preset-4",
            start_rgb: (0x24, 0x1A, 0x38),
            end_rgb: (0x3D, 0x2A, 0x63),
            title: "极光紫夜 · 远程隐私保护中",
        },
        "preset-5" => CurtainPresetSpec {
            id: "preset-5",
            start_rgb: (0x21, 0x21, 0x24),
            end_rgb: (0x36, 0x36, 0x3B),
            title: "极简石墨 · 远程隐私保护中",
        },
        "preset-6" => CurtainPresetSpec {
            id: "preset-6",
            start_rgb: (0x05, 0x05, 0x08),
            end_rgb: (0x14, 0x14, 0x18),
            title: "纯黑防窥 · 远程隐私保护中",
        },
        _ => CurtainPresetSpec {
            id: "preset-1",
            start_rgb: (0x12, 0x24, 0x47),
            end_rgb: (0x1D, 0x3C, 0x78),
            title: "守护深蓝 · 远程隐私保护中",
        },
    }
}

/// 兼容旧签名：返回 `(主底色 RGB, 主标题文案)`。
pub fn preset_appearance(mode: &str, preset: &str) -> ((u8, u8, u8), &'static str) {
    let spec = preset_spec(mode, preset);
    (spec.start_rgb, spec.title)
}

/// 纯函数：判定 OS `(major, build)` 是否支持 `WDA_EXCLUDEFROMCAPTURE`（Windows 10 2004 / Build 19041+）。
pub(crate) fn os_supports_exclude_from_capture(version: Option<(u32, u32)>) -> bool {
    matches!(
        version,
        Some((major, build))
            if major > MIN_EXCLUDE_CAPTURE_MAJOR
                || (major == MIN_EXCLUDE_CAPTURE_MAJOR && build >= MIN_EXCLUDE_CAPTURE_BUILD)
    )
}

/// 纯函数：计算在 `(dst_w, dst_h)` 画布内保持原始宽高比完整居中展示 `(img_w, img_h)` 的目标矩形 `(x, y, w, h)`
/// （对齐 macOS `NSImageScaleProportionallyUpOrDown`）。
pub(crate) fn compute_contain_rect(
    dst_w: i32,
    dst_h: i32,
    img_w: u32,
    img_h: u32,
) -> Option<(i32, i32, i32, i32)> {
    if dst_w <= 0 || dst_h <= 0 || img_w == 0 || img_h == 0 {
        return None;
    }
    let scale = (f64::from(dst_w) / f64::from(img_w)).min(f64::from(dst_h) / f64::from(img_h));
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let w = (f64::from(img_w) * scale)
        .round()
        .clamp(1.0, f64::from(dst_w)) as i32;
    let h = (f64::from(img_h) * scale)
        .round()
        .clamp(1.0, f64::from(dst_h)) as i32;
    let x = (dst_w - w) / 2;
    let y = (dst_h - h) / 2;
    Some((x, y, w, h))
}

/// 生成 `size × size` 的 135° 线性渐变 `32bpp BGRA` 离屏块（供 `StretchDIBits` 快速无闪烁铺满窗口）。
pub(crate) fn build_gradient_tile_bgra(
    size: usize,
    start_rgb: (u8, u8, u8),
    end_rgb: (u8, u8, u8),
) -> Vec<u8> {
    let mut buf = vec![0u8; size.saturating_mul(size).saturating_mul(4)];
    if size == 0 {
        return buf;
    }
    let denom = ((size - 1) * 2).max(1) as f32;
    for y in 0..size {
        for x in 0..size {
            let t = ((x + y) as f32 / denom).clamp(0.0, 1.0);
            let r = (f32::from(start_rgb.0) + (f32::from(end_rgb.0) - f32::from(start_rgb.0)) * t)
                .round()
                .clamp(0.0, 255.0) as u8;
            let g = (f32::from(start_rgb.1) + (f32::from(end_rgb.1) - f32::from(start_rgb.1)) * t)
                .round()
                .clamp(0.0, 255.0) as u8;
            let b = (f32::from(start_rgb.2) + (f32::from(end_rgb.2) - f32::from(start_rgb.2)) * t)
                .round()
                .clamp(0.0, 255.0) as u8;
            let idx = (y * size + x) * 4;
            buf[idx] = b;
            buf[idx + 1] = g;
            buf[idx + 2] = r;
            buf[idx + 3] = 255;
        }
    }
    buf
}

#[derive(Clone)]
struct CurtainVisual {
    mode: String,
    spec: CurtainPresetSpec,
    gradient_bgra: Arc<Vec<u8>>,
    custom_pbgra: Option<Arc<(u32, u32, Vec<u8>)>>,
}

impl CurtainVisual {
    fn from_params(mode: &str, preset: &str, custom_pbgra: Option<(u32, u32, Vec<u8>)>) -> Self {
        let norm_mode = if mode == "black" { "black" } else { "privacy" };
        let norm_preset = normalize_privacy_preset(preset);
        let eff_preset = if norm_preset == "custom" && custom_pbgra.is_none() {
            "preset-1"
        } else {
            norm_preset
        };
        let spec = preset_spec(norm_mode, eff_preset);
        let gradient_bgra = Arc::new(build_gradient_tile_bgra(
            GRADIENT_TILE_SIZE as usize,
            spec.start_rgb,
            spec.end_rgb,
        ));
        Self {
            mode: norm_mode.to_string(),
            spec,
            gradient_bgra,
            custom_pbgra: custom_pbgra.map(Arc::new),
        }
    }
}

enum CurtainCmd {
    Apply {
        visual: CurtainVisual,
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    Shutdown {
        reply: mpsc::SyncSender<()>,
    },
}

#[derive(Clone)]
struct CurtainRuntime {
    id: u64,
    ctrl_hwnd_raw: isize,
    cmd_tx: mpsc::Sender<CurtainCmd>,
}

static NEXT_RUNTIME_ID: AtomicU64 = AtomicU64::new(1);
static LIFECYCLE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static RUNTIME_STORE: OnceLock<Mutex<Option<CurtainRuntime>>> = OnceLock::new();

fn lifecycle_lock() -> &'static Mutex<()> {
    LIFECYCLE_LOCK.get_or_init(|| Mutex::new(()))
}

fn runtime_store() -> &'static Mutex<Option<CurtainRuntime>> {
    RUNTIME_STORE.get_or_init(|| Mutex::new(None))
}

/// 仅限 `rc-privacy-curtain` UI 线程本地独占访问的状态（零跨线程锁）。
struct ThreadCurtainState {
    runtime_id: u64,
    ctrl_hwnd: HWND,
    cmd_rx: mpsc::Receiver<CurtainCmd>,
    visual: Option<CurtainVisual>,
    /// 每个在线物理显示器对应的 `(显示器物理矩形, 幕布 HWND)`。
    windows: Vec<(RECT, HWND)>,
    wts_registered: bool,
}

thread_local! {
    static THREAD_STATE: RefCell<Option<ThreadCurtainState>> = const { RefCell::new(None) };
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
    if crate::is_prelogin_mode() || crate::power::is_secure_desktop_or_locked() {
        clear_privacy_curtain();
        return Err("当前处于锁屏、登录前界面或 UAC 安全桌面，防窥隐私幕布暂不可开启".to_string());
    }
    if !os_supports_exclude_from_capture(crate::sysinfo::windows_build_number()) {
        clear_privacy_curtain();
        return Err(
            "当前 Windows 版本不支持采集排除（需 Windows 10 2004 / Build 19041 及以上）"
                .to_string(),
        );
    }

    let norm_preset = normalize_privacy_preset(preset);
    let decoded = if normalized == "privacy" && norm_preset == "custom" {
        custom_image_bytes.and_then(crate::image::decode_image_to_pbgra)
    } else {
        None
    };
    let visual = CurtainVisual::from_params(normalized, norm_preset, decoded);

    // 锁序严格单向：LIFECYCLE_LOCK -> RUNTIME_STORE（短锁取出后立即放锁，再等待 UI 线程回执）。
    let _lifecycle = lifecycle_lock().lock().unwrap_or_else(|e| e.into_inner());
    let runtime = ensure_runtime_locked()?;
    let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<(), String>>(1);
    if runtime
        .cmd_tx
        .send(CurtainCmd::Apply {
            visual,
            reply: reply_tx,
        })
        .is_err()
    {
        clear_runtime_if_id(runtime.id);
        return Err("隐私幕布线程已退出，请重试".to_string());
    }
    // SAFETY: `ctrl_hwnd_raw` 为有效控制窗口句柄；若已失效 `PostMessageW` 仅返回错误并由超时/断通道收尾。
    unsafe {
        let _ = PostMessageW(
            HWND(runtime.ctrl_hwnd_raw as *mut core::ffi::c_void),
            WM_CURTAIN_CMD,
            WPARAM(0),
            LPARAM(0),
        );
    }

    match reply_rx.recv_timeout(CMD_TIMEOUT) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => {
            shutdown_runtime_now(&runtime);
            Err(err)
        }
        Err(_) => {
            shutdown_runtime_now(&runtime);
            Err("防窥隐私幕布响应超时，已回滚清理".to_string())
        }
    }
}

/// 关闭并销毁被控端全部物理防窥隐私幕布（幂等、有界同步等待）。
pub fn clear_privacy_curtain() {
    let _lifecycle = lifecycle_lock().lock().unwrap_or_else(|e| e.into_inner());
    let existing = {
        runtime_store()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    };
    if let Some(runtime) = existing {
        shutdown_runtime_now(&runtime);
    }
}

fn clear_runtime_if_id(id: u64) {
    let mut slot = runtime_store().lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().is_some_and(|r| r.id == id) {
        *slot = None;
    }
}

fn shutdown_runtime_now(runtime: &CurtainRuntime) {
    clear_runtime_if_id(runtime.id);
    let (reply_tx, reply_rx) = mpsc::sync_channel::<()>(1);
    if runtime
        .cmd_tx
        .send(CurtainCmd::Shutdown { reply: reply_tx })
        .is_ok()
    {
        // SAFETY: 唤醒幕布 UI 线程执行同步销毁。
        unsafe {
            let _ = PostMessageW(
                HWND(runtime.ctrl_hwnd_raw as *mut core::ffi::c_void),
                WM_CURTAIN_CMD,
                WPARAM(0),
                LPARAM(0),
            );
        }
        if reply_rx.recv_timeout(CMD_TIMEOUT).is_ok() {
            return;
        }
    }
    // 兜底：若线程未能及时响应命令通道，再直接投递 WM_CLOSE 促使消息泵退出。
    unsafe {
        let _ = PostMessageW(
            HWND(runtime.ctrl_hwnd_raw as *mut core::ffi::c_void),
            WM_CLOSE,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

fn ensure_runtime_locked() -> Result<CurtainRuntime, String> {
    {
        let mut slot = runtime_store().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rt) = slot.as_ref() {
            let hwnd = HWND(rt.ctrl_hwnd_raw as *mut core::ffi::c_void);
            if unsafe { IsWindow(hwnd).as_bool() } {
                return Ok(rt.clone());
            }
            *slot = None;
        }
    }

    let runtime_id = NEXT_RUNTIME_ID.fetch_add(1, Ordering::AcqRel);
    let (cmd_tx, cmd_rx) = mpsc::channel::<CurtainCmd>();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize, String>>(1);

    std::thread::Builder::new()
        .name("rc-privacy-curtain".to_string())
        .spawn(move || run_curtain_thread(runtime_id, cmd_rx, ready_tx))
        .map_err(|e| format!("启动隐私幕布线程失败：{e}"))?;

    let ctrl_hwnd_raw = ready_rx
        .recv_timeout(CMD_TIMEOUT)
        .map_err(|_| "隐私幕布控制线程初始化超时".to_string())??;

    let rt = CurtainRuntime {
        id: runtime_id,
        ctrl_hwnd_raw,
        cmd_tx,
    };
    let mut slot = runtime_store().lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some(rt.clone());
    Ok(rt)
}

fn run_curtain_thread(
    runtime_id: u64,
    cmd_rx: mpsc::Receiver<CurtainCmd>,
    ready: mpsc::SyncSender<Result<isize, String>>,
) {
    // 仅提升当前专属线程为 Per-Monitor DPI V2，绝不影响主进程/XAML 线程的 DPI 上下文。
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let hinstance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
    let ctrl_class_w = wide_null(CTRL_CLASS);
    let curtain_class_w = wide_null(CURTAIN_CLASS);
    let ctrl_wc = WNDCLASSW {
        lpfnWndProc: Some(ctrl_wndproc),
        hInstance: hinstance.into(),
        lpszClassName: PCWSTR(ctrl_class_w.as_ptr()),
        ..Default::default()
    };
    let curtain_wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(curtain_wndproc),
        hInstance: hinstance.into(),
        lpszClassName: PCWSTR(curtain_class_w.as_ptr()),
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&ctrl_wc);
        let _ = RegisterClassW(&curtain_wc);
    }

    // 使用隐藏顶层控制窗（非 HWND_MESSAGE）以正常接收 WM_DISPLAYCHANGE 与 WM_WTSSESSION_CHANGE。
    let ctrl_title_w = wide_null("RabbitControlPrivacyCurtainCtrl");
    let ctrl_hwnd = match unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            PCWSTR(ctrl_class_w.as_ptr()),
            PCWSTR(ctrl_title_w.as_ptr()),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        )
    } {
        Ok(hwnd) if !hwnd.0.is_null() => hwnd,
        Ok(_) => {
            let _ = ready.send(Err("创建防窥控制窗口返回空句柄".to_string()));
            return;
        }
        Err(err) => {
            let _ = ready.send(Err(format!("创建防窥控制窗口失败：{err}")));
            return;
        }
    };

    let wts_registered =
        unsafe { WTSRegisterSessionNotification(ctrl_hwnd, NOTIFY_FOR_THIS_SESSION) }.is_ok();

    THREAD_STATE.with(|cell| {
        *cell.borrow_mut() = Some(ThreadCurtainState {
            runtime_id,
            ctrl_hwnd,
            cmd_rx,
            visual: None,
            windows: Vec::new(),
            wts_registered,
        });
    });

    let _ = ready.send(Ok(ctrl_hwnd.0 as isize));

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // 线程退出前兜底清理全部剩余窗口与注册表句柄。
    let (rem_windows, rem_wts, rem_ctrl, my_id) = THREAD_STATE.with(|cell| {
        if let Some(mut st) = cell.borrow_mut().take() {
            (
                std::mem::take(&mut st.windows),
                st.wts_registered,
                st.ctrl_hwnd,
                Some(st.runtime_id),
            )
        } else {
            (Vec::new(), false, HWND::default(), None)
        }
    });
    destroy_window_list(&rem_windows);
    if rem_wts && !rem_ctrl.0.is_null() {
        unsafe {
            let _ = WTSUnRegisterSessionNotification(rem_ctrl);
        }
    }
    if let Some(id) = my_id {
        clear_runtime_if_id(id);
    }
}

fn wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn enumerate_monitor_rects() -> Vec<RECT> {
    unsafe extern "system" fn callback(
        monitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let rects = &mut *(lparam.0 as *mut Vec<RECT>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `cbSize` 已声明为 `MONITORINFOEXW`，Win32 会填充 `monitorInfo` 与 `szDevice`。
        let info_ptr = std::ptr::addr_of_mut!(info).cast::<MONITORINFO>();
        if GetMonitorInfoW(monitor, info_ptr).as_bool() {
            let device_name = crate::wide_to_string(&info.szDevice);
            let is_virtual = VIRTUAL_MONITOR_FILTER
                .get()
                .is_some_and(|filter| filter(&device_name));
            if !is_virtual {
                let r = info.monitorInfo.rcMonitor;
                if r.right > r.left && r.bottom > r.top {
                    rects.push(r);
                }
            }
        }
        BOOL(1)
    }

    let mut rects: Vec<RECT> = Vec::new();
    // SAFETY: `rects` 在整个 `EnumDisplayMonitors` 同步回调期间有效。
    unsafe {
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(callback),
            LPARAM(&mut rects as *mut Vec<RECT> as isize),
        );
    }
    rects.sort_by_key(|r| (r.left, r.top, r.right, r.bottom));
    rects
}

fn destroy_window_list(list: &[(RECT, HWND)]) {
    for &(_, hwnd) in list {
        if !hwnd.0.is_null() && unsafe { IsWindow(hwnd).as_bool() } {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

/// 为每块物理屏创建并完成 `WDA_EXCLUDEFROMCAPTURE` 门控校验的新幕布窗口列表；
/// 任一屏失败则立即销毁本次全部已建窗，绝不向物理屏展示任何未排除采集的窗口。
fn create_curtain_windows_for_rects(rects: &[RECT]) -> Result<Vec<(RECT, HWND)>, String> {
    if rects.is_empty() {
        return Err("未检测到可用物理显示器".to_string());
    }
    let hinstance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
    let class_w = wide_null(CURTAIN_CLASS);
    let title_w = wide_null("RabbitControl 防窥保护");
    let mut created: Vec<(RECT, HWND)> = Vec::with_capacity(rects.len());

    for &rect in rects {
        let w = (rect.right - rect.left).max(1);
        let h = (rect.bottom - rect.top).max(1);
        let hwnd = match unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT,
                PCWSTR(class_w.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                WS_POPUP,
                rect.left,
                rect.top,
                w,
                h,
                None,
                None,
                hinstance,
                None,
            )
        } {
            Ok(h) if !h.0.is_null() => h,
            Ok(_) => {
                destroy_window_list(&created);
                return Err("创建防窥隐私幕布窗口返回空句柄".to_string());
            }
            Err(err) => {
                destroy_window_list(&created);
                return Err(format!("创建防窥隐私幕布窗口失败：{err}"));
            }
        };

        // 1. WS_EX_LAYERED 初始 alpha=0，先设为 255 不透明。
        if unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) }.is_err() {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            destroy_window_list(&created);
            return Err("设置防窥隐私幕布不透明度失败".to_string());
        }

        // 2. 关键门控：确认 DWM 已从采集输出中剔除该窗口后再允许显示。
        if unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) }.is_err() {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            destroy_window_list(&created);
            return Err(
                "当前 Windows 版本或桌面会话不支持采集排除（需 Windows 10 2004 及以上）"
                    .to_string(),
            );
        }

        created.push((rect, hwnd));
    }

    Ok(created)
}

fn show_and_topmost_windows(list: &[(RECT, HWND)], redraw: bool) {
    let flags = if redraw {
        SWP_NOACTIVATE | SWP_SHOWWINDOW
    } else {
        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOREDRAW
    };
    for &(rect, hwnd) in list {
        if !hwnd.0.is_null() && unsafe { IsWindow(hwnd).as_bool() } {
            let w = (rect.right - rect.left).max(1);
            let h = (rect.bottom - rect.top).max(1);
            unsafe {
                let _ = SetWindowPos(hwnd, HWND_TOPMOST, rect.left, rect.top, w, h, flags);
                if redraw {
                    let _ = InvalidateRect(hwnd, None, true);
                }
            }
        }
    }
}

fn rects_match_existing(existing: &[(RECT, HWND)], rects: &[RECT]) -> bool {
    if existing.len() != rects.len() {
        return false;
    }
    existing.iter().zip(rects.iter()).all(|(&(er, hwnd), &r)| {
        er == r && !hwnd.0.is_null() && unsafe { IsWindow(hwnd).as_bool() }
    })
}

/// 在 UI 线程上根据最新视觉配置与在线显示器列表同步全部幕布窗口。
fn apply_visual_on_ui_thread(visual: CurtainVisual) -> Result<(), String> {
    let rects = enumerate_monitor_rects();
    let can_reuse = THREAD_STATE.with(|cell| {
        let guard = cell.borrow();
        guard
            .as_ref()
            .is_some_and(|st| rects_match_existing(&st.windows, &rects))
    });

    if can_reuse {
        let windows_copy = THREAD_STATE.with(|cell| {
            let mut guard = cell.borrow_mut();
            if let Some(st) = guard.as_mut() {
                st.visual = Some(visual);
                st.windows.clone()
            } else {
                Vec::new()
            }
        });
        show_and_topmost_windows(&windows_copy, true);
        return Ok(());
    }

    let created = create_curtain_windows_for_rects(&rects)?;
    let old_windows = THREAD_STATE.with(|cell| {
        let mut guard = cell.borrow_mut();
        if let Some(st) = guard.as_mut() {
            st.visual = Some(visual);
            std::mem::replace(&mut st.windows, created.clone())
        } else {
            Vec::new()
        }
    });
    show_and_topmost_windows(&created, true);
    destroy_window_list(&old_windows);
    Ok(())
}

/// 响应显示器热插拔/分辨率/DPI 变化：仅在幕布处于激活态时重建同步各屏幕布。
fn reconcile_monitors_on_ui_thread() {
    let visual_opt =
        THREAD_STATE.with(|cell| cell.borrow().as_ref().and_then(|st| st.visual.clone()));
    let Some(visual) = visual_opt else {
        return;
    };
    if let Err(err) = apply_visual_on_ui_thread(visual) {
        tracing::warn!("[privacy-curtain] 显示器变更后同步防窥幕布失败：{err}");
    }
}

/// 解锁返回桌面后无重绘重申置顶（同时触发一次显示器拓扑检查）。
fn reinforce_topmost_on_unlock() {
    let (has_visual, windows_copy) = THREAD_STATE.with(|cell| {
        let guard = cell.borrow();
        match guard.as_ref() {
            Some(st) => (st.visual.is_some(), st.windows.clone()),
            None => (false, Vec::new()),
        }
    });
    if !has_visual {
        return;
    }
    let rects = enumerate_monitor_rects();
    if rects_match_existing(&windows_copy, &rects) {
        show_and_topmost_windows(&windows_copy, false);
    } else {
        reconcile_monitors_on_ui_thread();
    }
}

fn drain_commands_on_ui_thread() {
    loop {
        let cmd = THREAD_STATE.with(|cell| {
            let guard = cell.borrow();
            guard.as_ref().and_then(|st| st.cmd_rx.try_recv().ok())
        });
        let Some(cmd) = cmd else {
            break;
        };
        match cmd {
            CurtainCmd::Apply { visual, reply } => {
                let res = apply_visual_on_ui_thread(visual);
                let _ = reply.send(res);
            }
            CurtainCmd::Shutdown { reply } => {
                let (old_windows, ctrl_hwnd, wts_reg, rt_id) = THREAD_STATE.with(|cell| {
                    let mut guard = cell.borrow_mut();
                    if let Some(st) = guard.as_mut() {
                        st.visual = None;
                        let wts = std::mem::replace(&mut st.wts_registered, false);
                        (
                            std::mem::take(&mut st.windows),
                            st.ctrl_hwnd,
                            wts,
                            Some(st.runtime_id),
                        )
                    } else {
                        (Vec::new(), HWND::default(), false, None)
                    }
                });
                destroy_window_list(&old_windows);
                if wts_reg && !ctrl_hwnd.0.is_null() {
                    unsafe {
                        let _ = WTSUnRegisterSessionNotification(ctrl_hwnd);
                    }
                }
                if let Some(id) = rt_id {
                    clear_runtime_if_id(id);
                }
                if !ctrl_hwnd.0.is_null() && unsafe { IsWindow(ctrl_hwnd).as_bool() } {
                    unsafe {
                        let _ = DestroyWindow(ctrl_hwnd);
                    }
                }
                let _ = reply.send(());
                break;
            }
        }
    }
}

unsafe extern "system" fn ctrl_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CURTAIN_CMD => {
            drain_commands_on_ui_thread();
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            // 120 ms 防抖，合并系统分辨率/多屏切换期间连发的 WM_DISPLAYCHANGE 避免闪烁风暴。
            let _ = SetTimer(
                hwnd,
                TIMER_REBUILD_DISPLAYS,
                DISPLAY_CHANGE_DEBOUNCE_MS,
                None,
            );
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_REBUILD_DISPLAYS => {
            let _ = KillTimer(hwnd, TIMER_REBUILD_DISPLAYS);
            reconcile_monitors_on_ui_thread();
            LRESULT(0)
        }
        WM_WTSSESSION_CHANGE if wparam.0 as u32 == WTS_SESSION_UNLOCK => {
            reinforce_topmost_on_unlock();
            LRESULT(0)
        }
        WM_CLOSE => {
            let (old_windows, wts_reg, rt_id) = THREAD_STATE.with(|cell| {
                let mut guard = cell.borrow_mut();
                if let Some(st) = guard.as_mut() {
                    st.visual = None;
                    let wts = std::mem::replace(&mut st.wts_registered, false);
                    (std::mem::take(&mut st.windows), wts, Some(st.runtime_id))
                } else {
                    (Vec::new(), false, None)
                }
            });
            destroy_window_list(&old_windows);
            if wts_reg {
                let _ = WTSUnRegisterSessionNotification(hwnd);
            }
            if let Some(id) = rt_id {
                clear_runtime_if_id(id);
            }
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = KillTimer(hwnd, TIMER_REBUILD_DISPLAYS);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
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
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_DPICHANGED => {
            let _ = InvalidateRect(hwnd, None, true);
            LRESULT(0)
        }
        WM_PAINT => {
            // 先克隆当前视觉快照并释放 thread_local RefCell 借用，防止 BeginPaint/EndPaint 重入冲突。
            let visual_opt =
                THREAD_STATE.with(|cell| cell.borrow().as_ref().and_then(|st| st.visual.clone()));
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !hdc.is_invalid() {
                let mut client = RECT::default();
                let _ = GetClientRect(hwnd, &mut client);
                paint_curtain_surface(hwnd, hdc, client, visual_opt.as_ref());
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn paint_curtain_surface(
    hwnd: HWND,
    hdc: HDC,
    client: RECT,
    visual_opt: Option<&CurtainVisual>,
) {
    let width = (client.right - client.left).max(0);
    let height = (client.bottom - client.top).max(0);
    if width == 0 || height == 0 {
        return;
    }

    let Some(visual) = visual_opt else {
        let brush = CreateSolidBrush(COLORREF(0));
        if !brush.is_invalid() {
            let _ = FillRect(hdc, &client, brush);
            let _ = DeleteObject(brush);
        }
        return;
    };

    if visual.mode == "black" {
        let brush = CreateSolidBrush(COLORREF(0));
        if !brush.is_invalid() {
            let _ = FillRect(hdc, &client, brush);
            let _ = DeleteObject(brush);
        }
        return;
    }

    // 1. 铺满 135° 渐变背景（黑边或预设文字均共享同一平滑底色）。
    let grad_bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: GRADIENT_TILE_SIZE,
            biHeight: -GRADIENT_TILE_SIZE,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let _ = SetStretchBltMode(hdc, HALFTONE);
    let mut old_org = POINT::default();
    let _ = SetBrushOrgEx(hdc, 0, 0, Some(&mut old_org));
    let _ = StretchDIBits(
        hdc,
        client.left,
        client.top,
        width,
        height,
        0,
        0,
        GRADIENT_TILE_SIZE,
        GRADIENT_TILE_SIZE,
        Some(visual.gradient_bgra.as_ptr().cast()),
        &grad_bmi,
        DIB_RGB_COLORS,
        SRCCOPY,
    );

    // 2. 自定义图片：按屏幕宽高比等比完整居中绘制（绝不拉伸变形）。
    if let Some(img) = visual.custom_pbgra.as_ref() {
        let (img_w, img_h, pbgra) = &**img;
        let expected_bytes = (*img_w as usize)
            .checked_mul(*img_h as usize)
            .and_then(|px| px.checked_mul(4));
        if expected_bytes.is_some_and(|need| pbgra.len() >= need) {
            if let Some((dx, dy, dw, dh)) = compute_contain_rect(width, height, *img_w, *img_h) {
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: *img_w as i32,
                        biHeight: -(*img_h as i32),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let _ = StretchDIBits(
                    hdc,
                    client.left + dx,
                    client.top + dy,
                    dw,
                    dh,
                    0,
                    0,
                    *img_w as i32,
                    *img_h as i32,
                    Some(pbgra.as_ptr().cast()),
                    &bmi,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );
                return;
            }
        }
    }

    // 3. 内置预设两行居中提示文案（按当前物理屏 DPI 等比缩放字号）。
    if visual.spec.title.is_empty() {
        return;
    }
    let dpi = GetDpiForWindow(hwnd).max(96) as i32;
    let title_px = -((28 * dpi) / 96).clamp(20, 64);
    let sub_px = -((18 * dpi) / 96).clamp(14, 42);
    let font_name = wide_null("Microsoft YaHei UI");
    let _ = SetBkMode(hdc, TRANSPARENT);

    let pad_x = ((48 * dpi) / 96).min(width / 8);
    let center_y = client.top + height / 2;
    let line_h = (42 * dpi) / 96;
    let sub_h = (32 * dpi) / 96;
    let gap = (8 * dpi) / 96;

    // 主标题
    let title_font = CreateFontW(
        title_px,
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
    let old_font = if !title_font.is_invalid() {
        Some(SelectObject(hdc, title_font))
    } else {
        None
    };
    let _ = SetTextColor(hdc, COLORREF(0x00FF_FFFF));
    let mut title_w: Vec<u16> = visual.spec.title.encode_utf16().collect();
    let mut title_rect = RECT {
        left: client.left + pad_x,
        top: center_y - line_h - gap / 2,
        right: client.right - pad_x,
        bottom: center_y - gap / 2,
    };
    let _ = DrawTextW(
        hdc,
        &mut title_w,
        &mut title_rect,
        DT_CENTER | DT_VCENTER | DT_WORDBREAK | DT_NOPREFIX,
    );
    if let Some(prev) = old_font {
        let _ = SelectObject(hdc, prev);
    }
    if !title_font.is_invalid() {
        let _ = DeleteObject(title_font);
    }

    // 副标题
    let sub_font = CreateFontW(
        sub_px,
        0,
        0,
        0,
        FW_NORMAL.0 as i32,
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
    let old_sub = if !sub_font.is_invalid() {
        Some(SelectObject(hdc, sub_font))
    } else {
        None
    };
    let _ = SetTextColor(hdc, COLORREF(0x00D8_DCE6));
    let mut sub_w: Vec<u16> = CURTAIN_SUBTITLE.encode_utf16().collect();
    let mut sub_rect = RECT {
        left: client.left + pad_x,
        top: center_y + gap / 2,
        right: client.right - pad_x,
        bottom: center_y + gap / 2 + sub_h * 2,
    };
    let _ = DrawTextW(
        hdc,
        &mut sub_w,
        &mut sub_rect,
        DT_CENTER | DT_WORDBREAK | DT_NOPREFIX,
    );
    if let Some(prev) = old_sub {
        let _ = SelectObject(hdc, prev);
    }
    if !sub_font.is_invalid() {
        let _ = DeleteObject(sub_font);
    }
}

#[cfg(test)]
#[path = "privacy_curtain_tests.rs"]
mod tests;
