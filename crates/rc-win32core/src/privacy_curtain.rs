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
//!   `WM_WTSSESSION_CHANGE(WTS_SESSION_UNLOCK | WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT)`
//!   （解锁返回桌面后校验采集排除并重申置顶重绘，或从待激活态拉起幕布），**不使用**
//!   `SetWinEventHook` 抢占焦点，杜绝 Z-order 死循环与 DXGI 假脏帧；
//! - **未解锁/无物理屏平滑武装**：OS 版本门控（`>= 10.0.19041`）最前置；`--prelogin` 严守零窗口
//!   返回 `Ok(())`；用户态锁屏/UAC/熄屏/无物理屏优先在 `Default` 桌面预置（解锁 0 ms 零闪屏），
//!   瞬态不可建窗时自动转入待激活态（`TIMER_DEFERRED_ARM` 250 ms 有界轮询 + WTS/显示事件），
//!   稳态 0 Hz 零唤醒，解锁恢复后遇真实 `Win32` 错误在 2 s 有界重试后严格 fail-closed；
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
use windows::Win32::Foundation::{BOOL, COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, EnumDisplayMonitors, GetMonitorInfoW, InvalidateRect, HDC, HMONITOR,
    MONITORINFO, MONITORINFOEXW, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetWindowDisplayAffinity, IsWindow, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW,
    SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowPos, TranslateMessage,
    CS_HREDRAW, CS_VREDRAW, HTTRANSPARENT, HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE, MSG,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_CLOSE, WM_DESTROY,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT,
    WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, WTS_CONSOLE_CONNECT, WTS_REMOTE_CONNECT,
    WTS_SESSION_UNLOCK,
};

use crate::privacy_curtain_paint::paint_curtain_surface;
#[cfg(test)]
use crate::privacy_curtain_state::os_supports_exclude_from_capture;
use crate::privacy_curtain_state::{
    decide_entry_action, is_exact_exclude_from_capture_affinity, should_defer_before_create,
    ApplyError, BackgroundRecoveryFailureAction, BackgroundRecoverySource, CurtainArmState,
    CurtainEntryAction, CurtainTimerAction, ExplicitApplyFailureAction, DEFERRED_ARM_POLL_MS,
};
use crate::privacy_curtain_visual::CurtainVisual;
#[cfg(test)]
use crate::privacy_curtain_visual::{build_gradient_tile_bgra, compute_contain_rect};
pub use crate::privacy_curtain_visual::{
    normalize_privacy_preset, preset_appearance, preset_spec, CurtainPresetSpec,
};

