//! Windows 单应用窗口可靠抬窗、自顶向下 Z 序遮挡检测与防误击输入状态机。
//!
//! 关键工程与安全不变量：
//! - **零卡死**：跨线程 `AttachThreadInput` / 同步 Z 序调整前必须通过 `SendMessageTimeoutW(WM_NULL, 10ms)`
//!   实时活性检验，严禁依赖 5 秒盲区的裸 `IsHungAppWindow` 或调用同步 `BringWindowToTop`；
//! - **零置顶污染**：三层分级抬窗，99% 场景仅用 `HWND_TOP`；Tier 3 仅在被非置顶跨进程窗压住且目标窗自身非置顶时
//!   同步保序瞬切 `TOPMOST -> NOTOPMOST` 并配 RAII `TransientTopmostGuard` 兜底回收；
//! - **防窥幕布 Fail-Closed**：遇透明点击穿透层改用 `GetTopWindow(None)` 沿 `GW_HWNDNEXT` 自顶向下最多 4096 步扫描，
//!   超限 Fail-Closed 拦截，杜绝防窥幕布开启时放行点击误击提权任务管理器；
//! - **零卡键 / 零半截组合键**：已在 `WindowHeldRouterState` 处于按下态的键鼠绝不入抑制表，抑制修饰键期间同步抑制非修饰键；
//! - **零主循环阻塞风暴**：同一不可抬升遮挡源/前景源进入 `250ms` 冷却期，冷却期内 0ms 快速拦截。

#![allow(unsafe_code)] // Win32 窗口 Z 序 / 焦点 / DWM / 活性探测 FFI 边界

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::mem::size_of;
use std::thread;
use std::time::{Duration, Instant};

use rc_input::MouseButton;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, FindWindowExW, GetAncestor, GetClassNameW, GetForegroundWindow,
    GetLastActivePopup, GetLayeredWindowAttributes, GetSystemMetrics, GetTopWindow, GetWindow,
    GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsHungAppWindow, IsIconic, IsWindow,
    IsWindowVisible, SendMessageTimeoutW, SetForegroundWindow, SetWindowPos, ShowWindowAsync,
    WindowFromPoint, GA_ROOT, GWL_EXSTYLE, GWL_STYLE, GW_HWNDNEXT, GW_OWNER, HWND_NOTOPMOST,
    HWND_TOP, HWND_TOPMOST, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, SMTO_ABORTIFHUNG,
    SMTO_BLOCK, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSENDCHANGING, SWP_NOSIZE, SW_RESTORE,
    WM_NULL, WS_CAPTION, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};

use super::catalog::process_exe_path;
use super::input_router::{button_mask, hwnd_from_id, is_lock_key_scancode, is_modifier_scancode};

/// 不可抬升遮挡源 / 前景源的抬窗失败冷却时长（避免持续遮挡连发输入阻塞 `HostSession::tick`）。
pub(crate) const RAISE_FAILURE_COOLDOWN: Duration = Duration::from_millis(250);
/// 节流告警最小输出间隔（2 秒，防日志风暴）。
pub(crate) const OCCLUSION_WARN_INTERVAL: Duration = Duration::from_secs(2);
/// 单窗最大记录的被抑制键盘扫描码数（与 `WindowHeldInputs` 上限对称）。
const MAX_SUPPRESSED_KEYS: usize = 128;
/// 窗口活性实时探测超时（毫秒，取代 5 秒盲区的 `IsHungAppWindow`）。
const WINDOW_RESPONSIVE_TIMEOUT_MS: u32 = 10;
/// 沿 `GW_OWNER` 链路追溯上限（防异常环链）。
const MAX_OWNER_CHAIN_DEPTH: usize = 8;
/// 自顶向下穿透层扫描步数上限（覆盖 Win10/11 400+ 隐藏系统窗，超限 Fail-Closed）。
const MAX_TOPDOWN_Z_SCAN_STEPS: usize = 4096;
/// 鼠标点击遮挡复核步长序列（首次 `yield_now` + `[4, 6, 10]ms`，总耗时上限 20ms）。
pub(crate) const MOUSE_RAISE_RETRY_DELAYS_MS: [u64; 3] = [4, 6, 10];
/// 键盘/文本聚焦复核步长序列（首次 `yield_now` + `[5, 10]ms`，总耗时上限 15ms）。
pub(crate) const KEY_FOCUS_RETRY_DELAYS_MS: [u64; 2] = [5, 10];
/// Win10/11 8px 圆角及 7px 透明缩放边容错带宽度（像素）。
const EDGE_CORNER_TOLERANCE_PX: i32 = 10;
/// 未知遮挡源 / 无前景窗口的冷却非零哨兵（杜绝 `source_raw == 0` 绕过 250ms 冷却）。
pub(crate) const UNKNOWN_COOLDOWN_SOURCE: usize = usize::MAX;
/// 最小化窗口异步恢复失败的冷却非零哨兵。
pub(crate) const ICONIC_RESTORE_SOURCE: usize = usize::MAX - 1;
/// `"Windows.UI.Core.CoreWindow\0"` UTF-16 零分配静态常量。
const UWP_CORE_WINDOW_CLASS_UTF16: &[u16] = &[
    b'W' as u16,
    b'i' as u16,
    b'n' as u16,
    b'd' as u16,
    b'o' as u16,
    b'w' as u16,
    b's' as u16,
    b'.' as u16,
    b'U' as u16,
    b'I' as u16,
    b'.' as u16,
    b'C' as u16,
    b'o' as u16,
    b'r' as u16,
    b'e' as u16,
    b'.' as u16,
    b'C' as u16,
    b'o' as u16,
    b'r' as u16,
    b'e' as u16,
    b'W' as u16,
    b'i' as u16,
    b'n' as u16,
    b'd' as u16,
    b'o' as u16,
    b'w' as u16,
    0,
];

