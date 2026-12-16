//! 会话舞台上的系统光标（UU 三模式鼠标，core v0.2.16）。
//!
//! # 接管点在消息循环
//!
//! 指针在 XAML 区域里时，光标归 XAML 的输入站点子窗口管，宿主窗口插不上手。2026-11-30
//! 实测出来的三条事实：
//!
//! - 给输入站点发 `WM_SETCURSOR` 返回 0，消息**不会**冒泡到顶层窗口；
//! - 输入站点的窗口类没有类光标，也不让改（`SetClassLongPtr(GCLP_HCURSOR)` 报「类不存在」）；
//! - 子类化输入站点会让进程退出时系统的输入组件快速失败（见 `session_window.rs`）。
//!
//! 所以在**消息循环**里接管：每条消息派发前都经过我们（`Shell::run`）。
//! [`swallow`] 把派给输入站点的 `WM_SETCURSOR` 在要接管时直接吃掉、换成该显示的光标——
//! XAML 根本没有机会设它的箭头；[`after_dispatch`] 在每条发给输入站点的消息之后再设一遍，
//! XAML 在处理指针事件时要是动了光标也压不过我们。两道都在同一个线程、同一条消息的处理
//! 里完成，没有「先箭头再换」的中间状态，不会闪。
//!
//! # 显示什么
//!
//! 规则在 [`crate::biz::session::cursor_policy`]，这里只管把它落到系统上：
//!
//! - 默认：完全不管，XAML 自己的那一套（系统箭头）；
//! - 隐藏：「远程光标」时光标在画面里，本地的不显示；
//! - 远端形状：「智能跟踪」时本地指针跟着本地鼠标走（画面不动也跟手），形状用被控端推来的
//!   那一张，按形状标识缓存成系统光标，会话结束一起销毁。
//!
//! 只有指针停在舞台上才管光标；在状态条、工具面板上是系统默认的那一套，离开舞台的那一刻
//! 显式把箭头设回去。
//!
//! 全部在界面线程上用（消息循环、窗口过程和 `App` 是同一个线程），状态放在线程局部变量里。

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::OnceLock;

use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetClassNameW, LoadCursorW, SetCursor, HCURSOR, IDC_ARROW, WM_SETCURSOR,
};

use crate::biz::session::{CursorPolicy, RemoteCursor};

/// 命中测试结果：客户区。
const HTCLIENT: usize = 1;

thread_local! {
    static POLICY: Cell<CursorPolicy> = const { Cell::new(CursorPolicy::Default) };
    /// 指针此刻在不在舞台上（舞台的 PointerEntered / PointerExited / PointerCanceled 维护）。
    static HOVERING: Cell<bool> = const { Cell::new(false) };
    /// 远端形状（按 `(shape_id, remote_scale_pct, local_scale_pct)` 去重）→ 系统光标。
    static SHAPES: RefCell<HashMap<(u64, u16, u16), rc_win32core::cursor::OwnedCursor>> =
        RefCell::new(HashMap::new());
    /// 会话窗口（XAML 输入站点在它的子窗口里）；会话窗口还没建时为 0。
    static SESSION_WINDOW: Cell<isize> = const { Cell::new(0) };
    /// 找到的输入站点（第一次要用时找，找到了记下）。
    static INPUT_SITE: Cell<isize> = const { Cell::new(0) };
}

/// 系统箭头。
fn arrow() -> HCURSOR {
    unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default()
}

/// 此刻该显示的光标句柄（0 = 藏起来）。
fn current_cursor() -> isize {
    let scale_pct = rc_win32core::cursor::system_dpi_scale_pct();
    match POLICY.with(Cell::get) {
        CursorPolicy::Default => arrow().0,
        // 光标在画面里：本地的藏起来
        CursorPolicy::Hidden => 0,
        // 形状还没到 / 建不出来：先给系统箭头，总得有个指针
        CursorPolicy::RemoteShape {
            shape_id,
            scale_pct: remote_scale,
        } => SHAPES
            .with(|shapes| {
                shapes
                    .borrow()
                    .get(&(shape_id, remote_scale, scale_pct))
                    .map(rc_win32core::cursor::OwnedCursor::raw)
            })
            .unwrap_or_else(|| arrow().0),
    }
}

