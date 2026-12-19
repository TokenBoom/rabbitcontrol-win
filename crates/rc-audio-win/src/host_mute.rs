//! Windows 被控端系统静音管理与跨崩溃持久化恢复日志。
//!
//! 行为对齐 macOS `rc-audio-macos`：
//! - 首次修改默认播放端点静音状态前，记录原始静音状态到内存快照；
//! - `muted == true` 时在配置目录通过 `MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH)` 原子落盘
//!   `host-audio-mute-recovery.json`（含 `owner_pid` + `owner_creation_time_100ns` 防止 PID 复用误判）；
//! - 正常结束会话调用 [`restore_host_system_audio`] 或 [`clear_host_audio_snapshot`] 时仅在硬件恢复成功且
//!   归属匹配时清理本进程恢复日志；
//! - 进程启动调用 [`recover_host_audio_mute_on_startup`] 时，通过跨进程文件锁检查遗留日志：
//!   仅当 `owner_pid` 已退出或创建时间戳已变化（PID 复用）时才恢复硬件静音状态，且仅在恢复成功后再删日志；
//!   遇 `ERROR_ACCESS_DENIED` 视为活体提权宿主，绝不误伤活跃静音会话。

#![allow(unsafe_code)] // WASAPI / Win32 进程存活与原子替换 FFI 边界

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, BOOL, ERROR_ACCESS_DENIED, FILETIME, HANDLE, STILL_ACTIVE,
};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::Storage::FileSystem::{
    MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

const JOURNAL_FILENAME: &str = "host-audio-mute-recovery.json";
const JOURNAL_LOCK_TIMEOUT: Duration = Duration::from_millis(500);
const JOURNAL_VERSION: u32 = 2;

static MUTE_OP_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static HOST_MUTE_SNAPSHOT: OnceLock<Mutex<Option<bool>>> = OnceLock::new();
static JOURNAL_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HostMuteJournal {
    pub(crate) version: u32,
    pub(crate) owner_pid: u32,
    #[serde(default)]
    pub(crate) owner_creation_time_100ns: u64,
    pub(crate) original_muted: bool,
}

fn mute_op_lock() -> &'static Mutex<()> {
    MUTE_OP_LOCK.get_or_init(|| Mutex::new(()))
}

fn mute_snapshot_store() -> &'static Mutex<Option<bool>> {
    HOST_MUTE_SNAPSHOT.get_or_init(|| Mutex::new(None))
}

fn default_journal_path() -> PathBuf {
    rc_client_core::config_paths::config_dir().join(JOURNAL_FILENAME)
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

unsafe fn query_process_creation_time_100ns(handle: HANDLE) -> Option<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user).ok()?;
    let ts = filetime_to_u64(creation);
    (ts != 0).then_some(ts)
}

fn current_process_creation_time_100ns() -> u64 {
    unsafe { query_process_creation_time_100ns(GetCurrentProcess()).unwrap_or(0) }
}

/// 检查日志记录的宿主进程实例是否仍在运行：
/// - 返回 `true`：`ERROR_ACCESS_DENIED`（提权宿主，安全保守不干预）或 `STILL_ACTIVE` 且进程创建时间完全一致；
/// - 返回 `false`：目标进程不存在、已退出、或 PID 已被新进程复用（创建时间不一致）。
fn is_owner_process_alive(pid: u32, creation_time_100ns: u64) -> bool {
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    unsafe {
        let handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            Err(err) => {
                // 无法打开但错误为权限不足，说明该 PID 为运行中的高权限进程（如提权 `rc-host-agent`），
                // 保守按活体处理，绝不误伤活跃静音会话。
                return err.code() == ERROR_ACCESS_DENIED.to_hresult();
            }
        };
        let mut exit_code = 0u32;
        let active = GetExitCodeProcess(handle, &mut exit_code).is_ok()
            && exit_code == STILL_ACTIVE.0 as u32;
        let same_instance = if active && creation_time_100ns != 0 {
            query_process_creation_time_100ns(handle)
                .map(|actual| actual == creation_time_100ns)
                .unwrap_or(true)
        } else {
            active
        };
        let _ = CloseHandle(handle);
        same_instance
    }
}

fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// 原子写入恢复日志（先落唯一临时文件 + `sync_all`，再用 `MoveFileExW` 原子覆盖目标文件）。
pub(crate) fn write_journal_atomic(
    path: &Path,
    journal: &HostMuteJournal,
) -> std::result::Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建静音恢复日志目录失败：{e}"))?;
    }
    let payload =
        serde_json::to_vec(journal).map_err(|e| format!("序列化静音恢复日志失败：{e}"))?;
    let seq = JOURNAL_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_name = format!(
        "{}.{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(JOURNAL_FILENAME),
        pid,
        seq
    );
    let tmp_path = path.with_file_name(tmp_name);
    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        f.write_all(&payload)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("写入静音恢复临时日志失败：{err}"));
    }
    let src_w = wide_path(&tmp_path);
    let dst_w = wide_path(path);
    let moved = unsafe {
        MoveFileExW(
            PCWSTR(src_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if let Err(err) = moved {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("原子提交静音恢复日志失败：{err}"));
    }
    Ok(())
}

pub(crate) fn read_journal(path: &Path) -> Option<HostMuteJournal> {
    let bytes = fs::read(path).ok()?;
    let parsed: HostMuteJournal = serde_json::from_slice(&bytes).ok()?;
    (parsed.version == JOURNAL_VERSION || parsed.version == 1).then_some(parsed)
}

pub(crate) fn remove_journal_if_owned(path: &Path, owner_pid: u32, owner_creation_time_100ns: u64) {
    match read_journal(path) {
        Some(existing)
            if existing.owner_pid != owner_pid
                || (existing.owner_creation_time_100ns != 0
                    && owner_creation_time_100ns != 0
                    && existing.owner_creation_time_100ns != owner_creation_time_100ns) => {}
        _ => {
            let _ = fs::remove_file(path);
        }
    }
}

/// 获取默认输出音频端点的系统音量控制接口。
unsafe fn default_render_endpoint_volume() -> std::result::Result<IAudioEndpointVolume, String> {
    let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        .map_err(|e| format!("创建音频设备枚举器失败：{e}"))?;
    let device = enumerator
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .map_err(|e| format!("未找到默认播放音频端点：{e}"))?;
    device
        .Activate(CLSCTX_ALL, None)
        .map_err(|e| format!("激活系统音量控制失败：{e}"))
}

fn read_hw_mute() -> std::result::Result<bool, String> {
    let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)?;
    unsafe {
        let volume = default_render_endpoint_volume()?;
        volume
            .GetMute()
            .map(|v| v.as_bool())
            .map_err(|e| format!("读取当前系统静音状态失败：{e}"))
    }
}