/// 将窗口物理边界 `(bx, by, bw, bh)` 转换为传给 `InputBridge::set_screen_bounds` 的安全闭区间跨度：
/// `display_probe::map_to_physical` 按 `origin + (x / 65535.0) * width` 映射，
/// 传入 `bw.saturating_sub(1).max(1)` 使 `x = 0..=65535` 精确落在 `[bx, bx + bw - 1]`，
/// 彻底消除 `x = 65535` 越界 1px 打到紧贴右/下边缘相邻窗口的 off-by-one（零改 `rc-input-win` 全屏逻辑）。
#[inline]
pub(crate) fn effective_window_bridge_bounds(
    bx: f64,
    by: f64,
    bw: u32,
    bh: u32,
) -> (f64, f64, u32, u32) {
    (
        bx,
        by,
        bw.saturating_sub(1).max(1),
        bh.saturating_sub(1).max(1),
    )
}

/// 当窗口宽或高退化为 1px 时将对应归一化坐标钳制为 `0`，保证 `map_to_physical` 严格落在 `bx`/`by`。
#[inline]
pub(crate) fn clamp_norm_for_window(nx: u16, ny: u16, bw: u32, bh: u32) -> (u16, u16) {
    (if bw <= 1 { 0 } else { nx }, if bh <= 1 { 0 } else { ny })
}

/// 与 `rc-input-win::display_probe::map_to_physical` 比特级一致的窗口归一化坐标反算（支持负坐标副屏）。
#[inline]
pub(crate) fn window_norm_to_physical(
    bx: f64,
    by: f64,
    bw: u32,
    bh: u32,
    nx: u16,
    ny: u16,
) -> (i32, i32) {
    let (cnx, cny) = clamp_norm_for_window(nx, ny, bw, bh);
    let (_, _, eff_w, eff_h) = effective_window_bridge_bounds(bx, by, bw, bh);
    let px = bx + (f64::from(cnx) / 65535.0) * f64::from(eff_w);
    let py = by + (f64::from(cny) / 65535.0) * f64::from(eff_h);
    (px.round() as i32, py.round() as i32)
}

/// 目标点击/滚轮坐标在当前 Z 序中的遮挡分类结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PointOcclusion {
    /// 直接命中目标窗口本身（含其子控件、UWP CoreWindow 或圆角透明边穿透至纯桌面）。
    TargetWindow,
    /// 命中同应用合法浮层（菜单/下拉/Owned 弹窗/模态框/UWP 浮层/当前前景输入法候选框）——绝不抬主窗、直接放行。
    SameAppOverlay,
    /// 目标点落在虚拟桌面之外或被屏幕边界裁切（严禁放行让 `SendInput` 钳制到屏幕边缘误击任务栏/邻窗）。
    OffScreen,
    /// 被同应用的另一个独立主窗口（含无边框 `WS_POPUP` 主窗）遮挡。
    OccludedBySameAppSibling {
        /// 遮挡窗口原始句柄整数值（用于冷却源比对与日志）。
        occluder_hwnd_raw: usize,
        /// 遮挡窗口自身是否带 `WS_EX_TOPMOST`。
        occluder_is_topmost: bool,
    },
    /// 被其他进程窗口遮挡。
    OccludedByOtherProcess {
        /// 遮挡窗口原始句柄整数值（用于冷却源比对与日志）。
        occluder_hwnd_raw: usize,
        /// 遮挡窗口所属进程 PID（用于日志排障）。
        occluder_pid: u32,
        /// 遮挡窗口自身是否带 `WS_EX_TOPMOST`。
        occluder_is_topmost: bool,
    },
}

/// 纯逻辑顶层窗口归属分类输入（脱离 Win32 FFI 便于全分支单元测试）。
#[derive(Debug, Clone)]
pub(crate) struct TopWindowProbeInput {
    /// 目标窗口是否与命中的顶层根窗口相同。
    pub is_target_hwnd: bool,
    /// 命中的顶层根窗口原始句柄整数值。
    pub root_hwnd_raw: usize,
    /// 目标窗口所属进程 PID。
    pub target_pid: u32,
    /// 若目标窗口为 `ApplicationFrameHost.exe` 外壳，则为内嵌 `CoreWindow` 真实 UWP 进程 PID。
    pub target_uwp_child_pid: Option<u32>,
    /// 命中的顶层根窗口所属进程 PID。
    pub root_pid: u32,
    /// 沿 `GW_OWNER` 链（最多 8 步）是否归属目标窗口或同源 PID。
    pub is_owned_by_target: bool,
    /// `GetLastActivePopup(target_hwnd) == root_hwnd`（精准识别模态对话框）。
    pub is_last_active_popup: bool,
    /// 目标应用当前是否持有系统前景焦点（用于限定现代 IME 候选框白名单）。
    pub foreground_owned_by_target: bool,
    /// 命中顶层根窗口 `GWL_STYLE`。
    pub root_style: u32,
    /// 命中顶层根窗口 `GWL_EXSTYLE`。
    pub root_ex_style: u32,
    /// 命中顶层根窗口类名。
    pub root_class_name: String,
    /// 命中顶层根窗口进程可执行文件基名（小写，例如 `"textinputhost.exe"`）。
    pub root_exe_basename_lower: Option<String>,
}

