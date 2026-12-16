//! Session 0 守护服务单点虚拟显示器驱动托管与 `owner_pid` 崩溃毫秒级回收看门狗。
//!
//! 并发与无死锁不变量：
//! - `op_lock` 仅串行化低频插拔请求，**绝不**被看门狗内核等待持锁阻塞；
//! - `owners` 锁仅保护纯内存 `HashMap<u32, OwnerEntry>`（叶子锁），绝不在持 `owners` 锁期间调用
//!   `DeviceIoControl` / `WaitForMultipleObjects`；
//! - 看门狗线程通过 `WaitForMultipleObjects([stop_event, wake_event, proc_handles...])` 零轮询阻塞，
//!   任一持有虚拟屏的受控进程（如 `rc-host-agent.exe`）异常崩溃或被 `taskkill` 后内核毫秒级唤醒，
//!   在 `owners` 锁外立即拔除其名下全部槽位；服务停机时拔除全局全部槽位并安全退出。

#![allow(unsafe_code)] // OpenProcess / WaitForMultipleObjects / CloseHandle FFI 边界

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_FAILED, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    OpenProcess, WaitForMultipleObjects, WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE,
};

use rc_appcore::daemon_ipc::{DaemonVddSlot, DaemonVddStatus};
use rc_appcore::named_pipe::OwnedEvent;
use rc_vdd_win::parsec_ioctl::{probe_parsec_driver, ParsecDriverClient, ParsecProbeResult};
use rc_vdd_win::types::{VddDriverState, MAX_VIRTUAL_DISPLAYS};

const DAEMON_STATUS_CACHE_TTL: Duration = Duration::from_secs(3);

struct OwnedSyncHandle(HANDLE);

// SAFETY: Win32 同步进程句柄跨线程只读等待并由唯一结构体在 Drop 时关闭。
unsafe impl Send for OwnedSyncHandle {}
unsafe impl Sync for OwnedSyncHandle {}

impl Drop for OwnedSyncHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct OwnerEntry {
    slots: Vec<DaemonVddSlot>,
    proc_handle: Option<Arc<OwnedSyncHandle>>,
}

struct SharedVddState {
    driver: ParsecDriverClient,
    op_lock: Mutex<()>,
    owners: Mutex<HashMap<u32, OwnerEntry>>,
    status_cache: Mutex<Option<(Instant, ParsecProbeResult)>>,
    status_cache_gen: AtomicU64,
    /// 与 `vdd_setup` 卸载协同的读/写隔离栅栏（绝不与 `op_lock`/`owners` 嵌套，杜绝死锁与卸载中途重开句柄）。
    probe_gate: RwLock<()>,
    next_serial: AtomicU32,
    wake_event: Arc<OwnedEvent>,
    shutting_down: AtomicBool,
}

impl SharedVddState {
    fn invalidate_status_cache(&self) {
        self.status_cache_gen.fetch_add(1, Ordering::AcqRel);
        *self.status_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn total_active_slots(&self) -> usize {
        self.owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|e| e.slots.len())
            .sum()
    }

    fn alloc_serial(&self) -> u32 {
        loop {
            let cur = self.next_serial.fetch_add(1, Ordering::Relaxed);
            if cur > 0 {
                return cur;
            }
        }
    }
}

/// Session 0 守护服务单点虚拟显示器托管句柄。
pub struct DaemonVddManager {
    shared: Arc<SharedVddState>,
    watcher: Mutex<Option<JoinHandle<()>>>,
}

impl DaemonVddManager {
    /// 创建单点托管管理器并启动事件驱动 `owner_pid` 崩溃回收看门狗线程。
    pub fn start(stop_event: Arc<OwnedEvent>) -> Self {
        let wake_event = Arc::new(
            OwnedEvent::new_manual_reset()
                .expect("creating daemon vdd wake event must not fail under SYSTEM"),
        );
        let shared = Arc::new(SharedVddState {
            driver: ParsecDriverClient::new(),
            op_lock: Mutex::new(()),
            owners: Mutex::new(HashMap::new()),
            status_cache: Mutex::new(None),
            status_cache_gen: AtomicU64::new(1),
            probe_gate: RwLock::new(()),
            next_serial: AtomicU32::new(1),
            wake_event,
            shutting_down: AtomicBool::new(false),
        });

        let bg = Arc::clone(&shared);
        let stop_bg = Arc::clone(&stop_event);
        let watcher = thread::Builder::new()
            .name("rc-daemon-vdd-watch".to_string())
            .spawn(move || watch_owners_loop(bg, stop_bg))
            .ok();

        Self {
            shared,
            watcher: Mutex::new(watcher),
        }
    }

