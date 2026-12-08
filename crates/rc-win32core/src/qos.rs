//! MMCSS 线程调度优先级封装，用于降低多媒体工作线程的调度抖动。

#![allow(unsafe_code)]

use std::cell::Cell;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
};

struct MmcssGuard(Cell<Option<HANDLE>>);

impl MmcssGuard {
    const fn new() -> Self {
        Self(Cell::new(None))
    }

    fn is_registered(&self) -> bool {
        self.0.get().is_some()
    }

    fn set(&self, handle: HANDLE) {
        self.0.set(Some(handle));
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            // SAFETY: 句柄由当前线程注册成功返回，线程退出前配对撤销。
            let _ = unsafe { AvRevertMmThreadCharacteristics(handle) };
        }
    }
}

thread_local! {
    static THREAD_MMCSS: MmcssGuard = const { MmcssGuard::new() };
}

fn register_current_thread(task_name: PCWSTR, label: &str) {
    THREAD_MMCSS.with(|guard| {
        // 同一线程重复进入时跳过，避免重复占用 MMCSS 任务槽位。
        if guard.is_registered() {
            return;
        }
        let mut task_index = 0u32;
        // SAFETY: 传入静态以 NUL 结尾的宽字符串与有效可变指针。
        match unsafe { AvSetMmThreadCharacteristicsW(task_name, &mut task_index) } {
            Ok(handle) if !handle.is_invalid() => {
                guard.set(handle);
            }
            Ok(_) => {
                tracing::debug!("[qos] MMCSS({label}) 返回无效句柄，保持普通调度");
            }
            Err(err) => {
                tracing::debug!("[qos] MMCSS({label}) 注册失败，保持普通调度：{err}");
            }
        }
    });
}

/// 将当前视频或网络关键线程注册为 MMCSS `Games` 任务以降低调度抖动。
pub fn promote_current_thread_qos() {
    register_current_thread(w!("Games"), "Games");
}

/// 将当前音频采集或播放线程注册为 MMCSS `Pro Audio` 任务以降低调度抖动。
pub fn promote_current_thread_audio() {
    register_current_thread(w!("Pro Audio"), "Pro Audio");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn promote_is_idempotent_on_same_thread() {
        let handle = std::thread::spawn(|| {
            promote_current_thread_qos();
            let first_registered = THREAD_MMCSS.with(MmcssGuard::is_registered);
            // 重复调用应保持同一份注册状态且不触发异常。
            promote_current_thread_qos();
            promote_current_thread_audio();
            let second_registered = THREAD_MMCSS.with(MmcssGuard::is_registered);
            assert_eq!(first_registered, second_registered);
        });
        handle.join().expect("工作线程应正常退出");
    }

    #[test]
    fn audio_thread_promotion_cleans_up_on_exit() {
        let handle = std::thread::spawn(|| {
            promote_current_thread_audio();
            promote_current_thread_audio();
        });
        handle.join().expect("音频线程应正常退出");
    }
}
