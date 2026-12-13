//! 顶栏本地拖动与双击最大化/还原（主窗口 / 登录浮层 / 会话窗口共用 XAML/Win32 接线）。
//!
//! # 并发与重入不变量
//!
//! 1. **锁外调用平台 API**：`CapturePointer`、`ReleasePointerCapture`、`ShowWindow`、`SetWindowPos`
//!    全部在释放状态锁之后执行，避免同步重入 `PointerCaptureLost`、`WM_ACTIVATE` 或 `PointerMoved`
//!    时触发死锁或覆盖已取消的状态。
//! 2. **零 COM 引用环**：全部 XAML 事件回调均通过 `sender` 参数取出目标元素，不捕获 `drag`/`bar`
//!    强引用，避免窗口反复开关泄漏 `UIElement` 与状态机。
//! 3. **严格代次与身份校验**：按 `(hwnd, window_gen, pointer_id, press_seq)` 校验存活与归属，
//!    防止窗口销毁后句柄复用导致旧回调误动新窗口。

mod machine;

use std::sync::{Arc, Mutex};

use windows::{
    core::{IInspectable, IUnknown, Interface, Result},
    Win32::{
        Foundation::{HWND, POINT, RECT, WPARAM},
        UI::WindowsAndMessaging::{
            GetCursorPos, GetSystemMetrics, GetWindowRect, IsWindow, IsZoomed, PostMessageW,
            SetWindowPos, ShowWindow, SC_MAXIMIZE, SC_RESTORE, SM_SWAPBUTTON, SWP_NOACTIVATE,
            SWP_NOSIZE, SWP_NOZORDER, SW_RESTORE, WM_SYSCOMMAND,
        },
    },
    UI::Xaml::{
        Controls::{Control, Primitives::ButtonBase},
        DependencyObject, FrameworkElement,
        Input::{DoubleTappedEventHandler, Pointer, PointerEventHandler},
        Media::VisualTreeHelper,
        RoutedEventArgs, RoutedEventHandler, UIElement,
    },
};

pub(crate) use machine::{
    cancel_for_hwnd, cancel_for_window_gen, is_window_gen_active, next_window_gen, unregister_hwnd,
    unregister_window_gen,
};
use machine::{
    register_machine, CaptureOutcome, MaximizedRestoreOutcome, MaximizedRestorePlan, MoveDecision,
    ScreenPoint, TitleDragMachine, WindowRect,
};

/// 可视树向上追溯的最大深度上限（防止异常树结构导致长循环）。
const VISUAL_TREE_WALK_LIMIT: usize = 256;

/// 比较两个 WinRT 对象是否指向同一个 COM 身份（依据 COM `IUnknown` 恒等规则）。
fn same_com_object<A: Interface, B: Interface>(a: &A, b: &B) -> bool {
    match (a.cast::<IUnknown>(), b.cast::<IUnknown>()) {
        (Ok(ua), Ok(ub)) => ua == ub,
        _ => false,
    }
}

/// 从 `OriginalSource` 沿可视树向上追溯至 `drag_root`，核对是否允许触发拖动/双击。
///
/// - 来源缺失、不是 `DependencyObject` 或追溯不到 `drag_root` → 返回 `false`（放弃启动）。
/// - `exclude_interactive_controls == true`（仅会话顶栏启用）时，若路径上（不含 `drag_root` 本身）
///   遇到 `ButtonBase`、`Control` 或显示器选项卡容器 `SessionDisplayTabs`，返回 `false`。
fn is_drag_origin_allowed(
    source: Option<IInspectable>,
    drag_root: &UIElement,
    exclude_interactive_controls: bool,
) -> bool {
    let Some(source) = source else {
        return false;
    };
    let Ok(mut current) = source.cast::<DependencyObject>() else {
        return false;
    };
    for _ in 0..VISUAL_TREE_WALK_LIMIT {
        if same_com_object(&current, drag_root) {
            return true;
        }
        if exclude_interactive_controls && is_interactive_titlebar_node(&current) {
            return false;
        }
        match VisualTreeHelper::GetParent(&current) {
            Ok(parent) => current = parent,
            Err(_) => return false,
        }
    }
    false
}