/// 把给定的光标设上去（0 = 藏起来）。
fn set_cursor(handle: isize) {
    unsafe {
        SetCursor(HCURSOR(handle));
    }
}

/// 要不要接管：指针在舞台上，而且策略不是「不管」。
fn takeover() -> bool {
    HOVERING.with(Cell::get) && POLICY.with(Cell::get) != CursorPolicy::Default
}

/// 会话窗口建好了：记下它，输入站点从它的子窗口里找。
pub fn attach_session_window(hwnd: HWND) {
    SESSION_WINDOW.with(|cell| cell.set(hwnd.0));
    INPUT_SITE.with(|cell| cell.set(0));
}

/// 会话窗口销毁了。
pub fn detach_session_window() {
    SESSION_WINDOW.with(|cell| cell.set(0));
    INPUT_SITE.with(|cell| cell.set(0));
}

/// XAML 输入站点的窗口类名。
fn input_site_class() -> &'static [u16] {
    static NAME: OnceLock<Vec<u16>> = OnceLock::new();
    NAME.get_or_init(|| {
        "Windows.UI.Input.InputSite.WindowClass"
            .encode_utf16()
            .collect()
    })
}

unsafe extern "system" fn find_site(hwnd: HWND, _: LPARAM) -> BOOL {
    let mut name = [0u16; 96];
    let len = unsafe { GetClassNameW(hwnd, &mut name) }.max(0) as usize;
    if name.get(..len) == Some(input_site_class()) {
        INPUT_SITE.with(|cell| cell.set(hwnd.0));
        return BOOL(0);
    }
    BOOL(1)
}

/// 会话窗口的 XAML 输入站点；找不到返回 0（下次再找）。
fn input_site() -> isize {
    let known = INPUT_SITE.with(Cell::get);
    if known != 0 {
        return known;
    }
    let root = SESSION_WINDOW.with(Cell::get);
    if root == 0 {
        return 0;
    }
    // SAFETY: 回调只读窗口类名、写一个线程局部变量
    unsafe {
        let _ = EnumChildWindows(HWND(root), Some(find_site), LPARAM(0));
    }
    INPUT_SITE.with(Cell::get)
}

/// 这条消息是不是发给会话窗口的输入站点的。
fn to_input_site(hwnd: isize) -> bool {
    hwnd != 0 && hwnd == input_site()
}

/// 消息循环里，派发之前调：返回 `true` 表示这条消息被吃掉了，不要再派发。
///
/// 只吃派给输入站点、点在客户区的 `WM_SETCURSOR`，而且只在要接管的时候。那条消息只干
/// 「设光标」一件事，XAML 拿到它只会设自己的箭头。
pub fn swallow(hwnd: isize, message: u32, lparam: isize) -> bool {
    if message != WM_SETCURSOR || !takeover() || !to_input_site(hwnd) {
        return false;
    }
    if lparam as usize & 0xFFFF != HTCLIENT {
        return false;
    }
    set_cursor(current_cursor());
    true
}

/// 消息循环里，派发之后调：发给输入站点的消息处理完，把该显示的光标再设一遍。
pub fn after_dispatch(hwnd: isize) {
    if takeover() && to_input_site(hwnd) {
        set_cursor(current_cursor());
    }
}

/// 指针进了 / 离开了舞台。
pub fn set_hovering(hovering: bool) {
    let was = takeover();
    HOVERING.with(|cell| cell.set(hovering));
    sync(was);
}

/// 换策略（鼠标模式、远端光标状态、会话状态变了）。
pub fn set_policy(policy: CursorPolicy) {
    let was = takeover();
    POLICY.with(|cell| cell.set(policy));
    sync(was);
}

/// 会话窗口被激活 / 舞台获得焦点之后把光标再设一遍（core v0.2.18，对齐 macOS 的「不点击也
/// 刷新」）。切换窗口时系统会把光标设回窗口类的默认值，而指针没动就不会再来 `WM_SETCURSOR`——
/// 这时舞台上显示的是箭头而不是远端的形状，得我们自己补上。指针不在舞台上、或者策略是
/// 「不管」时什么都不做。
pub fn refresh() {
    if takeover() {
        set_cursor(current_cursor());
    }
}