const CURTAIN_CLASS: &str = "RabbitControlPrivacyCurtainWindow";
const CTRL_CLASS: &str = "RabbitControlPrivacyCurtainCtrl";
const WM_CURTAIN_CMD: u32 = WM_APP + 0x31;
const TIMER_REBUILD_DISPLAYS: usize = 1;
const TIMER_DEFERRED_ARM: usize = 2;
const DISPLAY_CHANGE_DEBOUNCE_MS: u32 = 120;
const CMD_TIMEOUT: Duration = Duration::from_secs(2);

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
    deferred_timer_active: bool,
    arm: CurtainArmState,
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
    match decide_entry_action(
        normalized,
        crate::sysinfo::windows_build_number(),
        crate::is_prelogin_mode(),
    ) {
        CurtainEntryAction::ClearAndOk => {
            clear_privacy_curtain();
            return Ok(());
        }
        CurtainEntryAction::UnsupportedOs => {
            clear_privacy_curtain();
            return Err(
                "当前 Windows 版本不支持采集排除（需 Windows 10 2004 / Build 19041 及以上）"
                    .to_string(),
            );
        }
        CurtainEntryAction::PreloginNoWindowOk => {
            // 严守 `--prelogin` 零窗口安全边界：接受开启状态但不建窗，待登录后经 SessionSwitching 由用户态代理拉起。
            clear_privacy_curtain();
            return Ok(());
        }
        CurtainEntryAction::DispatchToUiThread => {}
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
    // 使用零容量会合通道，确保调用方一旦超时放弃 recv_timeout，子线程 ready.send 必然返回 Err 并立即清理退出。
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<isize, String>>(0);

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
    if !wts_registered {
        tracing::warn!(
            "[privacy-curtain] WTSRegisterSessionNotification 注册失败，将启用锁屏恢复定时兜底"
        );
    }

    THREAD_STATE.with(|cell| {
        *cell.borrow_mut() = Some(ThreadCurtainState {
            runtime_id,
            ctrl_hwnd,
            cmd_rx,
            visual: None,
            windows: Vec::new(),
            wts_registered,
            deferred_timer_active: false,
            arm: CurtainArmState::default(),
        });
    });

    if ready.send(Ok(ctrl_hwnd.0 as isize)).is_ok() {
        let mut msg = MSG::default();
        unsafe {
            // GetMessageW 正常返回 >0，WM_QUIT 返回 0，错误返回 -1；必须判 `.0 > 0` 防错误态死循环。
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    // 线程退出前兜底清理全部剩余窗口与注册表句柄（亦覆盖初始化超时后避免孤儿线程/控制窗残留）。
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
    if !rem_ctrl.0.is_null() && unsafe { IsWindow(rem_ctrl).as_bool() } {
        unsafe {
            let _ = DestroyWindow(rem_ctrl);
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
fn create_curtain_windows_for_rects(rects: &[RECT]) -> Result<Vec<(RECT, HWND)>, ApplyError> {
    if rects.is_empty() {
        return Err(ApplyError::NoPhysicalMonitors);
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
                return Err(ApplyError::Win32(
                    "创建防窥隐私幕布窗口返回空句柄".to_string(),
                ));
            }
            Err(err) => {
                destroy_window_list(&created);
                return Err(ApplyError::Win32(format!(
                    "创建防窥隐私幕布窗口失败：{err}"
                )));
            }
        };

        // 1. WS_EX_LAYERED 初始 alpha=0，先设为 255 不透明。
        if unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) }.is_err() {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            destroy_window_list(&created);
            return Err(ApplyError::Win32(
                "设置防窥隐私幕布不透明度失败".to_string(),
            ));
        }

        // 2. 关键门控：设置并回读确认 DWM 已精确应用 `WDA_EXCLUDEFROMCAPTURE` 后再允许显示。
        let affinity_applied = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) }
            .is_ok()
            && window_excludes_from_capture(hwnd);
        if !affinity_applied {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            destroy_window_list(&created);
            return Err(ApplyError::Win32(
                "当前 Windows 版本或桌面会话不支持采集排除（需 Windows 10 2004 及以上）"
                    .to_string(),
            ));
        }

        created.push((rect, hwnd));
    }

    Ok(created)
}

fn show_and_topmost_windows(list: &[(RECT, HWND)]) {
    let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
    for &(rect, hwnd) in list {
        if !hwnd.0.is_null() && unsafe { IsWindow(hwnd).as_bool() } {
            let w = (rect.right - rect.left).max(1);
            let h = (rect.bottom - rect.top).max(1);
            unsafe {
                let _ = SetWindowPos(hwnd, HWND_TOPMOST, rect.left, rect.top, w, h, flags);
                let _ = InvalidateRect(hwnd, None, true);
            }
        }
    }
}

fn rects_match_existing(existing: &[(RECT, HWND)], rects: &[RECT]) -> bool {
    if rects.is_empty() || existing.len() != rects.len() {
        return false;
    }
    existing.iter().zip(rects.iter()).all(|(&(er, hwnd), &r)| {
        er == r && !hwnd.0.is_null() && unsafe { IsWindow(hwnd).as_bool() }
    })
}

/// 校验单个窗口句柄的 `WDA_EXCLUDEFROMCAPTURE` 采集排除亲和性是否精确生效。
fn window_excludes_from_capture(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let mut affinity: u32 = 0;
    // SAFETY: `hwnd` 已非空校验，`&mut affinity` 为栈上有效 `u32` 输出参数。
    let ok = unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity).is_ok() };
    ok && is_exact_exclude_from_capture_affinity(affinity, WDA_EXCLUDEFROMCAPTURE.0)
}

/// 逐窗校验现有幕布句柄的 `WDA_EXCLUDEFROMCAPTURE` 采集排除亲和性是否仍然完整生效。
fn all_windows_exclude_from_capture(list: &[(RECT, HWND)]) -> bool {
    !list.is_empty()
        && list
            .iter()
            .all(|&(_, hwnd)| window_excludes_from_capture(hwnd))
}

/// 取出并销毁当前全部幕布窗口（先释放 `THREAD_STATE` 借用再调用 Win32 API）。
fn take_and_destroy_windows() {
    let old_windows = THREAD_STATE.with(|cell| {
        cell.borrow_mut()
            .as_mut()
            .map(|st| std::mem::take(&mut st.windows))
            .unwrap_or_default()
    });
    destroy_window_list(&old_windows);
}