fn is_standard_overlay_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "#32768"
            | "ComboLBox"
            | "tooltips_class32"
            | "#32770"
            | "SysShadow"
            | "Xaml_WindowedPopupClass"
            | "PopupHost"
            | "IME"
            | "MSCTFIME UI"
    )
}

fn is_known_ime_host_exe(basename_lower: &str) -> bool {
    matches!(
        basename_lower,
        "textinputhost.exe"
            | "windowsinternal.composableshell.experiences.textinput.inputapp.exe"
            | "inputapp.exe"
            | "ctfmon.exe"
    )
}

fn is_same_app_pid(pid: u32, target_pid: u32, target_uwp_child_pid: Option<u32>) -> bool {
    pid != 0 && (pid == target_pid || target_uwp_child_pid == Some(pid))
}

/// 纯逻辑判定命中顶层根窗口与目标窗口的遮挡归属关系。
pub(crate) fn classify_top_window(input: &TopWindowProbeInput) -> PointOcclusion {
    if input.is_target_hwnd {
        return PointOcclusion::TargetWindow;
    }

    let is_topmost = (input.root_ex_style & WS_EX_TOPMOST.0) != 0;
    let is_noactivate = (input.root_ex_style & WS_EX_NOACTIVATE.0) != 0;
    let is_app_window = (input.root_ex_style & WS_EX_APPWINDOW.0) != 0;
    let is_tool_window = (input.root_ex_style & WS_EX_TOOLWINDOW.0) != 0;

    // 1) Owned 链（文件框/子对话框/模态弹窗）或精准模态弹窗（GetLastActivePopup）直接归属同应用浮层。
    if input.is_owned_by_target || input.is_last_active_popup {
        return PointOcclusion::SameAppOverlay;
    }

    // 2) Win10/11 现代中文/日韩 IME 候选框（独立进程 TextInputHost.exe / InputApp.exe / ctfmon.exe）：
    //    仅当目标应用当前持有前景焦点且候选框带 WS_EX_NOACTIVATE 时放行，绝不放宽非前景遮挡场景。
    if input.foreground_owned_by_target && is_noactivate {
        let exe_is_ime = input
            .root_exe_basename_lower
            .as_deref()
            .is_some_and(is_known_ime_host_exe);
        let class_is_ime = matches!(input.root_class_name.as_str(), "IME" | "MSCTFIME UI");
        if exe_is_ime || class_is_ime {
            return PointOcclusion::SameAppOverlay;
        }
    }

    // 3) 同源进程（含 UWP ApplicationFrameHost 内嵌 CoreWindow 真实 PID）：
    //    严格区分瞬态浮层（菜单/下拉/工具浮窗）与独立无边框主窗（WS_POPUP && !WS_CAPTION 但带主窗标志）。
    if is_same_app_pid(input.root_pid, input.target_pid, input.target_uwp_child_pid) {
        let is_transient_popup_without_main_flags = (input.root_style & WS_POPUP.0) != 0
            && (input.root_style & WS_CAPTION.0) == 0
            && !is_app_window
            && (input.root_style & (WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_SYSMENU.0)) == 0;
        let is_overlay = is_standard_overlay_class(&input.root_class_name)
            || ((is_tool_window || is_noactivate) && !is_app_window)
            || is_transient_popup_without_main_flags;
        if is_overlay {
            return PointOcclusion::SameAppOverlay;
        }
        return PointOcclusion::OccludedBySameAppSibling {
            occluder_hwnd_raw: input.root_hwnd_raw,
            occluder_is_topmost: is_topmost,
        };
    }

    PointOcclusion::OccludedByOtherProcess {
        occluder_hwnd_raw: input.root_hwnd_raw,
        occluder_pid: input.root_pid,
        occluder_is_topmost: is_topmost,
    }
}

/// 追踪正在执行 Tier 3 瞬切 TOPMOST 的窗口集合，防止同窗重入误把瞬态 TOPMOST 当原置顶属性保留。
#[derive(Debug, Default)]
pub(crate) struct FocusLiftTracker {
    transient_topmost_in_flight: HashSet<usize>,
}

impl FocusLiftTracker {
    pub(crate) fn is_transient_in_flight(&self, hwnd_raw: usize) -> bool {
        self.transient_topmost_in_flight.contains(&hwnd_raw)
    }

    pub(crate) fn enter_transient(&mut self, hwnd_raw: usize) {
        self.transient_topmost_in_flight.insert(hwnd_raw);
    }

    pub(crate) fn leave_transient(&mut self, hwnd_raw: usize) {
        self.transient_topmost_in_flight.remove(&hwnd_raw);
    }

    pub(crate) fn clear(&mut self) {
        self.transient_topmost_in_flight.clear();
    }
}

/// 单应用输入路由器遮挡/焦点拦截纯内存状态（完全脱离 Win32 可独立单测）。
#[derive(Debug, Default)]
pub(crate) struct WindowOcclusionInputState {
    last_norm_pos: HashMap<u32, (u16, u16)>,
    suppressed_mouse_downs: HashMap<u32, u8>,
    suppressed_key_downs: HashMap<u32, Vec<u16>>,
    mouse_raise_cooldown: HashMap<u32, (usize, Instant)>,
    key_focus_cooldown: HashMap<u32, (usize, Instant)>,
    last_warn_at: Option<Instant>,
}

impl WindowOcclusionInputState {
    /// 记录指定窗口最新收到的归一化指针坐标。
    pub(crate) fn record_norm_pos(&mut self, window_id: u32, x: u16, y: u16) {
        if window_id != 0 {
            self.last_norm_pos.insert(window_id, (x, y));
        }
    }