    /// 探测驱动状态（带 3s 短缓存防高频 SetupAPI 阻塞，绝不阻塞看门狗或改变槽位）。
    pub fn status(&self) -> DaemonVddStatus {
        let in_flight_status = || DaemonVddStatus {
            state: "unavailable".to_string(),
            backend: "parsec-vdd".to_string(),
            driver_version: None,
            driver_installed: false,
            active_count: self.shared.total_active_slots(),
            detail: Some("虚拟显示器驱动正在安装或卸载，请稍候...".to_string()),
        };
        // 驱动正在安装或卸载时绝不调用 `CreateFileW` 打开设备句柄，避免与 `pnputil` 卸载发生句柄占锁竞态（且不写入缓存）。
        if crate::vdd_setup::is_driver_op_in_flight() {
            return in_flight_status();
        }
        let probe = {
            let cached = self
                .shared
                .status_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            cached
                .as_ref()
                .filter(|(at, _)| at.elapsed() < DAEMON_STATUS_CACHE_TTL)
                .map(|(_, r)| r.clone())
        };
        let probe = match probe {
            Some(hit) => hit,
            None => {
                let start_gen = self.shared.status_cache_gen.load(Ordering::Acquire);
                // 持 `probe_gate` 读锁并二次核对 `is_driver_op_in_flight()`：与 `drain_in_flight_probes()` 构成完整同步栅栏
                let fresh = {
                    let _probe_read = self
                        .shared
                        .probe_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    if crate::vdd_setup::is_driver_op_in_flight() {
                        return in_flight_status();
                    }
                    probe_parsec_driver()
                };
                let mut cache = self
                    .shared
                    .status_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if self.shared.status_cache_gen.load(Ordering::Acquire) == start_gen
                    && !crate::vdd_setup::is_driver_op_in_flight()
                {
                    *cache = Some((Instant::now(), fresh.clone()));
                }
                fresh
            }
        };
        let state_str = match probe.state {
            VddDriverState::Ready => "ready",
            VddDriverState::NotInstalled => "not_installed",
            VddDriverState::PermissionDenied => "permission_denied",
            VddDriverState::BusyByOtherApp => "busy_by_other_app",
            VddDriverState::Unavailable => "unavailable",
        };
        DaemonVddStatus {
            state: state_str.to_string(),
            backend: "parsec-vdd".to_string(),
            driver_version: probe.version,
            driver_installed: probe.state != VddDriverState::NotInstalled,
            active_count: self.shared.total_active_slots(),
            detail: probe.detail,
        }
    }

    /// 等待所有在途的只读驱动状态探测（`probe_parsec_driver`）释放句柄后返回（供卸载前同步栅栏使用）。
    ///
    /// 须在 `VDD_DRIVER_OP_IN_FLIGHT = true` 置位之后、且不持有 `op_lock` 时调用，确保此后零并发探测打开驱动句柄。
    pub fn drain_in_flight_probes(&self) {
        let _write_barrier = self
            .shared
            .probe_gate
            .write()
            .unwrap_or_else(|e| e.into_inner());
        self.shared.invalidate_status_cache();
    }

    /// 主动失效守护服务侧的驱动状态缓存（安装/卸载完成后立即反映真实状态）。
    pub fn invalidate_status_cache(&self) {
        self.shared.invalidate_status_cache();
    }

    /// 为指定 `owner_pid` 分配并插入一个虚拟显示器槽位（受全局 `MAX_VIRTUAL_DISPLAYS = 4` 上限保护）。
    pub fn plug_slot(&self, owner_pid: u32) -> Result<DaemonVddSlot, String> {
        if owner_pid == 0 {
            return Err("拒绝 PID=0 申请虚拟显示器".to_string());
        }
        let _op = self
            .shared
            .op_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        // 驱动正在安装或卸载期间禁止重新打开设备句柄（与 `unplug_all_global` 共享 `op_lock` 严格序列化，零竞态窗口）
        if crate::vdd_setup::is_driver_op_in_flight() {
            return Err("虚拟显示器驱动正在安装或卸载，请稍候重试".to_string());
        }

        // 防 PID 复用竞态：若旧同号进程刚退出但看门狗尚未回收，先同步回收其已死槽位并清理陈旧句柄。
        let stale_slots: Vec<u32> = {
            let mut owners = self.shared.owners.lock().unwrap_or_else(|e| e.into_inner());
            let is_dead_existing = owners
                .get(&owner_pid)
                .and_then(|e| e.proc_handle.as_ref())
                .is_some_and(|h| unsafe { WaitForSingleObject(h.0, 0) } == WAIT_OBJECT_0);
            if is_dead_existing {
                owners
                    .remove(&owner_pid)
                    .map(|e| e.slots.into_iter().map(|s| s.slot).collect())
                    .unwrap_or_default()
            } else {
                Vec::new()
            }
        };
        for stale in stale_slots {
            let _ = self.shared.driver.remove_display(stale);
        }

        if self.shared.total_active_slots() >= MAX_VIRTUAL_DISPLAYS {
            return Err(format!("最多同时创建 {MAX_VIRTUAL_DISPLAYS} 个虚拟显示器"));
        }

        // 必须成功打开 owner_pid 的 SYNCHRONIZE 句柄（在锁外执行系统调用），确保每个槽位都受崩溃看门狗托管
        let Some(proc_handle) = open_owner_sync_handle(owner_pid) else {
            return Err(format!(
                "无法监视虚拟屏请求进程(pid={owner_pid})的生命周期，拒绝分配槽位"
            ));
        };
        let slot = self.shared.driver.add_display()?;
        let serial = self.shared.alloc_serial();
        let rec = DaemonVddSlot { slot, serial };

        {
            let mut owners = self.shared.owners.lock().unwrap_or_else(|e| e.into_inner());
            let entry = owners.entry(owner_pid).or_insert_with(|| OwnerEntry {
                slots: Vec::new(),
                proc_handle: None,
            });
            entry.proc_handle = Some(proc_handle);
            entry.slots.push(rec);
        }
        self.shared.invalidate_status_cache();
        self.shared.wake_event.set();
        tracing::info!(
            owner_pid,
            slot = rec.slot,
            serial = rec.serial,
            "[rc-daemon-vdd] 已为受控进程分配虚拟显示器槽位"
        );
        Ok(rec)
    }