fn is_interactive_titlebar_node(node: &DependencyObject) -> bool {
    if node.cast::<ButtonBase>().is_ok() || node.cast::<Control>().is_ok() {
        return true;
    }
    if let Ok(fe) = node.cast::<FrameworkElement>() {
        if let Ok(name) = fe.Name() {
            if name == "SessionDisplayTabs" {
                return true;
            }
        }
    }
    false
}

/// 判断 `PointerCaptureLost` 的 `OriginalSource` 是否就是拖动区本身（忽略子控件失去捕获的冒泡）。
fn is_direct_drag_source(source: Option<IInspectable>, drag_root: &UIElement) -> bool {
    let Some(source) = source else {
        return true;
    };
    same_com_object(&source, drag_root)
}

fn sender_as_ui_element(sender: &Option<IInspectable>) -> Option<UIElement> {
    sender.as_ref().and_then(|s| s.cast::<UIElement>().ok())
}

fn is_window_alive(hwnd: HWND, window_gen: u64) -> bool {
    is_window_gen_active(hwnd.0, window_gen) && unsafe { IsWindow(hwnd).as_bool() }
}

fn read_window_rect(hwnd: HWND) -> Option<WindowRect> {
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect).as_bool() } {
        Some(WindowRect {
            left: rect.left,
            top: rect.top,
            right: rect.right,
        })
    } else {
        None
    }
}

fn read_cursor_pos() -> Option<ScreenPoint> {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt).as_bool() } {
        Some(ScreenPoint { x: pt.x, y: pt.y })
    } else {
        None
    }
}

/// 读取当前实时主键按下态（`ShowWindow(SW_RESTORE)` 返回后复核，不依赖事件入参的旧快照）。
/// 同时兼容系统「切换左右鼠标按键」（`SM_SWAPBUTTON`）。
fn is_primary_button_live(pointer: &Pointer) -> bool {
    use windows58::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
    if !pointer.IsInContact().unwrap_or(false) {
        return false;
    }
    let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) != 0 };
    let primary_vk = if swapped {
        i32::from(VK_RBUTTON.0)
    } else {
        i32::from(VK_LBUTTON.0)
    };
    unsafe { GetAsyncKeyState(primary_vk) < 0 }
}