    /// 读取指定窗口最近一次记录的归一化指针坐标。
    pub(crate) fn last_norm_pos(&self, window_id: u32) -> Option<(u16, u16)> {
        self.last_norm_pos.get(&window_id).copied()
    }

    /// 检查鼠标遮挡源 `(window_id, source_raw)` 是否仍处于 250ms 不可抬升冷却期。
    pub(crate) fn is_mouse_in_cooldown(
        &self,
        window_id: u32,
        source_raw: usize,
        now: Instant,
    ) -> bool {
        if window_id == 0 || source_raw == 0 {
            return false;
        }
        self.mouse_raise_cooldown
            .get(&window_id)
            .is_some_and(|&(prev_src, at)| {
                prev_src == source_raw && now.saturating_duration_since(at) < RAISE_FAILURE_COOLDOWN
            })
    }

    /// 登记指定窗口针对某个不可抬升鼠标遮挡源的冷却时间。
    pub(crate) fn record_mouse_cooldown(
        &mut self,
        window_id: u32,
        source_raw: usize,
        now: Instant,
    ) {
        if window_id != 0 && source_raw != 0 {
            self.mouse_raise_cooldown
                .insert(window_id, (source_raw, now));
        }
    }

    /// 清除指定窗口的鼠标抬窗失败冷却。
    pub(crate) fn clear_mouse_cooldown(&mut self, window_id: u32) {
        self.mouse_raise_cooldown.remove(&window_id);
    }

    /// 检查键盘/文本前景源 `(window_id, source_raw)` 是否仍处于 250ms 聚焦失败冷却期。
    pub(crate) fn is_key_in_cooldown(
        &self,
        window_id: u32,
        source_raw: usize,
        now: Instant,
    ) -> bool {
        if window_id == 0 || source_raw == 0 {
            return false;
        }
        self.key_focus_cooldown
            .get(&window_id)
            .is_some_and(|&(prev_src, at)| {
                prev_src == source_raw && now.saturating_duration_since(at) < RAISE_FAILURE_COOLDOWN
            })
    }

    /// 登记指定窗口针对某个不可抢占前景源的键盘聚焦冷却时间。
    pub(crate) fn record_key_cooldown(&mut self, window_id: u32, source_raw: usize, now: Instant) {
        if window_id != 0 && source_raw != 0 {
            self.key_focus_cooldown.insert(window_id, (source_raw, now));
        }
    }

    /// 清除指定窗口的键盘聚焦失败冷却。
    pub(crate) fn clear_key_cooldown(&mut self, window_id: u32) {
        self.key_focus_cooldown.remove(&window_id);
    }

    /// 节流检查是否允许打印一条拦截告警（每 2 秒至多一次）。
    pub(crate) fn should_emit_warn(&mut self, now: Instant) -> bool {
        if self
            .last_warn_at
            .is_some_and(|prev| now.saturating_duration_since(prev) < OCCLUSION_WARN_INTERVAL)
        {
            return false;
        }
        self.last_warn_at = Some(now);
        true
    }

    /// 记录被拦截的鼠标按下（卡键铁律：若该键当前已在 OS 全局按下，绝不记入抑制表，保 `MouseUp` 放行）。
    pub(crate) fn note_suppressed_mouse_down(
        &mut self,
        window_id: u32,
        button: MouseButton,
        already_held_anywhere: bool,
    ) {
        if window_id == 0 || already_held_anywhere {
            return;
        }
        *self.suppressed_mouse_downs.entry(window_id).or_default() |= button_mask(button);
    }

    /// 成功放行一次鼠标按下前，清除同窗口同按键可能残留的旧抑制位。
    pub(crate) fn clear_suppressed_mouse_down(&mut self, window_id: u32, button: MouseButton) {
        if let Some(mask) = self.suppressed_mouse_downs.get_mut(&window_id) {
            *mask &= !button_mask(button);
            if *mask == 0 {
                self.suppressed_mouse_downs.remove(&window_id);
            }
        }
    }

    /// 收到鼠标松开事件：跨全部窗口清除该按键的抑制位并修剪空槽（与 `WindowHeldRouterState::observe` 对称），
    /// 仅当曾被抑制且未在 OS 全局按下时返回 `true`（吞掉孤儿松键）。
    pub(crate) fn take_suppressed_mouse_up(
        &mut self,
        button: MouseButton,
        currently_held_anywhere: bool,
    ) -> bool {
        let bit = button_mask(button);
        let mut was_suppressed = false;
        self.suppressed_mouse_downs.retain(|_, mask| {
            if (*mask & bit) != 0 {
                was_suppressed = true;
                *mask &= !bit;
            }
            *mask != 0
        });
        was_suppressed && !currently_held_anywhere
    }

    /// 当前窗口是否存在被抑制的修饰键（`Ctrl`/`Alt`/`Win`/`Shift`）——用于防半截组合键放出裸字符。
    pub(crate) fn has_suppressed_modifier(&self, window_id: u32) -> bool {
        self.suppressed_key_downs
            .get(&window_id)
            .is_some_and(|keys| keys.iter().any(|&sc| is_modifier_scancode(sc)))
    }

    /// 记录被拦截的键盘按下（卡键铁律：已在 OS 按下或锁存键绝不记入抑制表，且严格按 `scancode` 去重）。
    pub(crate) fn note_suppressed_key_down(
        &mut self,
        window_id: u32,
        scancode: u16,
        already_held_anywhere: bool,
    ) {
        if window_id == 0
            || scancode == 0
            || is_lock_key_scancode(scancode)
            || already_held_anywhere
        {
            return;
        }
        let keys = self.suppressed_key_downs.entry(window_id).or_default();
        if !keys.contains(&scancode) && keys.len() < MAX_SUPPRESSED_KEYS {
            keys.push(scancode);
        }
    }