    /// 拔除指定 `owner_pid` 拥有的 `slot`（若 `is_admin_or_system == true` 也允许管理员清理任意槽位）。
    pub fn unplug_slot(
        &self,
        owner_pid: u32,
        slot: u32,
        is_admin_or_system: bool,
    ) -> Result<(), String> {
        let _op = self
            .shared
            .op_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let found = {
            let mut owners = self.shared.owners.lock().unwrap_or_else(|e| e.into_inner());
            let mut removed = false;
            if let Some(entry) = owners.get_mut(&owner_pid) {
                let before = entry.slots.len();
                entry.slots.retain(|s| s.slot != slot);
                removed = entry.slots.len() != before;
                if entry.slots.is_empty() {
                    owners.remove(&owner_pid);
                }
            }
            if !removed && is_admin_or_system {
                let mut empty_pids = Vec::new();
                for (&pid, entry) in owners.iter_mut() {
                    let before = entry.slots.len();
                    entry.slots.retain(|s| s.slot != slot);
                    if entry.slots.len() != before {
                        removed = true;
                        if entry.slots.is_empty() {
                            empty_pids.push(pid);
                        }
                        break;
                    }
                }
                for pid in empty_pids {
                    owners.remove(&pid);
                }
            }
            removed
        };
        if !found {
            return Ok(());
        }
        self.shared.invalidate_status_cache();
        self.shared.wake_event.set();
        self.shared.driver.remove_display(slot)
    }

    /// 批量拔除指定 `owner_pid` 名下全部虚拟显示器槽位。
    pub fn unplug_all_owned(&self, owner_pid: u32) -> Result<(), String> {
        let _op = self
            .shared
            .op_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let slots_to_remove: Vec<u32> = {
            let mut owners = self.shared.owners.lock().unwrap_or_else(|e| e.into_inner());
            owners
                .remove(&owner_pid)
                .map(|e| e.slots.into_iter().map(|s| s.slot).collect())
                .unwrap_or_default()
        };
        if slots_to_remove.is_empty() {
            return Ok(());
        }
        self.shared.invalidate_status_cache();
        self.shared.wake_event.set();
        let mut last_err = None;
        for slot in slots_to_remove {
            if let Err(err) = self.shared.driver.remove_display(slot) {
                last_err = Some(err);
            }
        }
        if let Some(err) = last_err {
            Err(err)
        } else {
            Ok(())
        }
    }

    /// 清空全局所有进程的活跃虚拟显示器槽位并强制关闭底层驱动句柄，**不停止看门狗线程**。
    ///
    /// 供驱动卸载前释放内核占用使用（与 [`Self::shutdown`] 区分：卸载完成后服务仍继续运行并服务后续安装）。
    pub fn unplug_all_global(&self) {
        let _op = self
            .shared
            .op_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let all_slots: Vec<u32> = {
            let mut owners = self.shared.owners.lock().unwrap_or_else(|e| e.into_inner());
            owners
                .drain()
                .flat_map(|(_, entry)| entry.slots.into_iter().map(|s| s.slot))
                .collect()
        };
        tracing::info!(
            count = all_slots.len(),
            "[rc-daemon-vdd] 驱动卸载前全局拔除虚拟显示器槽位并释放驱动句柄"
        );
        self.shared.driver.remove_displays_and_reset(&all_slots);
        self.shared.invalidate_status_cache();
        self.shared.wake_event.set();
    }

