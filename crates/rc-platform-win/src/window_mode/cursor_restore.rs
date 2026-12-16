//! 虚拟屏单应用窗口模式异步光标归还线程与几何工具（从 `input_router.rs` 独立拆出以严守单文件行数红线）。
//!
//! 并发与无死锁不变量：
//! - 全部 `GetCursorPos` / `SetCursorPos` 均在锁外执行；
//! - 单调 `generation` 防止高频注入与定时归还之间的 TOCTOU/ABA；
//! - 物理屏移动超过 `8px` 自动识别本地用户接管，绝不抢回鼠标。

#![allow(unsafe_code)] // GetCursorPos / SetCursorPos FFI 边界

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SetCursorPos};

pub(super) const CURSOR_RESTORE_DELAY_CLICK_MOVE: Duration = Duration::from_millis(180);
pub(super) const CURSOR_RESTORE_DELAY_WHEEL: Duration = Duration::from_millis(20);
pub(super) const CURSOR_RESTORE_DELAY_DRAG_HOLD: Duration = Duration::from_millis(3_000);
pub(super) const CURSOR_RESTORE_DELAY_DRAG_RELEASE: Duration = Duration::from_millis(120);
const PHYSICAL_TAKEOVER_DISTANCE_PX: i32 = 8;
const VIRTUAL_DISPLAY_EDGE_INSET_PX: i32 = 2;

/// 将窗口注入矩形钳制在隔离虚拟显示器安全内缩边界内（四周内缩 2px 防指针溢回物理屏）。
pub(crate) fn clamp_window_bounds_to_virtual_display(
    win: (i32, i32, u32, u32),
    vd: (i32, i32, u32, u32),
) -> (f64, f64, u32, u32) {
    let vd_l = vd.0.saturating_add(VIRTUAL_DISPLAY_EDGE_INSET_PX);
    let vd_t = vd.1.saturating_add(VIRTUAL_DISPLAY_EDGE_INSET_PX);
    let vd_r =
        vd.0.saturating_add(vd.2 as i32)
            .saturating_sub(VIRTUAL_DISPLAY_EDGE_INSET_PX);
    let vd_b =
        vd.1.saturating_add(vd.3 as i32)
            .saturating_sub(VIRTUAL_DISPLAY_EDGE_INSET_PX);
    if vd_r <= vd_l || vd_b <= vd_t {
        return (win.0 as f64, win.1 as f64, win.2.max(1), win.3.max(1));
    }
    let w_l = win.0;
    let w_t = win.1;
    let w_r = win.0.saturating_add(win.2 as i32);
    let w_b = win.1.saturating_add(win.3 as i32);
    let cl = w_l.max(vd_l);
    let ct = w_t.max(vd_t);
    let cr = w_r.min(vd_r);
    let cb = w_b.min(vd_b);
    if cr > cl && cb > ct {
        (cl as f64, ct as f64, (cr - cl) as u32, (cb - ct) as u32)
    } else {
        (win.0 as f64, win.1 as f64, win.2.max(1), win.3.max(1))
    }
}

pub(crate) fn is_point_in_any_rect(pt: (i32, i32), rects: &[(i32, i32, i32, i32)]) -> bool {
    rects
        .iter()
        .any(|&(l, t, r, b)| pt.0 >= l && pt.0 < r && pt.1 >= t && pt.1 < b)
}

pub(crate) fn cursor_distance_exceeds(a: (i32, i32), b: (i32, i32), threshold: i32) -> bool {
    let dx = (a.0 - b.0).abs();
    let dy = (a.1 - b.1).abs();
    dx > threshold || dy > threshold
}

pub(super) fn managed_vd_rects() -> Vec<(i32, i32, i32, i32)> {
    rc_vdd_win::list_managed_displays()
        .into_iter()
        .map(|d| {
            let l = d.origin_x.round() as i32;
            let t = d.origin_y.round() as i32;
            (
                l,
                t,
                l.saturating_add(d.physical_width as i32),
                t.saturating_add(d.physical_height as i32),
            )
        })
        .collect()
}

pub(super) fn current_os_cursor_pos() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt) }.ok()?;
    Some((pt.x, pt.y))
}

#[derive(Default)]
struct CursorRestoreState {
    saved_physical_pos: Option<(i32, i32)>,
    last_injected_pos: Option<(i32, i32)>,
    generation: u64,
    deadline: Option<Instant>,
    stop: bool,
}