fn write_hw_mute(muted: bool) -> std::result::Result<bool, String> {
    let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)?;
    unsafe {
        let volume = default_render_endpoint_volume()?;
        volume
            .SetMute(BOOL(i32::from(muted)), std::ptr::null())
            .map_err(|e| format!("设置系统静音失败：{e}"))?;
        Ok(volume.GetMute().map(|v| v.as_bool()).unwrap_or(muted))
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn set_muted_with<FRead, FWrite>(
    snapshot_store: &Mutex<Option<bool>>,
    journal_path: &Path,
    owner_pid: u32,
    owner_creation_time_100ns: u64,
    muted: bool,
    mut read_fn: FRead,
    mut write_fn: FWrite,
) -> std::result::Result<bool, String>
where
    FRead: FnMut() -> std::result::Result<bool, String>,
    FWrite: FnMut(bool) -> std::result::Result<bool, String>,
{
    let (original, inserted_snapshot) = {
        let mut slot = snapshot_store.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = *slot {
            (prev, false)
        } else {
            let current = read_fn()?;
            *slot = Some(current);
            (current, true)
        }
    };

    let mut wrote_new_journal = false;
    if muted {
        if let Some(_flock) =
            rc_client_core::config_paths::acquire_file_lock(journal_path, JOURNAL_LOCK_TIMEOUT)
        {
            let had_owned_journal = read_journal(journal_path).is_some_and(|existing| {
                existing.owner_pid == owner_pid
                    && (existing.owner_creation_time_100ns == 0
                        || owner_creation_time_100ns == 0
                        || existing.owner_creation_time_100ns == owner_creation_time_100ns)
            });
            let journal = HostMuteJournal {
                version: JOURNAL_VERSION,
                owner_pid,
                owner_creation_time_100ns,
                original_muted: original,
            };
            match write_journal_atomic(journal_path, &journal) {
                Ok(()) => {
                    wrote_new_journal = !had_owned_journal;
                }
                Err(err) => {
                    tracing::warn!("[audio] 写入静音崩溃恢复日志失败：{err}");
                }
            }
        } else {
            tracing::warn!("[audio] 获取静音崩溃恢复日志锁超时，跳过落盘");
        }
    }

    let res = write_fn(muted);
    match res {
        Ok(actual) => {
            if !muted {
                if let Some(_flock) = rc_client_core::config_paths::acquire_file_lock(
                    journal_path,
                    JOURNAL_LOCK_TIMEOUT,
                ) {
                    remove_journal_if_owned(journal_path, owner_pid, owner_creation_time_100ns);
                } else {
                    tracing::warn!("[audio] 获取静音恢复日志锁超时，跳过清理");
                }
            }
            Ok(actual)
        }
        Err(err) => {
            if inserted_snapshot {
                // 首次写入硬件静音失败时回滚内存快照，防止污染后续恢复判断。
                snapshot_store
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
            }
            if wrote_new_journal {
                // 仅回滚本次调用实际新建的恢复日志；若此前已存在本进程活跃静音日志或本次未成功落盘，绝不误删。
                if let Some(_flock) = rc_client_core::config_paths::acquire_file_lock(
                    journal_path,
                    JOURNAL_LOCK_TIMEOUT,
                ) {
                    remove_journal_if_owned(journal_path, owner_pid, owner_creation_time_100ns);
                }
            }
            Err(err)
        }
    }
}

pub(crate) fn restore_with<FWrite>(
    snapshot_store: &Mutex<Option<bool>>,
    journal_path: &Path,
    owner_pid: u32,
    owner_creation_time_100ns: u64,
    mut write_fn: FWrite,
) -> std::result::Result<(), String>
where
    FWrite: FnMut(bool) -> std::result::Result<bool, String>,
{
    let snapshot = {
        snapshot_store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    };
    if let Some(was_muted) = snapshot {
        if let Err(err) = write_fn(was_muted) {
            // 硬件恢复失败时保留内存快照与磁盘恢复日志，待下次重试或重启恢复。
            let mut slot = snapshot_store.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(was_muted);
            }
            return Err(err);
        }
    }
    if let Some(_flock) =
        rc_client_core::config_paths::acquire_file_lock(journal_path, JOURNAL_LOCK_TIMEOUT)
    {
        remove_journal_if_owned(journal_path, owner_pid, owner_creation_time_100ns);
    } else {
        tracing::warn!("[audio] 获取静音恢复日志锁超时，暂留恢复日志");
    }
    Ok(())
}

pub(crate) fn clear_with(
    snapshot_store: &Mutex<Option<bool>>,
    journal_path: &Path,
    owner_pid: u32,
    owner_creation_time_100ns: u64,
) {
    snapshot_store
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(_flock) =
        rc_client_core::config_paths::acquire_file_lock(journal_path, JOURNAL_LOCK_TIMEOUT)
    {
        remove_journal_if_owned(journal_path, owner_pid, owner_creation_time_100ns);
    } else {
        tracing::warn!("[audio] 获取静音恢复日志锁超时，暂留恢复日志");
    }
}

