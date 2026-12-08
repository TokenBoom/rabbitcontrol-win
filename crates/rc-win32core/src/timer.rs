//! Windows 高精度多媒体定时器封装，用于将系统时钟分辨率收敛到毫秒级。

#![allow(unsafe_code)]

use std::cell::Cell;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod, TIMERR_NOERROR};
use windows::Win32::System::Threading::{
    CreateWaitableTimerExW, SetWaitableTimerEx, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, TIMER_ALL_ACCESS,
};

/// 进程作用域或局部作用域的高精度定时器守卫，析构时成对归还精度请求。
pub struct HighResTimerGuard {
    period_ms: u32,
    active: bool,
}

impl HighResTimerGuard {
    /// 请求指定毫秒精度的系统定时器；失败时静默降级而不中断主流程。
    pub fn new(period_ms: u32) -> Self {
        let period_ms = period_ms.max(1);
        // SAFETY: 传入正整数周期参数；仅在返回无错误码时标记为已激活以保证析构配对。
        let active = unsafe { timeBeginPeriod(period_ms) == TIMERR_NOERROR };
        Self { period_ms, active }
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: 与构造阶段成功激活的相同周期参数严格配对调用。
            unsafe {
                let _ = timeEndPeriod(self.period_ms);
            }
        }
    }
}

/// 在进程生命周期内幂等开启 1ms 系统定时器分辨率，消除短睡眠的 15.6ms 节拍抖动。
pub fn enable_high_res_timer() {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    let _ = ENABLED.get_or_init(|| {
        // SAFETY: 进程级一次性请求 1ms 定时器精度，进程退出时由操作系统自动回收。
        unsafe { timeBeginPeriod(1) == TIMERR_NOERROR }
    });
}

struct ThreadWaitableTimer(Cell<Option<HANDLE>>);

impl ThreadWaitableTimer {
    const fn new() -> Self {
        Self(Cell::new(None))
    }

    fn get_or_create(&self) -> Option<HANDLE> {
        if let Some(handle) = self.0.get() {
            return Some(handle);
        }
        // 优先申请高分辨率可等待定时器，Win10 1803 之前版本回退普通可等待定时器。
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .or_else(|_| CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0))
        }
        .ok()
        .filter(|h| !h.is_invalid())?;
        self.0.set(Some(handle));
        Some(handle)
    }
}

impl Drop for ThreadWaitableTimer {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            let _ = unsafe { CloseHandle(handle) };
        }
    }
}

thread_local! {
    static WAITABLE_TIMER: ThreadWaitableTimer = const { ThreadWaitableTimer::new() };
}

/// 精确定时等待到指定截止时刻，先通过高精度可等待定时器睡眠至前 1 ms，再自旋对齐。
pub fn precise_wait_until(deadline: Instant) {
    let now = Instant::now();
    if deadline <= now {
        return;
    }

    let remaining = deadline.duration_since(now);
    if remaining > Duration::from_millis(2) {
        let sleep_dur = remaining - Duration::from_millis(1);
        let waited = WAITABLE_TIMER.with(|timer| {
            let Some(handle) = timer.get_or_create() else {
                return false;
            };
            // Windows 负值表示相对当前时间的 100 ns 间隔。
            let ticks_100ns = (sleep_dur.as_nanos() / 100).min(i64::MAX as u128) as i64;
            if ticks_100ns <= 0 {
                return false;
            }
            let due_time = -ticks_100ns;
            let set_ok =
                unsafe { SetWaitableTimerEx(handle, &due_time, 0, None, None, None, 0) }.is_ok();
            if !set_ok {
                return false;
            }
            let _ = unsafe { WaitForSingleObject(handle, INFINITE) };
            true
        });
        if !waited {
            std::thread::sleep(sleep_dur);
        }
    }

    while Instant::now() < deadline {
        std::hint::spin_loop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precise_wait_until_hits_deadline_without_overshoot() {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(5);
        precise_wait_until(deadline);
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(5));
        assert!(elapsed < Duration::from_millis(50));
    }

    #[test]
    fn precise_wait_until_returns_immediately_for_past_deadline() {
        let start = Instant::now();
        precise_wait_until(start - Duration::from_millis(1));
        assert!(start.elapsed() < Duration::from_millis(5));
    }
}