    /// 成功放行一次键盘按下前，清除同窗口同扫描码可能残留的旧抑制记录。
    pub(crate) fn clear_suppressed_key_down(&mut self, window_id: u32, scancode: u16) {
        if let Some(keys) = self.suppressed_key_downs.get_mut(&window_id) {
            keys.retain(|&s| s != scancode);
            if keys.is_empty() {
                self.suppressed_key_downs.remove(&window_id);
            }
        }
    }

    /// 收到键盘松开事件：跨全部窗口清除该扫描码的抑制记录并修剪空槽（防止窗 A 按 Ctrl 被抑、窗 B 松 Ctrl 后
    /// 永久锁死窗 A 键盘），仅当曾被抑制且当前未在 OS 全局按下时返回 `true`（吞掉孤儿松键）。
    pub(crate) fn take_suppressed_key_up(
        &mut self,
        scancode: u16,
        currently_held_anywhere: bool,
    ) -> bool {
        if scancode == 0 || is_lock_key_scancode(scancode) {
            return false;
        }
        let mut was_suppressed = false;
        self.suppressed_key_downs.retain(|_, keys| {
            let before = keys.len();
            keys.retain(|&s| s != scancode);
            if keys.len() != before {
                was_suppressed = true;
            }
            !keys.is_empty()
        });
        was_suppressed && !currently_held_anywhere
    }

    /// 释放指定窗口的抑制与冷却状态（对应 `release_all_held_inputs(Some(wid))`，保留 `last_norm_pos`）。
    pub(crate) fn clear_window_transient(&mut self, window_id: u32) {
        self.suppressed_mouse_downs.remove(&window_id);
        self.suppressed_key_downs.remove(&window_id);
        self.mouse_raise_cooldown.remove(&window_id);
        self.key_focus_cooldown.remove(&window_id);
    }

    /// 彻底移除已关闭/退场窗口的全部状态（含 `last_norm_pos` 防 HWND 复用串态）。
    pub(crate) fn remove_window(&mut self, window_id: u32) {
        self.last_norm_pos.remove(&window_id);
        self.clear_window_transient(window_id);
    }

    /// 清空全部窗口状态（对应 `release_all_held_inputs(None)`）。
    pub(crate) fn clear_all(&mut self) {
        self.last_norm_pos.clear();
        self.suppressed_mouse_downs.clear();
        self.suppressed_key_downs.clear();
        self.mouse_raise_cooldown.clear();
        self.key_focus_cooldown.clear();
    }
}

/// RAII 线程输入队列附着守卫（保证作用域退出或提前返回时 100% 成对解绑）。
struct ThreadInputAttachGuard {
    from_tid: u32,
    to_tid: u32,
    attached: bool,
}

impl ThreadInputAttachGuard {
    fn attach(from_tid: u32, to_tid: u32) -> Self {
        let attached = if from_tid != 0 && to_tid != 0 && from_tid != to_tid {
            unsafe { AttachThreadInput(from_tid, to_tid, true) }.as_bool()
        } else {
            false
        };
        Self {
            from_tid,
            to_tid,
            attached,
        }
    }
}

impl Drop for ThreadInputAttachGuard {
    fn drop(&mut self) {
        if self.attached {
            let _ = unsafe { AttachThreadInput(self.from_tid, self.to_tid, false) };
            self.attached = false;
        }
    }
}

/// RAII Tier 3 瞬切 TOPMOST 兜底回收守卫（确保绝不把普通窗口永久卡死在系统置顶状态）。
struct TransientTopmostGuard<'a> {
    hwnd: HWND,
    hwnd_raw: usize,
    tracker: &'a mut FocusLiftTracker,
    armed: bool,
}

impl<'a> TransientTopmostGuard<'a> {
    fn arm(hwnd: HWND, tracker: &'a mut FocusLiftTracker) -> Self {
        let hwnd_raw = hwnd.0 as usize;
        tracker.enter_transient(hwnd_raw);
        Self {
            hwnd,
            hwnd_raw,
            tracker,
            armed: true,
        }
    }
}

impl Drop for TransientTopmostGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let sync_flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOSENDCHANGING;
            if let Err(err) =
                unsafe { SetWindowPos(self.hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, sync_flags) }
            {
                let async_flags = sync_flags | SWP_ASYNCWINDOWPOS;
                let _ = unsafe { SetWindowPos(self.hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, async_flags) };
                tracing::warn!(
                    hwnd_raw = self.hwnd_raw,
                    "[window-focus] 同步回收 HWND_NOTOPMOST 失败，已降级异步重试：{err}"
                );
            }
            self.armed = false;
        }
        self.tracker.leave_transient(self.hwnd_raw);
    }
}

/// 判断目标窗口当前是否已带 `WS_EX_TOPMOST` 置顶样式。
pub(crate) fn is_window_topmost(hwnd: HWND) -> bool {
    !hwnd.0.is_null()
        && (unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST.0) != 0
}

fn window_pid(hwnd: HWND) -> u32 {
    if hwnd.0.is_null() {
        return 0;
    }
    let mut pid = 0u32;
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid
}

fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())])
}

fn exe_basename_lower(pid: u32) -> Option<String> {
    let full = process_exe_path(pid)?;
    let name = full.rsplit(['\\', '/']).next().unwrap_or(full.as_str());
    (!name.is_empty()).then(|| name.to_ascii_lowercase())
}