/// 启动期崩溃恢复核心逻辑（离线可单测）：
/// 返回 `Ok(true)` 表示发现已退出进程的遗留静音日志并已执行恢复；`Ok(false)` 表示无需恢复。
pub(crate) fn recover_from_journal_at<FAlive, FWrite>(
    journal_path: &Path,
    mut is_alive_fn: FAlive,
    mut write_fn: FWrite,
) -> std::result::Result<bool, String>
where
    FAlive: FnMut(u32, u64) -> bool,
    FWrite: FnMut(bool) -> std::result::Result<bool, String>,
{
    if !journal_path.exists() {
        return Ok(false);
    }
    let _flock =
        rc_client_core::config_paths::acquire_file_lock(journal_path, JOURNAL_LOCK_TIMEOUT)
            .ok_or_else(|| "获取静音恢复日志跨进程锁超时".to_string())?;
    let Some(journal) = read_journal(journal_path) else {
        // 损坏/无法解析的日志无法确认安全状态，移除避免启动循环报错。
        let _ = fs::remove_file(journal_path);
        return Ok(false);
    };
    if is_alive_fn(journal.owner_pid, journal.owner_creation_time_100ns) {
        // 另一活跃宿主进程正在持静音会话，绝不干预。
        return Ok(false);
    }
    // 严格先确认硬件恢复成功，再删除恢复日志；若音频服务尚未就绪则保留日志待后续重试。
    write_fn(journal.original_muted)?;
    let _ = fs::remove_file(journal_path);
    Ok(true)
}

/// 设置被控端默认扬声器的系统静音状态，首次修改前自动留存原始静音快照并原子落盘恢复日志。
pub fn set_host_system_muted(muted: bool) -> std::result::Result<bool, String> {
    let _op = mute_op_lock().lock().unwrap_or_else(|e| e.into_inner());
    set_muted_with(
        mute_snapshot_store(),
        &default_journal_path(),
        std::process::id(),
        current_process_creation_time_100ns(),
        muted,
        read_hw_mute,
        write_hw_mute,
    )
}

/// 恢复进入远控前记录的被控端系统扬声器静音状态并清理恢复日志（幂等）。
pub fn restore_host_system_audio() {
    let _op = mute_op_lock().lock().unwrap_or_else(|e| e.into_inner());
    if let Err(err) = restore_with(
        mute_snapshot_store(),
        &default_journal_path(),
        std::process::id(),
        current_process_creation_time_100ns(),
        write_hw_mute,
    ) {
        tracing::warn!("[audio] 恢复被控端系统静音状态失败，保留快照待重试：{err}");
    }
}

/// 清空保留的系统静音快照与本进程恢复日志而不更改当前硬件静音状态。
pub fn clear_host_audio_snapshot() {
    let _op = mute_op_lock().lock().unwrap_or_else(|e| e.into_inner());
    clear_with(
        mute_snapshot_store(),
        &default_journal_path(),
        std::process::id(),
        current_process_creation_time_100ns(),
    );
}

/// 启动时检查是否存在上次异常崩溃/断电遗留的系统静音恢复日志；若对应宿主进程已退出则自动恢复并清理日志。
pub fn recover_host_audio_mute_on_startup() {
    let _op = mute_op_lock().lock().unwrap_or_else(|e| e.into_inner());
    let path = default_journal_path();
    match recover_from_journal_at(&path, is_owner_process_alive, write_hw_mute) {
        Ok(true) => {
            tracing::info!(
                "[audio] 检测到上次异常退出遗留的系统静音恢复日志，已自动恢复默认输出静音状态"
            );
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!("[audio] 启动期恢复遗留系统静音状态失败：{err}");
        }
    }
}

#[cfg(test)]
#[path = "host_mute_tests.rs"]
mod tests;