/// 幂等启停 `TIMER_DEFERRED_ARM`（避免重复 `SetTimer` 饥饿刷新，也避免稳态冗余 `KillTimer`）。
fn sync_deferred_timer(ctrl_hwnd: HWND, enable: bool) {
    if ctrl_hwnd.0.is_null() {
        return;
    }
    let currently_active = THREAD_STATE.with(|cell| {
        cell.borrow()
            .as_ref()
            .is_some_and(|st| st.deferred_timer_active)
    });
    if enable && !currently_active {
        let ok =
            unsafe { SetTimer(ctrl_hwnd, TIMER_DEFERRED_ARM, DEFERRED_ARM_POLL_MS, None) } != 0;
        if ok {
            THREAD_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.deferred_timer_active = true;
                }
            });
        }
    } else if !enable && currently_active {
        unsafe {
            let _ = KillTimer(ctrl_hwnd, TIMER_DEFERRED_ARM);
        }
        THREAD_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                st.deferred_timer_active = false;
            }
        });
    }
}

/// 在 UI 线程上尝试将当前物理显示器同步为与 `visual` 匹配的幕布窗口集合。
fn try_sync_windows_on_ui_thread(visual: CurtainVisual) -> Result<(), ApplyError> {
    let rects = enumerate_monitor_rects();
    // 先克隆句柄列表并释放 thread_local RefCell 借用，绝不在持借用期间调用 Win32 API。
    let existing_windows = THREAD_STATE.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|st| st.windows.clone())
            .unwrap_or_default()
    });
    let affinity_ok = all_windows_exclude_from_capture(&existing_windows);
    let can_reuse = affinity_ok && rects_match_existing(&existing_windows, &rects);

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
        show_and_topmost_windows(&windows_copy);
        return Ok(());
    }

    // Fail-closed：若已有窗口丧失采集排除亲和性，在尝试重建前即刻销毁，杜绝重建失败时残留未排除窗。
    if !existing_windows.is_empty() && !affinity_ok {
        take_and_destroy_windows();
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
    show_and_topmost_windows(&created);
    destroy_window_list(&old_windows);
    Ok(())
}

/// 处理来自 `set_privacy_curtain` 的显式 `Apply` 指令：
/// - 锁屏+熄屏直接武装为待激活态（`Ok(())`）；
/// - 其余优先尝试在 `Default` 桌面建窗（解锁 0 ms 零闪屏），遇无物理屏或锁屏态瞬态失败时平滑转入待激活态（`Ok(())`）；
/// - 仅在已解锁桌面下遭遇真实 `Win32` 失败时严格 fail-closed 返回 `Err`。
fn apply_explicit_on_ui_thread(visual: CurtainVisual) -> Result<(), String> {
    let (ctrl_hwnd, wts_registered) = THREAD_STATE.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|st| (st.ctrl_hwnd, st.wts_registered))
            .unwrap_or((HWND::default(), false))
    });
    let locked_before = crate::power::is_secure_desktop_or_locked_fresh();
    let display_asleep = crate::power::display_is_asleep();
    if should_defer_before_create(locked_before, display_asleep) {
        take_and_destroy_windows();
        THREAD_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                st.visual = Some(visual);
                st.arm.on_explicit_apply_deferred_asleep();
            }
        });
        sync_deferred_timer(ctrl_hwnd, true);
        tracing::info!(
            "[privacy-curtain] 当前处于锁屏且显示器熄屏，幕布已武装为待激活态，解锁亮屏后自动展示"
        );
        return Ok(());
    }

    match try_sync_windows_on_ui_thread(visual.clone()) {
        Ok(()) => {
            let locked_now = locked_before || crate::power::is_secure_desktop_or_locked_fresh();
            let keep_timer = THREAD_STATE.with(|cell| {
                cell.borrow_mut()
                    .as_mut()
                    .is_some_and(|st| st.arm.on_apply_success(locked_now, wts_registered))
            });
            sync_deferred_timer(ctrl_hwnd, keep_timer);
            Ok(())
        }
        Err(err) => {
            let locked_now = locked_before || crate::power::is_secure_desktop_or_locked_fresh();
            take_and_destroy_windows();
            let action = THREAD_STATE.with(|cell| {
                let mut guard = cell.borrow_mut();
                match guard.as_mut() {
                    Some(st) => {
                        let act = st.arm.on_explicit_apply_failure(err, locked_now);
                        if matches!(act, ExplicitApplyFailureAction::DeferOk) {
                            st.visual = Some(visual);
                        } else {
                            st.visual = None;
                        }
                        act
                    }
                    None => {
                        ExplicitApplyFailureAction::FailClosed("防窥幕布线程状态已失效".to_string())
                    }
                }
            });
            match action {
                ExplicitApplyFailureAction::DeferOk => {
                    sync_deferred_timer(ctrl_hwnd, true);
                    tracing::info!(
                        "[privacy-curtain] 当前处于锁屏/安全桌面或暂无物理显示器，幕布已武装为待激活态，恢复后自动展示"
                    );
                    Ok(())
                }
                ExplicitApplyFailureAction::FailClosed(msg) => {
                    sync_deferred_timer(ctrl_hwnd, false);
                    Err(msg)
                }
            }
        }
    }
}

