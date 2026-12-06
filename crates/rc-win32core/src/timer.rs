//! Windows 高精度多媒体定时器封装，用于将系统时钟分辨率收敛到毫秒级。

#![allow(unsafe_code)]

use std::sync::OnceLock;

use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod, TIMERR_NOERROR};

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