/// 沉浸全屏窗口无 XAML 输入站点与 `HOVERING` 状态：只要策略要求隐藏或显示远端形状即刷新系统光标。
pub fn refresh_immersive() {
    if POLICY.with(Cell::get) != CursorPolicy::Default {
        set_cursor(current_cursor());
    }
}

/// 沉浸全屏窗口策略/远端形状更新时即时应用当前光标（含 `Default` 切回系统箭头，无需等待鼠标移动）。
pub fn apply_immersive_current() {
    set_cursor(current_cursor());
}

/// 接管开始 / 结束之后把光标设对。开始：设成该显示的；结束（指针离开了舞台，或者策略变回
/// 默认）：显式设回系统箭头——XAML 未必会自己设。
fn sync(was: bool) {
    if takeover() {
        tracing::debug!("[cursor] 舞台接管系统光标：{:?}", POLICY.with(Cell::get));
        set_cursor(current_cursor());
    } else if was {
        tracing::debug!("[cursor] 舞台不再接管系统光标");
        set_cursor(arrow().0);
    }
}

/// 记下一个远端形状。带了位图、又没见过的，建成系统光标存起来。
///
/// 位图全透明的（`RemoteCursor::image` 给 `None`）不存：策略说是「远端形状」而形状表里没有，
/// [`current_cursor`] 就退回系统箭头——被控端偶尔推来的「隐形」形状不会把本地的光标弄没。
pub fn remember_shape(cursor: &RemoteCursor) {
    let local_scale = rc_win32core::cursor::system_dpi_scale_pct();
    let key = (cursor.shape_id, cursor.scale_pct, local_scale);
    let already_cached = SHAPES.with(|shapes| shapes.borrow().contains_key(&key));
    if already_cached {
        return;
    }
    let Some(image) = cursor.scaled_image(local_scale) else {
        return;
    };
    SHAPES.with(|shapes| {
        let mut shapes = shapes.borrow_mut();
        if shapes.contains_key(&key) {
            return;
        }
        if let Some(handle) = rc_win32core::cursor::OwnedCursor::new(&image) {
            shapes.insert(key, handle);
        }
    });
}

/// 会话结束 / 会话窗口销毁：光标回系统默认，形状全清。
pub fn reset() {
    let was = takeover();
    POLICY.with(|cell| cell.set(CursorPolicy::Default));
    SHAPES.with(|shapes| shapes.borrow_mut().clear());
    if was {
        set_cursor(arrow().0);
    }
}

/// 窗口过程里的 `WM_SETCURSOR`：指针停在舞台上、点的是客户区，就按策略设光标并告诉系统
/// 「处理完了」。消息循环已经把输入站点的那一份吃掉了，这里是兜底：万一有谁把消息送到了
/// 顶层窗口，别让它落空。
pub fn on_set_cursor(lparam: LPARAM) -> bool {
    if !takeover() || lparam.0 as usize & 0xFFFF != HTCLIENT {
        return false;
    }
    set_cursor(current_cursor());
    true
}

/// 沉浸全屏窗口专用的 `WM_SETCURSOR` 接管（不依赖隐藏会话窗口的 XAML `HOVERING` 标志）。
pub fn on_immersive_set_cursor(lparam_raw: isize) -> bool {
    if POLICY.with(Cell::get) == CursorPolicy::Default || (lparam_raw as usize & 0xFFFF) != HTCLIENT
    {
        return false;
    }
    set_cursor(current_cursor());
    true
}

