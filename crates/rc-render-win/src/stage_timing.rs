//! 渲染器阶段时间线统计（方案 §4 R-c）。
//!
//! 仅依赖 Rust 标准库、零堆分配、无锁：使用定长栈数组环形缓冲（容量 [`WINDOW`] = 128）
//! 记录最近窗口内两段微秒耗时：
//! - `decode_to_submit_us`：`submit_us.wrapping_sub(decode_done_us)`（自动忽略 `Timestamp(0)` 哨兵与 >10s 异常/回绕值）；
//! - `submit_to_present_us`：`present_done_us.wrapping_sub(submit_us)`（过滤 >10s 异常/回绕值）。
//!
//! 每 [`LOG_INTERVAL_FRAMES`]（300）帧返回 `true`，提示调用方输出一条限频 `tracing::debug!` 摘要日志，
//! 绝不逐帧刷日志，也不在渲染热路径引入锁或堆分配。

/// 滑动窗口样本容量（定长栈数组，零堆分配）。
pub const WINDOW: usize = 128;

/// 限频调试日志触发间隔（帧数）。
pub const LOG_INTERVAL_FRAMES: u64 = 300;

/// 单段阶段耗时的合法上限（10 秒，单位 µs）；超过此值视为哨兵、休眠断层或 32 位回绕垃圾并忽略。
pub const MAX_VALID_DELTA_US: u32 = 10_000_000;

/// 渲染器阶段时间线统计快照（方案 §4 R-c，单位 µs）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StageTimingSnapshot {
    /// 已成功完成 `present()` 并纳入统计的帧总数。
    pub frames: u64,
    /// 因分平面帧缺少 UV 私有数据而被丢弃的过期帧总数。
    pub stale_frames: u64,
    /// 解码完成到提交呈现（`decode_done_ts → submit_us`）耗时 p50（µs）。
    pub decode_to_submit_p50_us: u32,
    /// 解码完成到提交呈现（`decode_done_ts → submit_us`）耗时 p99（µs）。
    pub decode_to_submit_p99_us: u32,
    /// 提交呈现到 `Present` 返回（`submit_us → present_done_us`）耗时 p50（µs）。
    pub submit_to_present_p50_us: u32,
    /// 提交呈现到 `Present` 返回（`submit_us → present_done_us`）耗时 p99（µs）。
    pub submit_to_present_p99_us: u32,
}

/// 固定容量环形样本缓冲（栈/定长数组，零堆分配）。
#[derive(Debug, Clone)]
struct SampleRing {
    samples: [u32; WINDOW],
    len: usize,
    head: usize,
}

impl Default for SampleRing {
    fn default() -> Self {
        Self::new()
    }
}

impl SampleRing {
    const fn new() -> Self {
        Self {
            samples: [0; WINDOW],
            len: 0,
            head: 0,
        }
    }

    #[inline]
    fn push(&mut self, sample_us: u32) {
        self.samples[self.head] = sample_us;
        self.head = (self.head + 1) % WINDOW;
        if self.len < WINDOW {
            self.len += 1;
        }
    }

    /// 计算当前窗口内的 `(p50, p99)`（最近秩法；零堆分配，在栈上拷贝排序）。
    fn percentiles(&self) -> (u32, u32) {
        if self.len == 0 {
            return (0, 0);
        }
        let mut sorted = [0u32; WINDOW];
        let n = self.len;
        sorted[..n].copy_from_slice(&self.samples[..n]);
        sorted[..n].sort_unstable();
        let at = |p: usize| sorted[(n * p).div_ceil(100).max(1) - 1];
        (at(50), at(99))
    }
}

/// 渲染器每帧阶段时间线追踪器（随 `RendererWin` 实例持有，无锁、零堆分配）。
#[derive(Debug, Clone, Default)]
pub(crate) struct StageTimingTracker {
    frames: u64,
    decode_to_submit: SampleRing,
    submit_to_present: SampleRing,
}

impl StageTimingTracker {
    /// 创建空追踪器。
    pub(crate) const fn new() -> Self {
        Self {
            frames: 0,
            decode_to_submit: SampleRing::new(),
            submit_to_present: SampleRing::new(),
        }
    }

    /// 记录一帧的三段 32 位微秒时间戳；每累计 [`LOG_INTERVAL_FRAMES`] 帧返回 `true` 提示打一条限频日志。
    ///
    /// - `decode_done_us == 0` 视为哨兵 `Timestamp(0)`，仅跳过 `decode_to_submit` 段；
    /// - 任一段 `wrapping_sub` 超过 [`MAX_VALID_DELTA_US`]（10s）均自动忽略，防止异常/回绕污染分位。
    pub(crate) fn record(
        &mut self,
        decode_done_us: u32,
        submit_us: u32,
        present_done_us: u32,
    ) -> bool {
        self.frames = self.frames.saturating_add(1);
        if decode_done_us != 0 {
            let d2s = submit_us.wrapping_sub(decode_done_us);
            if d2s <= MAX_VALID_DELTA_US {
                self.decode_to_submit.push(d2s);
            }
        }
        let s2p = present_done_us.wrapping_sub(submit_us);
        if s2p <= MAX_VALID_DELTA_US {
            self.submit_to_present.push(s2p);
        }
        self.frames > 0 && self.frames.is_multiple_of(LOG_INTERVAL_FRAMES)
    }

    /// 生成当前窗口的统计快照（无堆分配）。
    pub(crate) fn snapshot(&self, stale_frames: u64) -> StageTimingSnapshot {
        let (decode_to_submit_p50_us, decode_to_submit_p99_us) =
            self.decode_to_submit.percentiles();
        let (submit_to_present_p50_us, submit_to_present_p99_us) =
            self.submit_to_present.percentiles();
        StageTimingSnapshot {
            frames: self.frames,
            stale_frames,
            decode_to_submit_p50_us,
            decode_to_submit_p99_us,
            submit_to_present_p50_us,
            submit_to_present_p99_us,
        }
    }
}

#[cfg(test)]
#[path = "stage_timing_tests.rs"]
mod tests;
