//! Windows 能力探测子进程运行器（统一截止时间、无黑窗与 Job Object 强回收）。
//!
//! - 统一约束在 Core 20s 租约以内：强制重检外锁等待 ≤ 2s（非强制冷启动被动等待 ≤ 12s），子进程总运行窗口 ≤ 17s，留足回收与写盘余量；
//! - 传 `CREATE_NO_WINDOW` 避免后台重检弹出闪烁控制台黑窗；
//! - 清除 `RC_ENCODER` 与 `RC_DECODER` 环境变量确保子进程始终以规范生产策略（编码 Auto + 解码原厂优先）
//!   落盘正式 `v6` 缓存（与父进程未设或 `auto`/`native` 100% 一致），并置 `RC_CLI_PROBE_CAPS=1`
//!   跳过子进程重复执行迁移清旧；
//! - 挂载 [`rc_win32core::job::ChildJobGuard`] 确保父进程崩溃或超时时整棵子进程树被立即回收；
//! - 明确区分 `CliMissing`（仅此时允许在开发/单测环境退回本进程探测）与 `FailedOrTimedOut`
//!   （严禁子进程失败或超时后在 UI / Agent 进程内重复整轮 GPU 探测）。

use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Win32 `CREATE_NO_WINDOW` 创建标志：禁止后台探测子进程闪现控制台窗口。
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 跨进程缓存文件 I/O 短锁等待上限（后台探测与落盘路径）。
pub(crate) const CACHE_IO_LOCK_BUDGET: Duration = Duration::from_secs(2);

/// 跨进程缓存文件 I/O 交互式快速等待上限（UI 线程切卡与 500ms IPC 重载路径，防阻塞）。
pub(crate) const CACHE_IO_LOCK_FAST_BUDGET: Duration = Duration::from_millis(150);

/// 跨进程 GPU 探测外锁等待上限（强制重检 `force == true`，严格 ≤ 2s）。
pub(crate) const PROBE_LOCK_BUDGET: Duration = Duration::from_secs(2);

/// 跨进程 GPU 探测外锁被动等待上限（非强制冷启动 `force == false`，允许等待同机另一进程
/// 3–6s 的 `rc-cli probe-caps` 完成并直接复用其结果，防双进程并发启动误触 Core 熔断）。
pub(crate) const PROBE_LOCK_PASSIVE_BUDGET: Duration = Duration::from_secs(12);

/// 单轮能力探测从起点算起的绝对预算（17s，为回收与发布留 3s 余量，严格短于 Core 20s 租约）。
pub(crate) const PROBE_TOTAL_BUDGET: Duration = Duration::from_secs(17);

/// 外部探测子进程执行结果三态分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeChildOutcome {
    /// 子进程正常退出且返回成功状态码。
    Succeeded,
    /// 同目录未找到 `rc-cli.exe`（例如独立单测二进制环境），可按需退回本进程探测。
    CliMissing,
    /// 子进程存在但启动失败、异常退出或达到 `deadline` 被强杀回收（禁止在父进程内重探）。
    FailedOrTimedOut,
}

/// 启动同目录 `rc-cli.exe probe-caps` 并等待至 `deadline`；超时先经 Job Object 强杀并完整回收。
pub(crate) fn spawn_probe_child_and_wait(deadline: Instant) -> ProbeChildOutcome {
    if Instant::now() >= deadline {
        return ProbeChildOutcome::FailedOrTimedOut;
    }
    let Ok(exe) = std::env::current_exe() else {
        return ProbeChildOutcome::CliMissing;
    };
    let Some(dir) = exe.parent() else {
        return ProbeChildOutcome::CliMissing;
    };
    let cli = dir.join("rc-cli.exe");
    if !cli.is_file() {
        return ProbeChildOutcome::CliMissing;
    }

    let Ok(mut child) = Command::new(&cli)
        .arg("probe-caps")
        .creation_flags(CREATE_NO_WINDOW)
        .env_remove("RC_ENCODER")
        .env_remove("RC_DECODER")
        .env("RC_CLI_PROBE_CAPS", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return ProbeChildOutcome::FailedOrTimedOut;
    };

    let job = rc_win32core::job::ChildJobGuard::attach(&child);

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    ProbeChildOutcome::Succeeded
                } else {
                    ProbeChildOutcome::FailedOrTimedOut
                };
            }
            Ok(None) if Instant::now() < deadline => {
                let remain = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(remain.min(Duration::from_millis(100)));
            }
            _ => {
                if let Some(ref job_guard) = job {
                    job_guard.terminate(1);
                }
                let _ = child.kill();
                let _ = child.wait();
                return ProbeChildOutcome::FailedOrTimedOut;
            }
        }
    }
}
