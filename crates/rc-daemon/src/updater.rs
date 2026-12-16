//! Session 0 守护服务远程更新隔离暂存、SHA-256 / PE 版本防降级复核与无弹窗静默拉起。
//!
//! 本模块保持零 `unsafe`（Win32 FFI 边界统一收敛于 `rc-win32core::pe_version` 与 `registry`）：
//! 1. 进程级 `INSTALL_IN_FLIGHT` 原子互斥防跨进程并发更新冲突；
//! 2. 拒绝重解析点/软链，先将 `.exe` 复制到 `SYSTEM + Administrators` 独占 ACL 的
//!    `C:\ProgramData\RabbitControl\UpdateStage\` 目录消除 TOCTOU；
//! 3. 对隔离副本流式重算 SHA-256，并读取 PE `FileVersion`/`ProductVersion`/`VS_FIXEDFILEINFO`
//!    校验严格升级单调性与目标版本一致性；
//! 4. 校验全部通过后同步应答管道，延迟 ~900ms 经 `CreateProcessW`（零 `cmd.exe`）静默执行
//!    `/SP- /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /LOG=... /RC_REMOTE_UPDATE`。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::registry;

/// 进程级系统安装/驱动变更互斥锁（远程更新与 VDD 驱动装卸共享互斥，防并发写 `UpdateStage` 与服务停机碰撞）。
static INSTALL_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// 跨模块共享的进程级系统安装互斥守卫（RAII 自动释放，支持 `disarm` 转交异步拉起线程）。
pub struct SystemInstallGuard {
    armed: bool,
}

impl SystemInstallGuard {
    /// 尝试获取全局系统安装/驱动变更互斥锁（非阻塞单次 CAS，零死锁风险）。
    pub fn try_acquire() -> Option<Self> {
        INSTALL_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self { armed: true })
    }

    /// 解除 RAII 自动释放（由已成功启动的后台拉起线程接管生命周期）。
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SystemInstallGuard {
    fn drop(&mut self) {
        if self.armed {
            INSTALL_IN_FLIGHT.store(false, Ordering::Release);
        }
    }
}

/// 延迟启动安装程序前的等待时间（毫秒）：留给 `HostUpdateWorker` 送出 `UpdateStatus(Restarting)`
/// 及 `ByeReason::SessionSwitching`，再由安装程序停服覆盖。
const INSTALLER_LAUNCH_DELAY_MS: u64 = 900;

/// 返回守护服务私有更新暂存目录（`C:\ProgramData\RabbitControl\UpdateStage`）。
pub fn update_stage_dir() -> PathBuf {
    let logs = registry::programdata_logs_dir();
    logs.parent()
        .map(|root| root.join("UpdateStage"))
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData\RabbitControl\UpdateStage"))
}

/// 确保更新暂存目录存在、非重解析点且受 `SYSTEM + Administrators` 保护性 DACL 约束（fail-closed）。
fn ensure_protected_stage_dir() -> Result<PathBuf, String> {
    let dir = update_stage_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("创建更新暂存目录失败 {}: {e}", dir.display()))?;
    if rc_win32core::pe_version::is_reparse_point(&dir)? {
        return Err("更新暂存目录为重解析点，已拒绝使用".to_string());
    }
    registry::apply_protected_system_admin_dacl(&dir)?;
    Ok(dir)
}

/// 清理指定暂存目录中遗留的 `.exe` 安装包（服务启动时后台调用，不阻塞主路径）。
pub(crate) fn cleanup_stale_staged_in(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_exe = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
        if path.is_file() && is_exe {
            let _ = fs::remove_file(path);
        }
    }
}

/// 守护服务启动后异步清理上次升级遗留的暂存安装程序。
pub fn cleanup_stale_staged_updates() {
    let dir = update_stage_dir();
    if !dir.is_dir() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("rc-daemon-upd-clean".to_string())
        .spawn(move || {
            for attempt in 0..4 {
                cleanup_stale_staged_in(&dir);
                let empty = fs::read_dir(&dir).map_or(true, |mut it| it.next().is_none());
                if empty {
                    break;
                }
                if attempt < 3 {
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        });
}

/// 构造远程静默升级传给 Inno Setup 的完整参数行。
pub(crate) fn build_remote_installer_args(log_path: &Path) -> String {
    format!(
        "/SP- /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /LOG=\"{}\" /RC_REMOTE_UPDATE",
        log_path.display()
    )
}

/// 校验请求入参基础合法性（非空、无控制字符、`.exe` 扩展名、非空目标版本）。
pub(crate) fn validate_install_request_inputs(
    package_path: &str,
    expected_sha256: &str,
    target_version: &str,
) -> Result<PathBuf, String> {
    let trimmed = package_path.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
        return Err("更新包路径为空或包含非法控制字符".to_string());
    }
    let path = PathBuf::from(trimmed);
    let is_exe = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return Err("仅支持 .exe 安装程序进行远程静默更新".to_string());
    }
    let sha = expected_sha256.trim();
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("期望 SHA-256 摘要格式无效".to_string());
    }
    if target_version.trim().is_empty() || target_version.chars().any(|c| c.is_control()) {
        return Err("目标版本号为空或包含非法字符".to_string());
    }
    Ok(path)
}