/// 若 `hwnd` 是 UWP `ApplicationFrameHost.exe` 壳窗，提取其内嵌 `Windows.UI.Core.CoreWindow` 真实子进程 PID。
/// 先以 `GetClassNameW == "ApplicationFrameWindow"` 快速过滤，使 99.9% 非 UWP 窗口零 `OpenProcess`、零堆分配。
fn uwp_core_window_child_pid(hwnd: HWND, target_pid: u32) -> Option<u32> {
    if window_class_name(hwnd) != "ApplicationFrameWindow" {
        return None;
    }
    let child = unsafe {
        FindWindowExW(
            hwnd,
            HWND::default(),
            PCWSTR(UWP_CORE_WINDOW_CLASS_UTF16.as_ptr()),
            PCWSTR::null(),
        )
    }
    .ok()?;
    if child.0.is_null() {
        return None;
    }
    let child_pid = window_pid(child);
    (child_pid != 0 && child_pid != target_pid).then_some(child_pid)
}

fn is_owner_chain_related(
    mut cur: HWND,
    target_hwnd: HWND,
    target_pid: u32,
    target_uwp_child_pid: Option<u32>,
) -> bool {
    for _ in 0..MAX_OWNER_CHAIN_DEPTH {
        let Ok(owner) = (unsafe { GetWindow(cur, GW_OWNER) }) else {
            break;
        };
        if owner.0.is_null() || owner == cur {
            break;
        }
        if owner == target_hwnd {
            return true;
        }
        let owner_pid = window_pid(owner);
        if is_same_app_pid(owner_pid, target_pid, target_uwp_child_pid) {
            return true;
        }
        cur = owner;
    }
    false
}

/// 实时 10ms 探测目标窗口消息泵活性（取代 5 秒盲区的裸 `IsHungAppWindow`）。
pub(crate) fn is_window_responsive(hwnd: HWND) -> bool {
    if hwnd.0.is_null()
        || !unsafe { IsWindow(hwnd) }.as_bool()
        || unsafe { IsHungAppWindow(hwnd) }.as_bool()
    {
        return false;
    }
    let res = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            WINDOW_RESPONSIVE_TIMEOUT_MS,
            None,
        )
    };
    res.0 != 0
}

fn is_dwm_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    let res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    };
    res.is_ok() && cloaked != 0
}

fn is_click_through_window(hwnd: HWND) -> bool {
    let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    if (ex & (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0)) == (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) {
        return true;
    }
    if (ex & WS_EX_LAYERED.0) != 0 {
        let mut alpha = 255u8;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        if unsafe { GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)) }
            .is_ok()
            && (flags.0 & LWA_ALPHA.0) != 0
            && alpha == 0
        {
            return true;
        }
    }
    false
}

fn visible_frame_rect(hwnd: HWND) -> Option<RECT> {
    let mut ext = RECT::default();
    if unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut ext).cast::<c_void>(),
            size_of::<RECT>() as u32,
        )
    }
    .is_ok()
        && ext.right > ext.left
        && ext.bottom > ext.top
    {
        return Some(ext);
    }
    let mut raw = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut raw) }.is_ok()
        && raw.right > raw.left
        && raw.bottom > raw.top
    {
        return Some(raw);
    }
    None
}

#[inline]
fn rect_contains_point(r: RECT, px: i32, py: i32) -> bool {
    px >= r.left && px < r.right && py >= r.top && py < r.bottom
}

fn is_point_in_virtual_desktop(px: i32, py: i32) -> bool {
    let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    if vw <= 0 || vh <= 0 {
        return true;
    }
    px >= vx && px < vx.saturating_add(vw) && py >= vy && py < vy.saturating_add(vh)
}

fn is_foreground_owned_by_target_with_uwp(
    target_hwnd: HWND,
    target_pid: u32,
    target_uwp_child_pid: Option<u32>,
) -> bool {
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() {
        return false;
    }
    if fg == target_hwnd {
        return true;
    }
    let fg_pid = window_pid(fg);
    if is_same_app_pid(fg_pid, target_pid, target_uwp_child_pid) {
        return true;
    }
    is_owner_chain_related(fg, target_hwnd, target_pid, target_uwp_child_pid)
}

/// 判断当前系统前景窗口是否归属目标窗口（同 HWND、同源 PID 含 UWP CoreWindow、或 `GW_OWNER` 链关联）。
pub(crate) fn is_foreground_owned_by_target(target_hwnd: HWND) -> bool {
    if target_hwnd.0.is_null() || !unsafe { IsWindow(target_hwnd) }.as_bool() {
        return false;
    }
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() {
        return false;
    }
    if fg == target_hwnd {
        return true;
    }
    let target_pid = window_pid(target_hwnd);
    let target_uwp_child_pid = uwp_core_window_child_pid(target_hwnd, target_pid);
    is_foreground_owned_by_target_with_uwp(target_hwnd, target_pid, target_uwp_child_pid)
}

