//! 线程相关的 Win32 小工具：线程 CPU 时间，以及拿它判断一段活是不是在显卡上干。
//!
//! 编码 / 解码这类活是真在显卡上干、还是在 CPU 上干，看调用线程的 CPU 时间比看墙钟准：
//! 走显卡时线程主要在等结果，CPU 时间远小于墙钟时间；CPU 上的活两者几乎相等。
//! 后端能力的探测和 `hw-loop` 都靠这个判定（见 [`ThreadWork::runs_off_cpu`]）。

#![allow(unsafe_code)]

use std::time::Duration;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};

/// 当前线程从创建至今用掉的 CPU 时间（内核态 + 用户态）。
pub fn thread_cpu_time() -> Duration {
    let to_u64 =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // 传的是当前线程的伪句柄，不会失败；真失败了按「没花 CPU 时间」算
    unsafe {
        if GetThreadTimes(
            GetCurrentThread(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
        .is_err()
        {
            return Duration::ZERO;
        }
    }
    // FILETIME 的单位是 100 ns
    Duration::from_nanos((to_u64(kernel) + to_u64(user)) * 100)
}

/// 一段活（若干次调用）的墙钟时间与调用线程的 CPU 时间合计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThreadWork {
    /// 调用次数。
    pub calls: u32,
    /// 墙钟时间合计。
    pub wall: Duration,
    /// 调用线程的 CPU 时间合计。
    pub cpu: Duration,
}

/// CPU 时间拢共不到这个数就当「线程没干活」。线程 CPU 时间按系统时钟节拍记账（十几毫秒一跳），
/// 总量小的时候误差大；几十帧有分量的编解码，CPU 上的活不可能只花这么点。
const IDLE_CPU: Duration = Duration::from_millis(20);

impl ThreadWork {
    /// 记一次调用。
    pub fn add(&mut self, wall: Duration, cpu: Duration) {
        self.calls += 1;
        self.wall += wall;
        self.cpu += cpu;
    }

    /// 像不像在显卡上跑。
    ///
    /// 要同时满足：真调过、墙钟不为零；并且「CPU 时间不到墙钟的一半」或「CPU 时间拢共不到
    /// 一跳」（见 [`IDLE_CPU`]）。软件编解码是 CPU 吃紧的活，单线程下线程的 CPU 时间几乎
    /// 等于墙钟时间，两条都不满足。
    pub fn runs_off_cpu(&self) -> bool {
        if self.calls == 0 || self.wall.is_zero() {
            return false;
        }
        self.cpu * 2 < self.wall || self.cpu < IDLE_CPU
    }
}

/// 平均每次调用多少毫秒（没调过按 0）。
pub fn per_call_ms(total: Duration, calls: u32) -> f64 {
    if calls == 0 {
        return 0.0;
    }
    total.as_secs_f64() * 1000.0 / f64::from(calls)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_time_is_monotonic_and_tracks_real_work() {
        let before = thread_cpu_time();
        let mut accumulator = 0u64;
        for index in 0..20_000_000u64 {
            accumulator = accumulator.wrapping_add(index ^ accumulator);
        }
        let after = thread_cpu_time();
        assert_ne!(accumulator, 0, "别让编译器把循环优化掉");
        assert!(after > before, "空转 2000 万次总得花点 CPU 时间");
    }

    fn work(calls: u32, wall_ms: u64, cpu_ms: u64) -> ThreadWork {
        ThreadWork {
            calls,
            wall: Duration::from_millis(wall_ms),
            cpu: Duration::from_millis(cpu_ms),
        }
    }

    #[test]
    fn work_on_the_gpu_leaves_the_thread_mostly_idle() {
        // 显卡解码：线程主要在等，CPU 时间不到墙钟一半
        assert!(work(60, 120, 15).runs_off_cpu());
        // 节拍量化：墙钟很短、CPU 时间读数才一跳多，也判成显卡
        assert!(work(60, 30, 15).runs_off_cpu());
        assert!(
            work(90, 75, 31).runs_off_cpu(),
            "0.35 ms / 0.84 ms（实测 H.264 硬解）"
        );
    }

    #[test]
    fn work_on_the_cpu_keeps_the_thread_busy() {
        // 软件解码：单线程下 CPU 时间接近墙钟
        assert!(!work(60, 480, 430).runs_off_cpu());
        assert!(!work(60, 100, 55).runs_off_cpu(), "CPU 时间超过墙钟一半");
        assert!(
            !work(60, 590, 580).runs_off_cpu(),
            "HEVC 扩展解码器实测的样子"
        );
        // 没调过、墙钟为 0：不下结论
        assert!(!work(0, 100, 0).runs_off_cpu());
        assert!(!work(60, 0, 0).runs_off_cpu());
        assert!(!ThreadWork::default().runs_off_cpu());
    }

    #[test]
    fn per_call_average_handles_zero_calls() {
        let mut total = ThreadWork::default();
        assert_eq!(per_call_ms(total.wall, total.calls), 0.0);
        total.add(Duration::from_millis(300), Duration::from_millis(100));
        total.add(Duration::from_millis(100), Duration::from_millis(300));
        assert_eq!(total.calls, 2);
        assert_eq!(per_call_ms(total.wall, total.calls), 200.0);
        assert_eq!(per_call_ms(total.cpu, total.calls), 200.0);
    }
}