/// 执行已通过管道鉴权的 `install-update` 请求。
pub fn handle_install_update(
    package_path: &str,
    expected_sha256: &str,
    target_version: &str,
) -> Result<(), String> {
    let Some(mut in_flight_guard) = SystemInstallGuard::try_acquire() else {
        return Err("守护服务已有系统更新或驱动安装任务正在执行，请勿重复触发".to_string());
    };

    let src_path = validate_install_request_inputs(package_path, expected_sha256, target_version)?;
    if rc_win32core::pe_version::is_reparse_point(&src_path)? {
        return Err("拒绝使用符号链接或重解析点作为更新包路径".to_string());
    }
    let src_meta = fs::symlink_metadata(&src_path)
        .map_err(|e| format!("读取安装包属性失败 {}: {e}", src_path.display()))?;
    if !src_meta.file_type().is_file() {
        return Err("更新包路径必须为普通文件".to_string());
    }
    if src_meta.len() == 0 || src_meta.len() > rc_appcore::updater::MAX_UPDATE_PACKAGE_BYTES {
        return Err(format!("安装包体积异常（{} 字节）", src_meta.len()));
    }

    let stage_dir = ensure_protected_stage_dir()?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let staged_path = stage_dir.join(format!("rc-upd-{}-{stamp}.exe", std::process::id()));

    struct StagedFileGuard(Option<PathBuf>);
    impl Drop for StagedFileGuard {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                let _ = fs::remove_file(p);
            }
        }
    }
    let mut staged_guard = StagedFileGuard(Some(staged_path.clone()));

    fs::copy(&src_path, &staged_path).map_err(|e| format!("复制更新包至守护隔离目录失败：{e}"))?;

    // 针对已处于 SYSTEM+BA 独占目录内的隔离副本执行 SHA-256 复核与 PE 版本防降级校验（防 TOCTOU）。
    let _ = rc_appcore::updater::verify_file_sha256(
        &staged_path,
        expected_sha256,
        rc_appcore::updater::MAX_UPDATE_PACKAGE_BYTES,
    )?;
    let pe_raw = rc_win32core::pe_version::read_pe_file_version(&staged_path)?;
    let verified_ver = rc_appcore::updater::check_pe_version_upgrade(
        &pe_raw,
        env!("CARGO_PKG_VERSION"),
        Some(target_version),
    )?;

    let logs_dir = registry::ensure_programdata_logs_dir()?;
    let log_path = logs_dir.join("update-install.log");
    let args = build_remote_installer_args(&log_path);
    let staged_for_thread = staged_path.clone();

    std::thread::Builder::new()
        .name("rc-daemon-upd-launch".to_string())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(INSTALLER_LAUNCH_DELAY_MS));
            tracing::info!(
                "[rc-daemon] 正在静默拉起远程更新安装程序（目标 v{verified_ver}，路径 {}）",
                staged_for_thread.display()
            );
            if let Err(err) =
                rc_win32core::pe_version::spawn_detached_exe(&staged_for_thread, &args)
            {
                tracing::error!("[rc-daemon] 启动远程更新安装程序失败：{err}");
                let _ = fs::remove_file(&staged_for_thread);
                INSTALL_IN_FLIGHT.store(false, Ordering::Release);
            }
        })
        .map_err(|e| format!("创建远程更新拉起线程失败：{e}"))?;

    // 校验通过且拉起线程已就绪：解除清理与互斥回滚守卫，交由新安装程序停服接管。
    staged_guard.0 = None;
    in_flight_guard.disarm();
    Ok(())
}

#[cfg(test)]
#[path = "updater_tests.rs"]
mod tests;
