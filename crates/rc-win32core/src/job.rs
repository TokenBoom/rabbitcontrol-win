//! Win32 Job Object 子进程生命周期守卫（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`）。
//!
//! 安全性：`unsafe` 严格限于 `CreateJobObjectW` / `SetInformationJobObject` /
//! `AssignProcessToJobObject` / `TerminateJobObject` / `CloseHandle` 投影调用；
//! 句柄由 RAII [`ChildJobGuard`] 独占拥有并在 `Drop` 时成对关闭，绝不泄漏。

#![allow(unsafe_code)]

use std::os::windows::io::AsRawHandle;
use std::process::Child;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

/// 绑定到单个探测子进程的 Win32 Job Object 守卫。
///
/// - 构造时启用 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`，确保父进程崩溃或提前退出时
///   子进程（及其潜在孙进程）自动由内核清理，不遗留孤儿进程占用 GPU 会话；
/// - 超时可调用 [`Self::terminate`] 一次性终止整棵子进程树。
pub struct ChildJobGuard {
    handle: HANDLE,
}

// SAFETY: Win32 Job Object 内核句柄不绑定创建线程，可安全跨线程转移/释放。
unsafe impl Send for ChildJobGuard {}

impl ChildJobGuard {
    /// 创建带 `KILL_ON_JOB_CLOSE` 的 Job Object 并把 `child` 纳入管理。
    ///
    /// 若系统策略禁止嵌套 Job（如旧版容器/受限宿主）导致 `AssignProcessToJobObject` 失败，
    /// 返回 `None` 并安全关闭句柄，调用方仍可退回直接 `child.kill()`。
    pub fn attach(child: &Child) -> Option<Self> {
        Self::attach_raw(HANDLE(child.as_raw_handle()))
    }

    /// 创建带 `KILL_ON_JOB_CLOSE` 的 Job Object 并把原始进程句柄 `proc_handle` 纳入管理。
    pub fn attach_raw(proc_handle: HANDLE) -> Option<Self> {
        if proc_handle.is_invalid() {
            return None;
        }
        let handle = unsafe { CreateJobObjectW(None, None) }.ok()?;
        let guard = Self { handle };

        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let info_len = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
        if unsafe {
            SetInformationJobObject(
                guard.handle,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                info_len,
            )
        }
        .is_err()
        {
            return None;
        }

        if unsafe { AssignProcessToJobObject(guard.handle, proc_handle) }.is_err() {
            return None;
        }
        Some(guard)
    }

    /// 显式终止 Job 内全部进程（超时回收用）。
    pub fn terminate(&self, exit_code: u32) {
        let _ = unsafe { TerminateJobObject(self.handle, exit_code) };
    }
}

impl Drop for ChildJobGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            let _ = unsafe { CloseHandle(self.handle) };
            self.handle = HANDLE::default();
        }
    }
}
