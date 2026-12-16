//! Session 0 守护服务与提权 CLI 复用的虚拟显示器官方驱动安全安装与干净卸载。
//!
//! 安全与并发不变量：
//! - 与自更新共用 [`crate::updater::SystemInstallGuard`] 进程级互斥，并设置 `VDD_DRIVER_OP_IN_FLIGHT`
//!   在 [`DaemonVddManager::plug_slot`]（持 `op_lock`）处原子拦截并发重开驱动句柄；
//! - 绝不对不可信调用方路径调用裸 `fs::copy`：先 `ensure_protected_dir(&update_stage_dir())`，
//!   再经 `rc_win32core::wintrust::safe_copy_regular_file_capped` 句柄级隔离拷贝后，在隔离副本上
//!   强制复核写死 `PARSEC_VDD_045_SHA256` 与 `WinVerifyTrust` Authenticode 离线签名；
//! - 整段操作受单一总时间预算（55s，严格小于客户端 70s 管道超时）与 `stop_event` 双重约束，
//!   所有子进程均纳入 Win32 Job Object，SCM 停服可在 `< 1s` 内终止并回收，绝不卡死 `pipe_thread.join()`；
//! - 绝不在持 `DaemonVddManager::op_lock` 期间等待外部子进程。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::HANDLE;

use rc_appcore::daemon_ipc::DaemonVddOpResult;
use rc_vdd_win::installer::{
    install_parsec_vdd_from_staged_sync, uninstall_parsec_vdd_elevated_sync, VddUninstallOutcome,
    MAX_VDD_INSTALLER_BYTES, PARSEC_VDD_045_SHA256,
};

use crate::registry;
use crate::updater::SystemInstallGuard;
use crate::vdd::DaemonVddManager;

/// 服务端单次驱动安装或卸载总时间预算（55s，严格小于客户端 70s IPC 超时）。
const VDD_DRIVER_OP_BUDGET: Duration = Duration::from_secs(55);

/// 标记当前是否有 VDD 驱动安装/卸载在途（供 `DaemonVddManager::plug_slot` 原子拦截）。
static VDD_DRIVER_OP_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// 当前是否正处于虚拟显示器驱动安装或卸载阶段。
pub fn is_driver_op_in_flight() -> bool {
    VDD_DRIVER_OP_IN_FLIGHT.load(Ordering::Acquire)
}

struct VddOpFlagGuard;

impl VddOpFlagGuard {
    fn acquire() -> Self {
        VDD_DRIVER_OP_IN_FLIGHT.store(true, Ordering::Release);
        Self
    }
}

impl Drop for VddOpFlagGuard {
    fn drop(&mut self) {
        VDD_DRIVER_OP_IN_FLIGHT.store(false, Ordering::Release);
    }
}

struct StagedFileCleanup(PathBuf);

impl Drop for StagedFileCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn validate_installer_path(installer_path: &str) -> Result<PathBuf, String> {
    let trimmed = installer_path.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err("驱动安装包路径为空或包含非法控制字符".to_string());
    }
    let path = PathBuf::from(trimmed);
    let is_exe = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return Err("虚拟显示器驱动安装包必须为 .exe 文件".to_string());
    }
    Ok(path)
}

fn stage_and_verify_installer(src_path: &Path) -> Result<StagedFileCleanup, String> {
    let stage_dir = registry::ensure_protected_dir(&crate::updater::update_stage_dir())?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let staged_path = stage_dir.join(format!("rc-vdd-{}-{stamp}.exe", std::process::id()));
    let cleanup = StagedFileCleanup(staged_path.clone());

    let _copied = rc_win32core::wintrust::safe_copy_regular_file_capped(
        src_path,
        &staged_path,
        MAX_VDD_INSTALLER_BYTES,
    )?;

    // 在 SYSTEM+BA 独占目录的隔离副本上强制复核写死 SHA-256 与 Authenticode 数字签名（彻底消除 TOCTOU）
    let _size = rc_appcore::updater::verify_file_sha256(
        &staged_path,
        PARSEC_VDD_045_SHA256,
        MAX_VDD_INSTALLER_BYTES,
    )?;
    rc_win32core::wintrust::verify_authenticode_signature(&staged_path)?;

    Ok(cleanup)
}