/// 把界面中的指定元素绑定为本地标题栏拖动区（指针捕获 + 屏幕坐标直移）。
///
/// - `exclude_interactive_controls`：仅对会话窗口顶栏（`SessionDragRegion`）传 `true`，
///   主窗口（`DragRegion` / `LoginDragRegion`）传 `false` 保持既有行为。
pub(crate) fn bind_drag_region(
    root: &FrameworkElement,
    name: &str,
    hwnd: HWND,
    window_gen: u64,
    exclude_interactive_controls: bool,
) -> Result<UIElement> {
    let drag: UIElement = root.FindName(name)?.cast()?;
    let drag_state = Arc::new(Mutex::new(TitleDragMachine::new(window_gen)));
    register_machine(hwnd.0, &drag_state);

    // 1. PointerPressed：验证未处理、左键、来源合法 → 先记 Capturing → 锁外 CapturePointer → 复核激活
    let press_state = Arc::clone(&drag_state);
    drag.PointerPressed(PointerEventHandler::new(move |sender, args| {
        let (Some(press_drag), Some(args)) = (sender_as_ui_element(sender), args) else {
            return Ok(());
        };
        if args.Handled()? {
            return Ok(());
        }
        let point = args.GetCurrentPoint(None)?;
        if !point.Properties()?.IsLeftButtonPressed()? {
            return Ok(());
        }
        let origin = args
            .cast::<RoutedEventArgs>()
            .ok()
            .and_then(|r| r.OriginalSource().ok());
        if !is_drag_origin_allowed(origin, &press_drag, exclude_interactive_controls) {
            return Ok(());
        }
        if !is_window_alive(hwnd, window_gen) {
            return Ok(());
        }
        let pointer = args.Pointer()?;
        let pointer_id = pointer.PointerId()?;
        let Some(press_seq) = press_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .begin_capture(pointer_id)
        else {
            return Ok(());
        };

        // 锁外调用 CapturePointer（可能同步触发 PointerCaptureLost / WM_ACTIVATE）
        let capture_ok = matches!(press_drag.CapturePointer(&pointer), Ok(true));
        let (window_alive, start_cursor, start_window) = if capture_ok {
            let alive = is_window_alive(hwnd, window_gen);
            let cursor = read_cursor_pos();
            let win_origin = if alive {
                read_window_rect(hwnd).map(|r| (r.left, r.top))
            } else {
                None
            };
            (alive, cursor, win_origin)
        } else {
            (false, None, None)
        };

        let outcome = press_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finish_capture(
                pointer_id,
                press_seq,
                capture_ok,
                window_alive,
                start_cursor,
                start_window,
            );
        match outcome {
            CaptureOutcome::Activated => {
                args.SetHandled(true)?;
            }
            CaptureOutcome::ReleaseStaleCapture => {
                let _ = press_drag.ReleasePointerCapture(&pointer);
            }
            CaptureOutcome::Ignored => {}
        }
        Ok(())
    }))?;

    // 2. PointerMoved：锁内只读/校验 → 锁外执行 ShowWindow / SetWindowPos / ReleasePointerCapture
    let move_state = Arc::clone(&drag_state);
    drag.PointerMoved(PointerEventHandler::new(move |sender, args| {
        let (Some(move_drag), Some(args)) = (sender_as_ui_element(sender), args) else {
            return Ok(());
        };
        let pointer = args.Pointer()?;
        let pointer_id = pointer.PointerId()?;
        let left_pressed = args
            .GetCurrentPoint(None)
            .and_then(|pt| pt.Properties())
            .and_then(|pr| pr.IsLeftButtonPressed())
            .unwrap_or(false);

        let decision = move_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .evaluate_move(pointer_id, left_pressed);
        match decision {
            MoveDecision::Ignore => return Ok(()),
            MoveDecision::ReleaseCaptureOnly | MoveDecision::CancelAndReleaseCapture => {
                let _ = move_drag.ReleasePointerCapture(&pointer);
                return Ok(());
            }
            MoveDecision::Continue(state) => {
                if !is_window_alive(hwnd, window_gen) {
                    move_state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .cancel_all();
                    let _ = move_drag.ReleasePointerCapture(&pointer);
                    return Ok(());
                }
                let Some(cur) = read_cursor_pos() else {
                    return Ok(());
                };
                if unsafe { IsZoomed(hwnd).as_bool() } {
                    let Some(max_rect) = read_window_rect(hwnd) else {
                        return Ok(());
                    };
                    let plan = move_state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .begin_maximized_restore(pointer_id, state.press_seq, cur, max_rect);
                    match plan {
                        MaximizedRestorePlan::BelowThreshold | MaximizedRestorePlan::Ignore => {
                            // 曼哈顿位移 <= 4 px 直接返回，绝不落入普通移动分支
                            return Ok(());
                        }
                        MaximizedRestorePlan::PerformRestore { ratio, offset_y } => {
                            // 锁外执行 ShowWindow(SW_RESTORE)，允许同步派发消息
                            unsafe {
                                let _ = ShowWindow(hwnd, SW_RESTORE);
                            }
                            let alive_after = is_window_alive(hwnd, window_gen);
                            let still_zoomed = alive_after && unsafe { IsZoomed(hwnd).as_bool() };
                            let restored_rect = if alive_after && !still_zoomed {
                                read_window_rect(hwnd)
                            } else {
                                None
                            };
                            let left_after = is_primary_button_live(&pointer);
                            let cur_after = read_cursor_pos().unwrap_or(cur);
                            let outcome = move_state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .finish_maximized_restore(
                                    pointer_id,
                                    state.press_seq,
                                    alive_after,
                                    still_zoomed,
                                    left_after,
                                    restored_rect,
                                    cur_after,
                                    ratio,
                                    offset_y,
                                );
                            match outcome {
                                MaximizedRestoreOutcome::MoveTo(new_x, new_y) => {
                                    if is_window_alive(hwnd, window_gen) {
                                        unsafe {
                                            let _ = SetWindowPos(
                                                hwnd,
                                                None,
                                                new_x,
                                                new_y,
                                                0,
                                                0,
                                                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                                            );
                                        }
                                        args.SetHandled(true)?;
                                    }
                                }
                                MaximizedRestoreOutcome::ReleaseCapture => {
                                    let _ = move_drag.ReleasePointerCapture(&pointer);
                                }
                                MaximizedRestoreOutcome::Ignored => {}
                            }
                            return Ok(());
                        }
                    }
                }

                // 普通非最大化拖动：锁内计算并更新 last_pos，锁外复核存活再执行 SetWindowPos
                let next_pos = move_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .prepare_normal_move(pointer_id, state.press_seq, cur);
                if let Some((new_x, new_y)) = next_pos {
                    if is_window_alive(hwnd, window_gen) {
                        unsafe {
                            let _ = SetWindowPos(
                                hwnd,
                                None,
                                new_x,
                                new_y,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                            );
                        }
                    }
                }
                args.SetHandled(true)?;
            }
        }
        Ok(())
    }))?;

    // 3. PointerReleased：先清状态，再在锁外按指针归还捕获
    let release_state = Arc::clone(&drag_state);
    drag.PointerReleased(PointerEventHandler::new(move |sender, args| {
        if let (Some(release_drag), Some(args)) = (sender_as_ui_element(sender), args) {
            let pointer = args.Pointer()?;
            let pointer_id = pointer.PointerId()?;
            let should_release = release_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .on_pointer_released(pointer_id);
            if should_release {
                let _ = release_drag.ReleasePointerCapture(&pointer);
            }
        }
        Ok(())
    }))?;

    // 4. PointerCanceled：仅取消匹配的指针，隔离其他指针
    let cancel_state = Arc::clone(&drag_state);
    drag.PointerCanceled(PointerEventHandler::new(move |_, args| {
        let pointer_id = args
            .as_ref()
            .and_then(|a| a.Pointer().ok())
            .and_then(|p| p.PointerId().ok());
        cancel_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_pointer_canceled(pointer_id);
        Ok(())
    }))?;

    // 5. PointerCaptureLost：忽略子控件失去捕获的冒泡，且仅取消匹配的指针
    let lost_state = Arc::clone(&drag_state);
    drag.PointerCaptureLost(PointerEventHandler::new(move |sender, args| {
        if let Some(args) = args {
            if let Some(lost_drag) = sender_as_ui_element(sender) {
                let origin = args
                    .cast::<RoutedEventArgs>()
                    .ok()
                    .and_then(|r| r.OriginalSource().ok());
                if !is_direct_drag_source(origin, &lost_drag) {
                    return Ok(());
                }
            }
            let pointer_id = args.Pointer().ok().and_then(|p| p.PointerId().ok());
            lost_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .on_pointer_canceled(pointer_id);
        } else {
            lost_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .on_pointer_canceled(None);
        }
        Ok(())
    }))?;

    // 6. Unloaded：拖动区从可视树卸载时统一取消
    if let Ok(fe) = drag.cast::<FrameworkElement>() {
        let unload_state = Arc::clone(&drag_state);
        fe.Unloaded(RoutedEventHandler::new(move |_, _| {
            unload_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cancel_all();
            Ok(())
        }))?;
    }

    Ok(drag)
}