/// 当 `WindowFromPoint` 命中透明点击穿透层（如物理防窥幕布）时，从 Z 序最顶层自顶向下最多扫描 4096 步定位真实遮挡窗。
/// 先用极快的 `GetWindowRect` 粗框预过滤（`DWMWA_EXTENDED_FRAME_BOUNDS` 必为其子集），砍掉 >95% DWM ALPC IPC；
/// 返回 `Ok(None)` 表示已抵达 `target_hwnd` 且上方无实心遮挡窗；返回 `Err(())` 表示超步数上限（Fail-Closed）。
fn scan_topdown_occluder(px: i32, py: i32, target_hwnd: HWND) -> Result<Option<HWND>, ()> {
    let Ok(mut cur) = (unsafe { GetTopWindow(HWND::default()) }) else {
        return Err(());
    };
    let mut visited = HashSet::with_capacity(64);
    for _ in 0..MAX_TOPDOWN_Z_SCAN_STEPS {
        if cur.0.is_null() {
            return Err(());
        }
        if cur == target_hwnd {
            return Ok(None);
        }
        if !visited.insert(cur.0 as usize) {
            return Err(());
        }
        if unsafe { IsWindowVisible(cur) }.as_bool() && !unsafe { IsIconic(cur) }.as_bool() {
            let mut raw = RECT::default();
            if unsafe { GetWindowRect(cur, &mut raw) }.is_ok()
                && rect_contains_point(raw, px, py)
                && !is_click_through_window(cur)
                && !is_dwm_cloaked(cur)
                && visible_frame_rect(cur).is_some_and(|r| rect_contains_point(r, px, py))
            {
                return Ok(Some(cur));
            }
        }
        match unsafe { GetWindow(cur, GW_HWNDNEXT) } {
            Ok(next) if !next.0.is_null() => cur = next,
            _ => return Err(()),
        }
    }
    Err(())
}

/// 探测屏幕物理坐标 `(px, py)` 处目标窗口是否被遮挡（含防窥幕布穿透自顶向下 Fail-Closed 扫描与纯桌面圆角容错）。
pub(crate) fn probe_point_occlusion(px: i32, py: i32, target_hwnd: HWND) -> PointOcclusion {
    if target_hwnd.0.is_null()
        || !unsafe { IsWindow(target_hwnd) }.as_bool()
        || !unsafe { IsWindowVisible(target_hwnd) }.as_bool()
        || unsafe { IsIconic(target_hwnd) }.as_bool()
        || is_dwm_cloaked(target_hwnd)
    {
        return PointOcclusion::OffScreen;
    }
    if !is_point_in_virtual_desktop(px, py) {
        return PointOcclusion::OffScreen;
    }

    let hit = unsafe { WindowFromPoint(POINT { x: px, y: py }) };
    if hit.0.is_null() {
        return PointOcclusion::OffScreen;
    }
    let root_raw = unsafe { GetAncestor(hit, GA_ROOT) };
    let mut root = if root_raw.0.is_null() { hit } else { root_raw };
    if root == target_hwnd {
        return PointOcclusion::TargetWindow;
    }

    if is_click_through_window(root) {
        match scan_topdown_occluder(px, py, target_hwnd) {
            Ok(None) => return PointOcclusion::TargetWindow,
            Ok(Some(real_occluder)) => root = real_occluder,
            Err(()) => {
                return PointOcclusion::OccludedByOtherProcess {
                    occluder_hwnd_raw: UNKNOWN_COOLDOWN_SOURCE,
                    occluder_pid: 0,
                    occluder_is_topmost: false,
                };
            }
        }
    }

    let root_class_name = window_class_name(root);

    // Win10/11 7px 透明缩放边框与 Win11 8px 圆角带容错：
    // 严格仅当命中纯桌面背景（Progman/WorkerW）且处于目标窗外框边缘/圆角带内、并且向可视区内缩 1px（w>=3 && h>=3 安全校验）
    // 命中目标窗自身时才放行；绝不因相邻像素属于目标窗而放行任何真实应用窗口（防任务管理器/分屏邻窗边缘误击）。
    if matches!(root_class_name.as_str(), "Progman" | "WorkerW") {
        if let Some(ext) = visible_frame_rect(target_hwnd) {
            let near_edge_or_outside_ext = !rect_contains_point(ext, px, py)
                || px - ext.left < EDGE_CORNER_TOLERANCE_PX
                || ext.right - 1 - px < EDGE_CORNER_TOLERANCE_PX
                || py - ext.top < EDGE_CORNER_TOLERANCE_PX
                || ext.bottom - 1 - py < EDGE_CORNER_TOLERANCE_PX;
            if near_edge_or_outside_ext && ext.right - ext.left >= 3 && ext.bottom - ext.top >= 3 {
                let inset_x = px.clamp(ext.left + 1, ext.right - 2);
                let inset_y = py.clamp(ext.top + 1, ext.bottom - 2);
                let inner_hit = unsafe {
                    WindowFromPoint(POINT {
                        x: inset_x,
                        y: inset_y,
                    })
                };
                if !inner_hit.0.is_null() {
                    let inner_root = unsafe { GetAncestor(inner_hit, GA_ROOT) };
                    let inner_top = if inner_root.0.is_null() {
                        inner_hit
                    } else {
                        inner_root
                    };
                    if inner_top == target_hwnd
                        || (is_click_through_window(inner_top)
                            && matches!(
                                scan_topdown_occluder(inset_x, inset_y, target_hwnd),
                                Ok(None)
                            ))
                    {
                        return PointOcclusion::TargetWindow;
                    }
                }
            }
        }
    }

    let target_pid = window_pid(target_hwnd);
    let target_uwp_child_pid = uwp_core_window_child_pid(target_hwnd, target_pid);
    let root_pid = window_pid(root);
    let is_owned_by_target =
        is_owner_chain_related(root, target_hwnd, target_pid, target_uwp_child_pid);
    let last_popup = unsafe { GetLastActivePopup(target_hwnd) };
    let is_last_active_popup =
        !last_popup.0.is_null() && last_popup != target_hwnd && last_popup == root;
    let fg_owned =
        is_foreground_owned_by_target_with_uwp(target_hwnd, target_pid, target_uwp_child_pid);
    let root_style = unsafe { GetWindowLongW(root, GWL_STYLE) } as u32;
    let root_ex_style = unsafe { GetWindowLongW(root, GWL_EXSTYLE) } as u32;
    // 仅当前景归属目标应用且命中的跨进程顶层窗带 WS_EX_NOACTIVATE 时才懒加载 exe 基名，
    // 消除常规被遮挡 MouseMove 60-120Hz 下的 OpenProcess 系统调用开销。
    let root_exe_basename_lower = if fg_owned && (root_ex_style & WS_EX_NOACTIVATE.0) != 0 {
        exe_basename_lower(root_pid)
    } else {
        None
    };

    classify_top_window(&TopWindowProbeInput {
        is_target_hwnd: root == target_hwnd,
        root_hwnd_raw: root.0 as usize,
        target_pid,
        target_uwp_child_pid,
        root_pid,
        is_owned_by_target,
        is_last_active_popup,
        foreground_owned_by_target: fg_owned,
        root_style,
        root_ex_style,
        root_class_name,
        root_exe_basename_lower,
    })
}