/// Session 0 守护服务 IPC 入口：隔离校验并静默安装官方 Parsec VDD 驱动。
pub fn handle_vdd_install_driver(
    installer_path: &str,
    vdd: &DaemonVddManager,
    stop_event: HANDLE,
) -> Result<DaemonVddOpResult, String> {
    let Some(_sys_guard) = SystemInstallGuard::try_acquire() else {
        return Err("守护服务已有系统更新或驱动安装/卸载任务正在执行，请稍候重试".to_string());
    };
    let _vdd_flag = VddOpFlagGuard::acquire();

    let deadline = Instant::now() + VDD_DRIVER_OP_BUDGET;
    let src_path = validate_installer_path(installer_path)?;
    let staged = stage_and_verify_installer(&src_path)?;

    tracing::info!(
        "[rc-daemon-vdd] 官方 Parsec VDD 安装包校验通过（SHA-256 + Authenticode），开始安装"
    );
    let install_res = install_parsec_vdd_from_staged_sync(&staged.0, deadline, Some(stop_event));
    vdd.invalidate_status_cache();
    install_res?;

    tracing::info!("[rc-daemon-vdd] 官方 Parsec VDD 驱动安装完成并已就绪");
    Ok(DaemonVddOpResult {
        reboot_required: false,
        detail: None,
    })
}

/// Session 0 守护服务 IPC 入口：清空全部虚拟屏槽位并彻底卸载 Parsec VDD 驱动。
pub fn handle_vdd_uninstall_driver(
    vdd: &DaemonVddManager,
    stop_event: HANDLE,
) -> Result<DaemonVddOpResult, String> {
    let Some(_sys_guard) = SystemInstallGuard::try_acquire() else {
        return Err("守护服务已有系统更新或驱动安装/卸载任务正在执行，请稍候重试".to_string());
    };
    let _vdd_flag = VddOpFlagGuard::acquire();

    let deadline = Instant::now() + VDD_DRIVER_OP_BUDGET;

    // 先等待在途只读探测退出并失效缓存（杜绝卸载中途由 status() 重开句柄），再排空全部活跃槽位并关闭驱动句柄
    vdd.drain_in_flight_probes();
    vdd.unplug_all_global();
    if rc_win32core::wintrust::wait_interruptible(Duration::from_millis(400), Some(stop_event)) {
        return Err("驱动卸载因后台服务停止已中断".to_string());
    }

    tracing::info!("[rc-daemon-vdd] 开始卸载 Parsec VDD 虚拟显示器驱动");
    let res = uninstall_parsec_vdd_elevated_sync(deadline, Some(stop_event));
    vdd.invalidate_status_cache();
    let outcome = res?;

    tracing::info!(
        reboot_required = outcome.reboot_required,
        "[rc-daemon-vdd] Parsec VDD 驱动卸载流程完成"
    );
    Ok(DaemonVddOpResult {
        reboot_required: outcome.reboot_required,
        detail: outcome.detail,
    })
}

/// 便携模式 UAC 提权 CLI 入口：`rc-daemon.exe vdd-install <installer_path>`。
pub fn cli_vdd_install(installer_path: &str) -> Result<(), String> {
    if !rc_win32core::token::is_current_process_elevated() {
        return Err("安装虚拟显示器驱动需要管理员权限".to_string());
    }
    let deadline = Instant::now() + VDD_DRIVER_OP_BUDGET;
    let src_path = validate_installer_path(installer_path)?;
    let staged = stage_and_verify_installer(&src_path)?;
    install_parsec_vdd_from_staged_sync(&staged.0, deadline, None)
}

/// 便携模式 UAC 提权 CLI 入口：`rc-daemon.exe vdd-uninstall`。
pub fn cli_vdd_uninstall() -> Result<VddUninstallOutcome, String> {
    if !rc_win32core::token::is_current_process_elevated() {
        return Err("卸载虚拟显示器驱动需要管理员权限".to_string());
    }
    let deadline = Instant::now() + VDD_DRIVER_OP_BUDGET;
    uninstall_parsec_vdd_elevated_sync(deadline, None)
}