/// 异步防阻塞光标归还线程（对齐 macOS 静默输入路由）。
pub(super) struct CursorRestoreWorker {
    shared: Arc<(Mutex<CursorRestoreState>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl CursorRestoreWorker {
    pub(super) fn new() -> Self {
        Self {
            shared: Arc::new((Mutex::new(CursorRestoreState::default()), Condvar::new())),
            thread: None,
        }
    }

    fn ensure_started(&mut self) {
        if self.thread.is_some() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        self.thread = thread::Builder::new()
            .name("rc-win-cursor-restore".to_string())
            .spawn(move || cursor_restore_loop(shared))
            .ok();
    }

    pub(super) fn note_pre_inject_cursor(&self, cur_pt: (i32, i32), on_virtual_display: bool) {
        let (lock, _) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.generation = st.generation.wrapping_add(1);
        st.deadline = None;
        if !on_virtual_display {
            st.saved_physical_pos = Some(cur_pt);
        }
    }

    pub(super) fn schedule_after_inject(
        &mut self,
        expected_target_pt: Option<(i32, i32)>,
        delay: Duration,
    ) {
        self.ensure_started();
        let (lock, cvar) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.saved_physical_pos.is_none() {
            return;
        }
        st.generation = st.generation.wrapping_add(1);
        if let Some(pt) = expected_target_pt {
            st.last_injected_pos = Some(pt);
        }
        st.deadline = Some(Instant::now() + delay);
        cvar.notify_one();
    }

    pub(super) fn restore_immediately(&self, force_on_vd_teardown: bool) {
        let (saved, last_inj) = {
            let (lock, _) = &*self.shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.generation = st.generation.wrapping_add(1);
            st.deadline = None;
            (st.saved_physical_pos.take(), st.last_injected_pos.take())
        };
        let Some((sx, sy)) = saved else {
            return;
        };
        if force_on_vd_teardown {
            // 虚拟屏拔除瞬间 OS 会把指针挤回物理屏边缘且托管表已清空，此时直接安全归还已保存的物理屏原位。
            let _ = unsafe { SetCursorPos(sx, sy) };
            return;
        }
        let Some(cur) = current_os_cursor_pos() else {
            return;
        };
        let vds = managed_vd_rects();
        let on_vd = is_point_in_any_rect(cur, &vds);
        if on_vd
            || last_inj.is_some_and(|inj| {
                !cursor_distance_exceeds(cur, inj, PHYSICAL_TAKEOVER_DISTANCE_PX)
            })
        {
            let _ = unsafe { SetCursorPos(sx, sy) };
        }
    }
}

impl Drop for CursorRestoreWorker {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            st.deadline = None;
            cvar.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn cursor_restore_loop(shared: Arc<(Mutex<CursorRestoreState>, Condvar)>) {
    let (lock, cvar) = &*shared;
    loop {
        let (target_gen, saved_opt, last_inj_opt) = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if st.stop {
                    return;
                }
                match st.deadline {
                    None => {
                        st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                    Some(dl) => {
                        let now = Instant::now();
                        if now < dl {
                            let (next_st, _) = cvar
                                .wait_timeout(st, dl - now)
                                .unwrap_or_else(|e| e.into_inner());
                            st = next_st;
                        } else {
                            st.deadline = None;
                            break (st.generation, st.saved_physical_pos, st.last_injected_pos);
                        }
                    }
                }
            }
        };

        let Some((sx, sy)) = saved_opt else {
            continue;
        };
        let Some(cur) = current_os_cursor_pos() else {
            continue;
        };
        let vds = managed_vd_rects();
        let on_vd = is_point_in_any_rect(cur, &vds);

        // 指针不在虚拟屏上：若从未将指针移至虚拟屏（如纯滚轮事件）或本地用户已在物理屏移动超过 8px，
        // 绝不将用户物理屏鼠标拉回旧坐标。
        if !on_vd
            && last_inj_opt
                .is_none_or(|inj| cursor_distance_exceeds(cur, inj, PHYSICAL_TAKEOVER_DISTANCE_PX))
        {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.generation == target_gen {
                st.saved_physical_pos = None;
                st.last_injected_pos = None;
            }
            continue;
        }

        // 复检 generation 消除 TOCTOU/ABA 竞态，确认期间无新远端输入再离锁归还
        let should_restore = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.stop || st.generation != target_gen {
                false
            } else {
                st.saved_physical_pos = None;
                st.last_injected_pos = None;
                true
            }
        };
        if should_restore {
            let _ = unsafe { SetCursorPos(sx, sy) };
        }
    }
}