/// 后台恢复统一入口（解锁事件 / `TIMER_DEFERRED_ARM` / `WM_DISPLAYCHANGE`）。
fn reconcile_background_on_ui_thread(source: BackgroundRecoverySource) {
    let (visual_opt, ctrl_hwnd, wts_registered) = THREAD_STATE.with(|cell| {
        let guard = cell.borrow();
        match guard.as_ref() {
            Some(st) => (st.visual.clone(), st.ctrl_hwnd, st.wts_registered),
            None => (None, HWND::default(), false),
        }
    });
    let Some(visual) = visual_opt else {
        sync_deferred_timer(ctrl_hwnd, false);
        return;
    };
    if matches!(source, BackgroundRecoverySource::UnlockEvent) {
        THREAD_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                st.arm.on_session_unlock_event();
            }
        });
    }

    let locked = crate::power::is_secure_desktop_or_locked_fresh();
    let display_asleep = crate::power::display_is_asleep();
    if should_defer_before_create(locked, display_asleep) {
        take_and_destroy_windows();
        let _ = THREAD_STATE.with(|cell| {
            cell.borrow_mut().as_mut().map(|st| {
                st.arm
                    .on_background_recovery_failure(&ApplyError::NoPhysicalMonitors, true, source)
            })
        });
        sync_deferred_timer(ctrl_hwnd, true);
        return;
    }

    match try_sync_windows_on_ui_thread(visual) {
        Ok(()) => {
            let locked_now = locked || crate::power::is_secure_desktop_or_locked_fresh();
            let keep_timer = THREAD_STATE.with(|cell| {
                cell.borrow_mut()
                    .as_mut()
                    .is_some_and(|st| st.arm.on_apply_success(locked_now, wts_registered))
            });
            sync_deferred_timer(ctrl_hwnd, keep_timer);
        }
        Err(err) => {
            let locked_now = locked || crate::power::is_secure_desktop_or_locked_fresh();
            take_and_destroy_windows();
            let action = THREAD_STATE.with(|cell| {
                let mut guard = cell.borrow_mut();
                guard.as_mut().map(|st| {
                    let act = st
                        .arm
                        .on_background_recovery_failure(&err, locked_now, source);
                    if matches!(act, BackgroundRecoveryFailureAction::FailClosedClearVisual) {
                        st.visual = None;
                    }
                    act
                })
            });
            match action {
                Some(BackgroundRecoveryFailureAction::DeferKeepTimer) => {
                    sync_deferred_timer(ctrl_hwnd, true);
                }
                Some(BackgroundRecoveryFailureAction::StopTimerKeepVisual) => {
                    sync_deferred_timer(ctrl_hwnd, false);
                    tracing::info!(
                        "[privacy-curtain] 解锁后 5s 内未检测到物理显示器，已停表回归 0 Hz（保留视觉配置，物理屏热插拔时自动覆盖）"
                    );
                }
                Some(BackgroundRecoveryFailureAction::FailClosedClearVisual) => {
                    sync_deferred_timer(ctrl_hwnd, false);
                    let detail = match err {
                        ApplyError::NoPhysicalMonitors => "未检测到可用物理显示器",
                        ApplyError::Win32(ref msg) => msg.as_str(),
                    };
                    tracing::warn!(
                        "[privacy-curtain] 已解锁恢复防窥幕布重试耗尽（fail-closed 已清理）：{detail}"
                    );
                }
                None => {
                    sync_deferred_timer(ctrl_hwnd, false);
                }
            }
        }
    }
}