/// 为会话标题栏绑定双击最大化 / 还原：复核 `Handled`、代次与 `OriginalSource`，排除顶栏交互控件。
pub(crate) fn bind_title_bar_double_tap(
    bar: &UIElement,
    hwnd: HWND,
    window_gen: u64,
) -> Result<()> {
    bar.DoubleTapped(DoubleTappedEventHandler::new(move |sender, args| {
        let (Some(target), Some(args)) = (sender_as_ui_element(sender), args) else {
            return Ok(());
        };
        if args.Handled()? {
            return Ok(());
        }
        let origin = args
            .cast::<RoutedEventArgs>()
            .ok()
            .and_then(|r| r.OriginalSource().ok());
        if !is_drag_origin_allowed(origin, &target, true) {
            return Ok(());
        }
        if !is_window_alive(hwnd, window_gen) {
            return Ok(());
        }
        cancel_for_window_gen(hwnd.0, window_gen);
        unsafe {
            let command = if IsZoomed(hwnd).as_bool() {
                SC_RESTORE
            } else {
                SC_MAXIMIZE
            };
            let _ = PostMessageW(hwnd, WM_SYSCOMMAND, WPARAM(command as usize), None);
        }
        args.SetHandled(true)?;
        Ok(())
    }))?;
    Ok(())
}

#[cfg(test)]
mod state_test;
