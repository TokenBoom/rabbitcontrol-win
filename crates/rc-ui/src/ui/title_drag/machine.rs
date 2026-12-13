//! 本地标题栏拖动纯状态机与按代次隔离的窗口注册表（零 Win32 / XAML 依赖，便于确定性单测）。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

/// 最大化窗口开始拖出还原前的曼哈顿像素阈值（`<= 4 px` 视为点击/双击抖动，不移动窗口）。
pub(crate) const MAXIMIZED_DRAG_THRESHOLD_PX: i32 = 4;

/// 屏幕物理坐标点（纯值类型）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScreenPoint {
    pub(crate) x: i32,
    pub(crate) y: i32,
}

/// 窗口水平与顶边矩形（屏幕物理像素，纯值类型）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowRect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
}

impl WindowRect {
    pub(crate) fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }
}

/// 已激活的本地拖动上下文。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ActiveDrag {
    pub(crate) pointer_id: u32,
    pub(crate) press_seq: u64,
    pub(crate) start_cursor: ScreenPoint,
    pub(crate) start_window: (i32, i32),
    pub(crate) last_pos: (i32, i32),
    pub(crate) restoring_maximized: bool,
}

/// 本地拖动生命周期阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DragPhase {
    Idle,
    /// 在调用 `CapturePointer` 之前置位，用于捕获同步重入取消。
    Capturing {
        pointer_id: u32,
        press_seq: u64,
    },
    Active(ActiveDrag),
}

/// 完成捕获尝试后的动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureOutcome {
    Activated,
    /// `CapturePointer` 返回了 true，但捕获期间发生了同步取消或窗口/坐标失效，需在锁外释放捕获。
    ReleaseStaleCapture,
    Ignored,
}

/// `PointerMoved` 在锁内判定出的下一步动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MoveDecision {
    Ignore,
    /// 此前因失活/销毁/遮挡被取消但 XAML 仍可能留着捕获：锁外释放该指针捕获，不移窗。
    ReleaseCaptureOnly,
    /// 左键已松开：状态已清零，锁外释放该指针捕获，不移窗。
    CancelAndReleaseCapture,
    /// 继续处理移动（携带当前活动拖动的只读快照）。
    Continue(ActiveDrag),
}

/// 最大化窗口收到移动事件时的判定结果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum MaximizedRestorePlan {
    /// 曼哈顿位移未超过阈值（<= 4 px）：立即返回，绝不落入普通移动分支。
    BelowThreshold,
    /// 状态已失配、窗口已销毁或正在还原中：忽略。
    Ignore,
    /// 可以锁外执行 `ShowWindow(SW_RESTORE)`，返回后按 `ratio`/`offset_y` 复核并定位。
    PerformRestore { ratio: f64, offset_y: i32 },
}

/// `ShowWindow(SW_RESTORE)` 返回后复核的动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MaximizedRestoreOutcome {
    /// 复核全部通过：在锁外执行 `SetWindowPos` 移至该坐标。
    MoveTo(i32, i32),
    /// 还原中止或还原期间被同步取消，且该指针不再拥有更新的拖动：锁外释放捕获，绝不移窗。
    ReleaseCapture,
    /// 已失效且无需释放（例如已被同指针更新一次按压接管，或捕获早已丢失）。
    Ignored,
}

/// 单个拖动区的纯状态机（不含任何 XAML/COM 引用，可安全跨回调与单测验证）。
#[derive(Debug)]
pub(crate) struct TitleDragMachine {
    window_gen: u64,
    window_destroyed: bool,
    next_seq: u64,
    phase: DragPhase,
    stale_capture_pointer: Option<u32>,
}

impl TitleDragMachine {
    pub(crate) fn new(window_gen: u64) -> Self {
        Self {
            window_gen,
            window_destroyed: false,
            next_seq: 0,
            phase: DragPhase::Idle,
            stale_capture_pointer: None,
        }
    }

    pub(crate) fn window_gen(&self) -> u64 {
        self.window_gen
    }