    /// 服务停机清理：唤醒看门狗退出并拔除全局全部残留虚拟屏槽位（幂等，可安全经 `Arc` 调用）。
    pub fn shutdown(&self) {
        self.shared.shutting_down.store(true, Ordering::Release);
        self.shared.wake_event.set();
        let join_handle = self
            .watcher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(t) = join_handle {
            let _ = t.join();
        }
        let _op = self
            .shared
            .op_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let all_slots: Vec<u32> = {
            let mut owners = self.shared.owners.lock().unwrap_or_else(|e| e.into_inner());
            owners
                .drain()
                .flat_map(|(_, entry)| entry.slots.into_iter().map(|s| s.slot))
                .collect()
        };
        if !all_slots.is_empty() {
            tracing::info!(
                count = all_slots.len(),
                "[rc-daemon-vdd] 服务停机：正在回收全部活跃虚拟显示器槽位"
            );
            self.shared.driver.remove_displays_and_reset(&all_slots);
        }
    }
}

impl Drop for DaemonVddManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn open_owner_sync_handle(pid: u32) -> Option<Arc<OwnedSyncHandle>> {
    let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.ok()?;
    if raw.is_invalid() {
        None
    } else {
        Some(Arc::new(OwnedSyncHandle(raw)))
    }
}

fn watch_owners_loop(shared: Arc<SharedVddState>, stop_event: Arc<OwnedEvent>) {
    loop {
        if stop_event.is_signaled() || shared.shutting_down.load(Ordering::Acquire) {
            return;
        }
        shared.wake_event.reset();
        if stop_event.is_signaled() || shared.shutting_down.load(Ordering::Acquire) {
            return;
        }

        // 仅在短锁内克隆需要等待的 `(pid, Arc<OwnedSyncHandle>)` 列表（上限远小于 MAXIMUM_WAIT_OBJECTS=64）。
        let watched: Vec<(u32, Arc<OwnedSyncHandle>)> = {
            let owners = shared.owners.lock().unwrap_or_else(|e| e.into_inner());
            owners
                .iter()
                .filter_map(|(&pid, entry)| {
                    entry.proc_handle.as_ref().map(|h| (pid, Arc::clone(h)))
                })
                .take(60)
                .collect()
        };

        let mut handles: Vec<HANDLE> = Vec::with_capacity(2 + watched.len());
        handles.push(stop_event.raw());
        handles.push(shared.wake_event.raw());
        for (_, h) in &watched {
            handles.push(h.0);
        }

        // SAFETY: `handles` 内所有句柄均由本栈 `stop_event`、`shared.wake_event` 与 `watched` 保活。
        let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        if wait == WAIT_OBJECT_0 || shared.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if wait == WAIT_FAILED {
            tracing::warn!(
                "[rc-daemon-vdd] WaitForMultipleObjects 返回 WAIT_FAILED，退避 200ms 重试"
            );
            thread::sleep(Duration::from_millis(200));
            continue;
        }
        let idx = wait.0.saturating_sub(WAIT_OBJECT_0.0) as usize;
        if idx == 1 {
            // `wake_event` 触发：重新读取最新 owner 句柄集合。
            continue;
        }
        if idx >= 2 && idx - 2 < watched.len() {
            let (dead_pid, ref dead_handle) = watched[idx - 2];
            // 获取 op_lock 串行化拔屏与新申请，并核对 Arc::ptr_eq 彻底消除 PID 复用 ABA 竞态。
            // （shutdown() 先 join 本线程再锁 op_lock，且 WaitForMultipleObjects 在锁外执行，严格零死锁。）
            let _op = shared.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            let dead_slots: Vec<u32> = {
                let mut owners = shared.owners.lock().unwrap_or_else(|e| e.into_inner());
                let matches_same_process = owners
                    .get(&dead_pid)
                    .and_then(|e| e.proc_handle.as_ref())
                    .is_some_and(|cur| Arc::ptr_eq(cur, dead_handle));
                if matches_same_process {
                    owners
                        .remove(&dead_pid)
                        .map(|e| e.slots.into_iter().map(|s| s.slot).collect())
                        .unwrap_or_default()
                } else {
                    Vec::new()
                }
            };
            if !dead_slots.is_empty() {
                tracing::warn!(
                    dead_pid,
                    slots = ?dead_slots,
                    "[rc-daemon-vdd] 检测到虚拟屏持有进程已退出，立即自动拔除全部槽位"
                );
                for slot in dead_slots {
                    if let Err(err) = shared.driver.remove_display(slot) {
                        tracing::warn!(
                            dead_pid,
                            slot,
                            "[rc-daemon-vdd] 自动拔除已退出进程槽位失败：{err}"
                        );
                    }
                }
                shared.invalidate_status_cache();
            }
        }
    }
}