/// 给窗口过程用的返回值（`WM_SETCURSOR` 处理完要回 `TRUE`）。
pub const HANDLED: LRESULT = LRESULT(1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_swallowed_unless_we_take_over_the_input_site() {
        // 没有会话窗口（输入站点是 0）：什么都不管
        assert!(!swallow(0, WM_SETCURSOR, HTCLIENT as isize));
        HOVERING.with(|cell| cell.set(true));
        POLICY.with(|cell| cell.set(CursorPolicy::Hidden));
        assert!(
            !swallow(0, WM_SETCURSOR, HTCLIENT as isize),
            "输入站点找不到：不乱吃"
        );
        assert!(
            !swallow(123, WM_SETCURSOR, HTCLIENT as isize),
            "不是输入站点的消息"
        );
        HOVERING.with(|cell| cell.set(false));
        POLICY.with(|cell| cell.set(CursorPolicy::Default));
        // 默认策略不接管
        HOVERING.with(|cell| cell.set(true));
        assert!(!takeover());
        HOVERING.with(|cell| cell.set(false));
    }

    #[test]
    fn leaving_the_stage_ends_the_takeover() {
        POLICY.with(|cell| cell.set(CursorPolicy::Hidden));
        HOVERING.with(|cell| cell.set(true));
        assert!(takeover());
        set_hovering(false);
        assert!(!takeover());
        // 策略还留在「隐藏」没关系：指针不在舞台上就不接管
        POLICY.with(|cell| cell.set(CursorPolicy::Default));
    }

    #[test]
    fn policy_back_to_default_ends_the_takeover_too() {
        POLICY.with(|cell| cell.set(CursorPolicy::Hidden));
        HOVERING.with(|cell| cell.set(true));
        assert!(takeover());
        set_policy(CursorPolicy::Default);
        assert!(!takeover(), "回到默认：舞台上是 XAML 自己的箭头");
        HOVERING.with(|cell| cell.set(false));
    }

    #[test]
    fn reset_clears_everything() {
        let cursor = RemoteCursor {
            visible: true,
            has_custom_shape: true,
            shape_id: 42,
            width: 1,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            scale_pct: 0,
            rgba_b64: Some(rc_client_core::display_ctrl::base64_encode(&[
                255, 0, 0, 255,
            ])),
        };
        remember_shape(&cursor);
        let key = (42, 0, rc_win32core::cursor::system_dpi_scale_pct());
        assert!(SHAPES.with(|shapes| shapes.borrow().contains_key(&key)));
        HOVERING.with(|cell| cell.set(true));
        set_policy(CursorPolicy::RemoteShape {
            shape_id: 42,
            scale_pct: 0,
        });
        assert!(takeover());
        reset();
        assert!(!takeover());
        assert!(SHAPES.with(|shapes| shapes.borrow().is_empty()));
        HOVERING.with(|cell| cell.set(false));
    }

    #[test]
    fn a_fully_transparent_shape_falls_back_to_the_arrow() {
        // 被控端推来一张全透明的「隐形」形状（core v0.2.18 的智能鼠标修复）：不建系统光标，
        // 策略哪怕指到它，显示的也是系统箭头，本地的光标不会没了
        let cursor = RemoteCursor {
            visible: true,
            has_custom_shape: true,
            shape_id: 7,
            width: 2,
            height: 2,
            hotspot_x: 0,
            hotspot_y: 0,
            scale_pct: 0,
            rgba_b64: Some(rc_client_core::display_ctrl::base64_encode(&[0; 16])),
        };
        assert!(cursor.image().is_none(), "全透明的位图当作没有形状");
        remember_shape(&cursor);
        let key = (7, 0, rc_win32core::cursor::system_dpi_scale_pct());
        assert!(!SHAPES.with(|shapes| shapes.borrow().contains_key(&key)));
        POLICY.with(|cell| {
            cell.set(CursorPolicy::RemoteShape {
                shape_id: 7,
                scale_pct: 0,
            })
        });
        HOVERING.with(|cell| cell.set(true));
        assert_eq!(current_cursor(), arrow().0, "形状表里没有：退回箭头");
        // 聚焦刷新在接管中就是再设一遍同一个光标，不会藏起来
        refresh();
        assert_eq!(current_cursor(), arrow().0);
        POLICY.with(|cell| cell.set(CursorPolicy::Default));
        HOVERING.with(|cell| cell.set(false));
    }

    #[test]
    fn refresh_outside_the_stage_is_a_no_op() {
        POLICY.with(|cell| cell.set(CursorPolicy::Hidden));
        HOVERING.with(|cell| cell.set(false));
        // 指针不在舞台上：不接管，刷新什么都不做（设了藏起来的光标会让别处的指针消失）
        refresh();
        assert!(!takeover());
        POLICY.with(|cell| cell.set(CursorPolicy::Default));
    }
}