    #[cfg(test)]
    pub(crate) fn is_destroyed(&self) -> bool {
        self.window_destroyed
    }

    #[cfg(test)]
    pub(crate) fn phase(&self) -> DragPhase {
        self.phase
    }

    fn pointer_owns_current_phase(&self, pointer_id: u32) -> bool {
        matches!(
            self.phase,
            DragPhase::Capturing {
                pointer_id: cur, ..
            } if cur == pointer_id
        ) || matches!(self.phase, DragPhase::Active(cur) if cur.pointer_id == pointer_id)
    }

    /// 按下左键、命中检查通过后，在调用 `CapturePointer` 前登记捕获尝试。
    /// 若窗口代次已销毁或已有另一指针正在拖动/捕获，拒绝启动并返回 `None`。
    pub(crate) fn begin_capture(&mut self, pointer_id: u32) -> Option<u64> {
        if self.window_destroyed {
            return None;
        }
        match self.phase {
            DragPhase::Capturing {
                pointer_id: cur, ..
            } if cur != pointer_id => return None,
            DragPhase::Active(cur) if cur.pointer_id != pointer_id => return None,
            _ => {}
        }
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        let press_seq = self.next_seq;
        self.phase = DragPhase::Capturing {
            pointer_id,
            press_seq,
        };
        if self.stale_capture_pointer == Some(pointer_id) {
            self.stale_capture_pointer = None;
        }
        Some(press_seq)
    }

    /// `CapturePointer` 返回后收尾：仅当窗口代次仍存活、尝试仍有效、捕获成功且坐标有效时进入 `Active`。
    pub(crate) fn finish_capture(
        &mut self,
        pointer_id: u32,
        press_seq: u64,
        capture_ok: bool,
        window_alive: bool,
        start_cursor: Option<ScreenPoint>,
        start_window: Option<(i32, i32)>,
    ) -> CaptureOutcome {
        let still_matching = !self.window_destroyed
            && self.phase
                == DragPhase::Capturing {
                    pointer_id,
                    press_seq,
                };
        if !still_matching {
            // CapturePointer 期间被同步取消、销毁，或被同指针更新一次按压接管
            let owned_by_same_pointer = self.pointer_owns_current_phase(pointer_id);
            if !owned_by_same_pointer && self.stale_capture_pointer == Some(pointer_id) {
                self.stale_capture_pointer = None;
            }
            return if capture_ok && !owned_by_same_pointer {
                CaptureOutcome::ReleaseStaleCapture
            } else {
                CaptureOutcome::Ignored
            };
        }
        if !capture_ok {
            self.phase = DragPhase::Idle;
            return CaptureOutcome::Ignored;
        }
        let (Some(start_cursor), Some(start_window)) = (start_cursor, start_window) else {
            self.phase = DragPhase::Idle;
            return CaptureOutcome::ReleaseStaleCapture;
        };
        if !window_alive {
            self.phase = DragPhase::Idle;
            return CaptureOutcome::ReleaseStaleCapture;
        }
        self.phase = DragPhase::Active(ActiveDrag {
            pointer_id,
            press_seq,
            start_cursor,
            start_window,
            last_pos: start_window,
            restoring_maximized: false,
        });
        CaptureOutcome::Activated
    }

    /// 评估 `PointerMoved`：过滤已销毁代次、其他指针、还原重入、已取消或左键已抬起。
    pub(crate) fn evaluate_move(&mut self, pointer_id: u32, left_pressed: bool) -> MoveDecision {
        if self.window_destroyed {
            if self.stale_capture_pointer == Some(pointer_id) {
                self.stale_capture_pointer = None;
                return MoveDecision::ReleaseCaptureOnly;
            }
            return MoveDecision::Ignore;
        }
        match self.phase {
            DragPhase::Idle | DragPhase::Capturing { .. } => {
                if self.stale_capture_pointer == Some(pointer_id) {
                    self.stale_capture_pointer = None;
                    MoveDecision::ReleaseCaptureOnly
                } else {
                    MoveDecision::Ignore
                }
            }
            DragPhase::Active(state) => {
                if state.pointer_id != pointer_id || state.restoring_maximized {
                    return MoveDecision::Ignore;
                }
                if !left_pressed {
                    self.phase = DragPhase::Idle;
                    return MoveDecision::CancelAndReleaseCapture;
                }
                MoveDecision::Continue(state)
            }
        }
    }