/// 解锁/控制台重连通知处理：已有窗且拓扑与亲和性完好时直接置顶重绘，否则走后台重建恢复。
fn reinforce_topmost_on_unlock() {
    let (has_visual, deferred_pending, windows_copy, ctrl_hwnd, wts_registered) = THREAD_STATE
        .with(|cell| {
            let guard = cell.borrow();
            match guard.as_ref() {
                Some(st) => (
                    st.visual.is_some(),
                    st.arm.deferred_pending,
                    st.windows.clone(),
                    st.ctrl_hwnd,
                    st.wts_registered,
                ),
                None => (false, false, Vec::new(), HWND::default(), false),
            }
        });
    if !has_visual {
        sync_deferred_timer(ctrl_hwnd, false);
        return;
    }
    let rects = enumerate_monitor_rects();
    if !deferred_pending
        && rects_match_existing(&windows_copy, &rects)
        && all_windows_exclude_from_capture(&windows_copy)
    {
        let locked_now = crate::power::is_secure_desktop_or_locked_fresh();
        let keep_timer = THREAD_STATE.with(|cell| {
            cell.borrow_mut()
                .as_mut()
                .is_some_and(|st| st.arm.on_apply_success(locked_now, wts_registered))
        });
        sync_deferred_timer(ctrl_hwnd, keep_timer);
        show_and_topmost_windows(&windows_copy);
    } else {
        reconcile_background_on_ui_thread(BackgroundRecoverySource::UnlockEvent);
    }
}

/// 响应 `TIMER_DEFERRED_ARM` 单拍：锁屏态静默等待，解锁后按状态机执行置顶重绘或建窗重试。
fn on_deferred_timer_tick_on_ui_thread(hwnd: HWND) {
    let (has_visual, has_windows, arm_snapshot) = THREAD_STATE.with(|cell| {
        let guard = cell.borrow();
        match guard.as_ref() {
            Some(st) => (st.visual.is_some(), !st.windows.is_empty(), st.arm),
            None => (false, false, CurtainArmState::default()),
        }
    });
    let locked = crate::power::is_secure_desktop_or_locked_fresh();
    match arm_snapshot.on_deferred_timer_tick(has_visual, has_windows, locked) {
        CurtainTimerAction::StopTimer => sync_deferred_timer(hwnd, false),
        CurtainTimerAction::WaitLocked => {}
        CurtainTimerAction::ReinforceUnlocked => reinforce_topmost_on_unlock(),
        CurtainTimerAction::RetryCreateUnlocked => {
            reconcile_background_on_ui_thread(BackgroundRecoverySource::DeferredTimer);
        }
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
                let res = apply_explicit_on_ui_thread(visual);
                let _ = reply.send(res);
            }
            CurtainCmd::Shutdown { reply } => {
                let (old_windows, ctrl_hwnd, wts_reg, rt_id) = THREAD_STATE.with(|cell| {
                    let mut guard = cell.borrow_mut();
                    if let Some(st) = guard.as_mut() {
                        st.visual = None;
                        st.deferred_timer_active = false;
                        st.arm.reset();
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
                if !ctrl_hwnd.0.is_null() {
                    unsafe {
                        let _ = KillTimer(ctrl_hwnd, TIMER_REBUILD_DISPLAYS);
                        let _ = KillTimer(ctrl_hwnd, TIMER_DEFERRED_ARM);
                    }
                }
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
            reconcile_background_on_ui_thread(BackgroundRecoverySource::DisplayChange);
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_DEFERRED_ARM => {
            on_deferred_timer_tick_on_ui_thread(hwnd);
            LRESULT(0)
        }
        WM_WTSSESSION_CHANGE
            if matches!(
                wparam.0 as u32,
                WTS_SESSION_UNLOCK | WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT
            ) =>
        {
            reinforce_topmost_on_unlock();
            LRESULT(0)
        }
        WM_CLOSE => {
            let (old_windows, wts_reg, rt_id) = THREAD_STATE.with(|cell| {
                let mut guard = cell.borrow_mut();
                if let Some(st) = guard.as_mut() {
                    st.visual = None;
                    st.deferred_timer_active = false;
                    st.arm.reset();
                    let wts = std::mem::replace(&mut st.wts_registered, false);
                    (std::mem::take(&mut st.windows), wts, Some(st.runtime_id))
                } else {
                    (Vec::new(), false, None)
                }
            });
            let _ = KillTimer(hwnd, TIMER_REBUILD_DISPLAYS);
            let _ = KillTimer(hwnd, TIMER_DEFERRED_ARM);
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
            let _ = KillTimer(hwnd, TIMER_DEFERRED_ARM);
            THREAD_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.deferred_timer_active = false;
                    st.arm.reset();
                }
            });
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

#[cfg(test)]
#[path = "privacy_curtain_tests.rs"]
mod tests;
