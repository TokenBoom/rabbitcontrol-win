//! `vsync = false` 下的轻量防突发节拍平滑器（纯 Rust，零分配、零锁）。
//!
//! 在不开启 VSync 同步等待的前提下，吸收编码/网络/解码链路带来的早到突发帧：
//! - 空闲/首帧/唤醒（距上帧 `>= 2T`）：0ms 立即放行，不增加首帧/跟手延迟；
//! - 正常或略晚到达（`now >= prev + T`）：0ms 立即放行并软锚定在 `now`；
//! - 过早紧贴前帧到达（`now < prev + T`）：最多等待 `min(prev + T - now, T / 2)` 错开同一刷新周期。

use std::time::{Duration, Instant};

/// 防突发节拍器。
#[derive(Debug, Clone)]
pub(crate) struct AntiBurstPacer {
    fps: u32,
    period: Duration,
    next_slot: Option<Instant>,
}

impl AntiBurstPacer {
    pub(crate) fn new(fps: u32) -> Self {
        let clamped = fps.clamp(30, 480);
        let period = Duration::from_nanos(1_000_000_000 / u64::from(clamped));
        Self {
            fps: clamped,
            period,
            next_slot: None,
        }
    }

    pub(crate) fn fps(&self) -> u32 {
        self.fps
    }

    /// 仅计算本次应等待的时长（不修改锚点），避免帧最终被跳过/超时/失败时污染下一帧节拍。
    pub(crate) fn peek_wait(&self, now: Instant) -> Duration {
        let Some(prev) = self.next_slot else {
            return Duration::ZERO;
        };
        if now.saturating_duration_since(prev) >= self.period.saturating_mul(2) {
            return Duration::ZERO;
        }
        let target = prev + self.period;
        if now < target {
            let max_wait = self.period / 2;
            (target - now).min(max_wait)
        } else {
            Duration::ZERO
        }
    }

    /// 帧实际成功提交 `Present` 后以真实提交时刻重锚（绝不在未呈现的过期/跳过帧上推进锚点）。
    pub(crate) fn commit(&mut self, presented_at: Instant) {
        self.next_slot = Some(presented_at);
    }

    pub(crate) fn reset(&mut self) {
        self.next_slot = None;
    }
}

/// 在锁外等待到目标节拍时刻（严格受 `period / 2 <= 16.7ms` 封顶，避免阻塞渲染锁）。
pub(crate) fn pace_sleep_until(target: Instant) {
    loop {
        let now = Instant::now();
        if now >= target {
            return;
        }
        let rem = target - now;
        if rem > Duration::from_micros(300) {
            std::thread::sleep(rem - Duration::from_micros(300));
        } else {
            std::hint::spin_loop();
        }
    }
}

#[cfg(test)]
#[path = "pacing_tests.rs"]
mod tests;