    /// 最大化窗口收到有效拖动移动时：检查 `> 4 px` 阈值并标记 `restoring_maximized`。
    pub(crate) fn begin_maximized_restore(
        &mut self,
        pointer_id: u32,
        press_seq: u64,
        cur: ScreenPoint,
        max_rect: WindowRect,
    ) -> MaximizedRestorePlan {
        if self.window_destroyed {
            return MaximizedRestorePlan::Ignore;
        }
        let DragPhase::Active(state) = &mut self.phase else {
            return MaximizedRestorePlan::Ignore;
        };
        if state.pointer_id != pointer_id
            || state.press_seq != press_seq
            || state.restoring_maximized
        {
            return MaximizedRestorePlan::Ignore;
        }
        let dist = cur
            .x
            .saturating_sub(state.start_cursor.x)
            .saturating_abs()
            .saturating_add(cur.y.saturating_sub(state.start_cursor.y).saturating_abs());
        if dist <= MAXIMIZED_DRAG_THRESHOLD_PX {
            return MaximizedRestorePlan::BelowThreshold;
        }
        let width = max_rect.width();
        if width <= 0 {
            return MaximizedRestorePlan::Ignore;
        }
        let ratio = f64::from(cur.x.saturating_sub(max_rect.left)) / f64::from(width);
        let offset_y = cur.y.saturating_sub(max_rect.top);
        state.restoring_maximized = true;
        MaximizedRestorePlan::PerformRestore { ratio, offset_y }
    }