/// Tier 1 轻量无侵入置前：零 `AttachThreadInput`、零 `TOPMOST`、零同步阻塞。
pub(crate) fn raise_window_tier1(hwnd: HWND) {
    if hwnd.0.is_null() || !unsafe { IsWindow(hwnd) }.as_bool() {
        return;
    }
    if unsafe { IsIconic(hwnd) }.as_bool() {
        let _ = unsafe { ShowWindowAsync(hwnd, SW_RESTORE) };
    }
    let target_pid = window_pid(hwnd);
    if target_pid != 0 {
        let _ = unsafe { AllowSetForegroundWindow(target_pid) };
    }
    if unsafe { GetForegroundWindow() } != hwnd {
        let _ = unsafe { SetForegroundWindow(hwnd) };
    }
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
    let _ = unsafe { SetWindowPos(hwnd, HWND_TOP, 0, 0, 0, 0, flags) };
}

/// Tier 2 协同置前：10ms 实时活性校验 + RAII `AttachThreadInput` + 异步 `HWND_TOP`（绝不调用同步 `BringWindowToTop`）。
pub(crate) fn raise_window_tier2(hwnd: HWND) {
    if !is_window_responsive(hwnd) {
        return;
    }
    let cur_tid = unsafe { GetCurrentThreadId() };
    let fg_hwnd = unsafe { GetForegroundWindow() };
    let fg_tid = if !fg_hwnd.0.is_null() && is_window_responsive(fg_hwnd) {
        unsafe { GetWindowThreadProcessId(fg_hwnd, None) }
    } else {
        0
    };
    let target_tid = unsafe { GetWindowThreadProcessId(hwnd, None) };

    let _fg_guard = ThreadInputAttachGuard::attach(cur_tid, fg_tid);
    let _target_guard = if target_tid != fg_tid {
        Some(ThreadInputAttachGuard::attach(cur_tid, target_tid))
    } else {
        None
    };

    let _ = unsafe { SetForegroundWindow(hwnd) };
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
    let _ = unsafe { SetWindowPos(hwnd, HWND_TOP, 0, 0, 0, 0, flags) };
}

/// Tier 3 最后兜底 Z 序上浮：突破「非置顶提权窗（如未勾始终置顶的任务管理器）压住普通目标窗」。
/// 仅在目标窗非原本置顶、遮挡窗非置顶、10ms 实时响应且无重入瞬切时同步保序执行并配 RAII 回收守卫。
pub(crate) fn raise_window_tier3_transient_topmost(
    hwnd: HWND,
    occluder_is_topmost: bool,
    tracker: &mut FocusLiftTracker,
) {
    if occluder_is_topmost || !is_window_responsive(hwnd) {
        return;
    }
    let hwnd_raw = hwnd.0 as usize;
    if tracker.is_transient_in_flight(hwnd_raw) {
        return;
    }
    if is_window_topmost(hwnd) {
        return;
    }
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOSENDCHANGING;
    if unsafe { SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags) }.is_err() {
        return;
    }
    let _guard = TransientTopmostGuard::arm(hwnd, tracker);
    // 作用域结束时由 `TransientTopmostGuard::drop` 无条件同步（失败降级异步）执行 `HWND_NOTOPMOST` 回收并移除跟踪标记。
    drop(_guard);
    let _ = unsafe { SetForegroundWindow(hwnd) };
}

/// 供 `WinWindowPlatformHooks::focus_window` 与 `open_or_launch_app` 调用的可靠聚焦入口。
pub(crate) fn focus_window_reliable(window_id: u32, full_lift: bool) {
    let hwnd = hwnd_from_id(window_id);
    if window_id == 0 || !unsafe { IsWindow(hwnd) }.as_bool() {
        return;
    }
    raise_window_tier1(hwnd);
    if !full_lift {
        return;
    }
    if is_foreground_owned_by_target(hwnd) {
        return;
    }
    raise_window_tier2(hwnd);
    thread::yield_now();
    if is_foreground_owned_by_target(hwnd) {
        return;
    }
    let Some(ext) = visible_frame_rect(hwnd) else {
        return;
    };
    let cx = ext.left + (ext.right - ext.left) / 2;
    let cy = ext.top + (ext.bottom - ext.top) / 2;
    if let PointOcclusion::OccludedByOtherProcess {
        occluder_is_topmost: false,
        ..
    }
    | PointOcclusion::OccludedBySameAppSibling {
        occluder_is_topmost: false,
        ..
    } = probe_point_occlusion(cx, cy, hwnd)
    {
        let mut local_tracker = FocusLiftTracker::default();
        raise_window_tier3_transient_topmost(hwnd, false, &mut local_tracker);
    }
}

#[cfg(test)]
#[path = "focus_guard_tests.rs"]
mod tests;