    /// `ShowWindow(SW_RESTORE)` 返回后复核代次、存活、已退出最大化、左键与拖动序号。
    /// 中止或同步取消时明确指示是否需要锁外释放捕获，避免捕获泄漏或误杀新按压的捕获。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_maximized_restore(
        &mut self,
        pointer_id: u32,
        press_seq: u64,
        window_alive: bool,
        still_zoomed: bool,
        left_still_pressed: bool,
        restored_rect: Option<WindowRect>,
        cur: ScreenPoint,
        ratio: f64,
        offset_y: i32,
    ) -> MaximizedRestoreOutcome {
        let matches_restoring = !self.window_destroyed
            && matches!(
                self.phase,
                DragPhase::Active(state)
                    if state.pointer_id == pointer_id
                        && state.press_seq == press_seq
                        && state.restoring_maximized
            );
        if !matches_restoring {
            // 还原期间被同步取消/销毁：若原指针尚未被新按压接管且仍挂着残留捕获，通知调用方立即释放
            if !self.pointer_owns_current_phase(pointer_id)
                && self.stale_capture_pointer == Some(pointer_id)
            {
                self.stale_capture_pointer = None;
                return MaximizedRestoreOutcome::ReleaseCapture;
            }
            return MaximizedRestoreOutcome::Ignored;
        }
        let valid_rect = restored_rect.filter(|r| r.width() > 0);
        if !window_alive || still_zoomed || !left_still_pressed || valid_rect.is_none() {
            self.phase = DragPhase::Idle;
            if self.stale_capture_pointer == Some(pointer_id) {
                self.stale_capture_pointer = None;
            }
            return MaximizedRestoreOutcome::ReleaseCapture;
        }
        let rect = valid_rect.expect("checked above");
        let offset_x = (f64::from(rect.width()) * ratio).round() as i32;
        let new_x = cur.x.saturating_sub(offset_x);
        let new_y = cur.y.saturating_sub(offset_y);
        if let DragPhase::Active(state) = &mut self.phase {
            state.start_cursor = cur;
            state.start_window = (new_x, new_y);
            state.last_pos = (new_x, new_y);
            state.restoring_maximized = false;
        }
        MaximizedRestoreOutcome::MoveTo(new_x, new_y)
    }

    /// 计算普通拖动的新位置；仅当窗口代次有效、仍在匹配拖动且位置变化时更新 `last_pos`。
    pub(crate) fn prepare_normal_move(
        &mut self,
        pointer_id: u32,
        press_seq: u64,
        cur: ScreenPoint,
    ) -> Option<(i32, i32)> {
        if self.window_destroyed {
            return None;
        }
        let DragPhase::Active(state) = &mut self.phase else {
            return None;
        };
        if state.pointer_id != pointer_id
            || state.press_seq != press_seq
            || state.restoring_maximized
        {
            return None;
        }
        let new_x = state
            .start_window
            .0
            .saturating_add(cur.x.saturating_sub(state.start_cursor.x));
        let new_y = state
            .start_window
            .1
            .saturating_add(cur.y.saturating_sub(state.start_cursor.y));
        if (new_x, new_y) == state.last_pos {
            return None;
        }
        state.last_pos = (new_x, new_y);
        Some((new_x, new_y))
    }

    /// 指针释放：仅当 `pointer_id` 匹配当前拖动/捕获或残留捕获时清状态并要求锁外释放捕获。
    pub(crate) fn on_pointer_released(&mut self, pointer_id: u32) -> bool {
        if self.pointer_owns_current_phase(pointer_id) {
            self.phase = DragPhase::Idle;
            if self.stale_capture_pointer == Some(pointer_id) {
                self.stale_capture_pointer = None;
            }
            return true;
        }
        if self.stale_capture_pointer == Some(pointer_id) {
            self.stale_capture_pointer = None;
            return true;
        }
        false
    }

    /// `PointerCanceled` 或 `PointerCaptureLost`：`Some(pid)` 只取消匹配的指针；`None` 兜底全清。
    pub(crate) fn on_pointer_canceled(&mut self, pointer_id: Option<u32>) -> bool {
        match pointer_id {
            Some(pid) => {
                let matched = self.pointer_owns_current_phase(pid);
                if matched {
                    self.phase = DragPhase::Idle;
                }
                if self.stale_capture_pointer == Some(pid) {
                    self.stale_capture_pointer = None;
                }
                matched
            }
            None => {
                let was_active = !matches!(self.phase, DragPhase::Idle);
                self.phase = DragPhase::Idle;
                self.stale_capture_pointer = None;
                was_active
            }
        }
    }

    /// 窗口失活、隐藏、卸载或遮挡浮层切换时的统一取消（不触碰任何 XAML/Win32 API）。
    pub(crate) fn cancel_all(&mut self) -> bool {
        let active_pid = match self.phase {
            DragPhase::Capturing { pointer_id, .. } => Some(pointer_id),
            DragPhase::Active(state) => Some(state.pointer_id),
            DragPhase::Idle => None,
        };
        if let Some(pid) = active_pid {
            self.stale_capture_pointer = Some(pid);
            self.phase = DragPhase::Idle;
            true
        } else {
            false
        }
    }

    /// 窗口销毁时永久作废该代次：取消进行中拖动，并拒绝此后一切旧元素回调。
    pub(crate) fn invalidate_window(&mut self) {
        self.window_destroyed = true;
        self.cancel_all();
    }
}

struct RegisteredDrag {
    hwnd_raw: isize,
    window_gen: u64,
    machine: Weak<Mutex<TitleDragMachine>>,
}

static NEXT_WINDOW_GEN: AtomicU64 = AtomicU64::new(1);
static WINDOW_DRAGS: OnceLock<Mutex<Vec<RegisteredDrag>>> = OnceLock::new();

fn registry() -> &'static Mutex<Vec<RegisteredDrag>> {
    WINDOW_DRAGS.get_or_init(|| Mutex::new(Vec::new()))
}

/// 分配单调递增的顶层窗口代次（避免 HWND 数值复用后旧状态误伤新窗口）。
pub(crate) fn next_window_gen() -> u64 {
    NEXT_WINDOW_GEN.fetch_add(1, Ordering::Relaxed)
}

pub(super) fn register_machine(hwnd_raw: isize, machine: &Arc<Mutex<TitleDragMachine>>) {
    let window_gen = machine
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .window_gen();
    let mut table = registry().lock().unwrap_or_else(|e| e.into_inner());
    table.retain(|entry| entry.machine.strong_count() > 0);
    table.push(RegisteredDrag {
        hwnd_raw,
        window_gen,
        machine: Arc::downgrade(machine),
    });
}

/// 查询 `(hwnd_raw, window_gen)` 是否仍在活跃窗口表中登记（防止句柄复用后旧回调误操作新窗口）。
pub(crate) fn is_window_gen_active(hwnd_raw: isize, window_gen: u64) -> bool {
    let table = registry().lock().unwrap_or_else(|e| e.into_inner());
    table.iter().any(|entry| {
        entry.hwnd_raw == hwnd_raw
            && entry.window_gen == window_gen
            && entry.machine.strong_count() > 0
    })
}

/// 取消指定顶层窗口上全部拖动区的进行中状态（供 `WM_ACTIVATE(WA_INACTIVE)` / 隐藏 / 遮挡浮层调用）。
///
/// 锁序：仅在表锁内克隆存活的 `Arc`，释放表锁后再逐个取消，绝不嵌套加锁或调用平台 API。
pub(crate) fn cancel_for_hwnd(hwnd_raw: isize) {
    let targets: Vec<Arc<Mutex<TitleDragMachine>>> = {
        let mut table = registry().lock().unwrap_or_else(|e| e.into_inner());
        table.retain(|entry| entry.machine.strong_count() > 0);
        table
            .iter()
            .filter(|entry| entry.hwnd_raw == hwnd_raw)
            .filter_map(|entry| entry.machine.upgrade())
            .collect()
    };
    for machine in targets {
        machine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel_all();
    }
}

/// 按 `(hwnd_raw, window_gen)` 精确取消进行中拖动，不误伤句柄复用后的新代次窗口。
pub(crate) fn cancel_for_window_gen(hwnd_raw: isize, window_gen: u64) {
    let targets: Vec<Arc<Mutex<TitleDragMachine>>> = {
        let mut table = registry().lock().unwrap_or_else(|e| e.into_inner());
        table.retain(|entry| entry.machine.strong_count() > 0);
        table
            .iter()
            .filter(|entry| entry.hwnd_raw == hwnd_raw && entry.window_gen == window_gen)
            .filter_map(|entry| entry.machine.upgrade())
            .collect()
    };
    for machine in targets {
        machine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel_all();
    }
}

/// `WM_DESTROY` 时永久作废并注销该 `hwnd` 关联的全部拖动区登记。
pub(crate) fn unregister_hwnd(hwnd_raw: isize) {
    let removed: Vec<Arc<Mutex<TitleDragMachine>>> = {
        let mut table = registry().lock().unwrap_or_else(|e| e.into_inner());
        let mut targets = Vec::new();
        table.retain(|entry| {
            let Some(arc) = entry.machine.upgrade() else {
                return false;
            };
            if entry.hwnd_raw == hwnd_raw {
                targets.push(arc);
                false
            } else {
                true
            }
        });
        targets
    };
    for machine in removed {
        machine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate_window();
    }
}

/// 窗口对象 `close` / `Drop` 时按代次作废并注销，避免误删同句柄值的新代次窗口。
pub(crate) fn unregister_window_gen(hwnd_raw: isize, window_gen: u64) {
    let removed: Vec<Arc<Mutex<TitleDragMachine>>> = {
        let mut table = registry().lock().unwrap_or_else(|e| e.into_inner());
        let mut targets = Vec::new();
        table.retain(|entry| {
            let Some(arc) = entry.machine.upgrade() else {
                return false;
            };
            if entry.hwnd_raw == hwnd_raw && entry.window_gen == window_gen {
                targets.push(arc);
                false
            } else {
                true
            }
        });
        targets
    };
    for machine in removed {
        machine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate_window();
    }
}
