//! 守护纳管用户态代理的设备证书同步器与可中断后台观察者。
//!
//! 解决 `rc-daemon` 后台 48h 临期自动续签或手动续签后，长期在线且未打开 `rc-ui` 的
//! 用户态 `rc-host-agent` 内存滞留过期旧证书的问题：
//! - [`DaemonCertSyncer`] 通过独立叶锁 `sync_io_lock` 串行化后台观察者与 `on_meta`
//!   两条路径对 `sync_public_cert_to_user_disk()` 的并发写盘，绝不与 `Engine` 锁嵌套，
//!   并与微秒级 `last_synced_cert_serial` 锁严格分锁（回写前二次核验 `activation_gen`）；
//! - [`DaemonCertWatcher`] 以 `Condvar` 30s 周期 + `< 1ms` `trigger_now()` 非阻塞即时唤醒运行，
//!   由 `Request::RefreshDeviceCert` 零延迟唤醒，且 `stop_nonblocking()` 绝不在持有 `Engine` 锁时同步 `join`。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rc_appcore::daemon_ipc::{self, BindingState, BindingStatus, PublicDeviceCert};
use rc_client_core::auth_client::AuthSessionManager;

use crate::diag_log;
use crate::engine_events::sync_public_cert_to_user_disk;

/// 用户态代理轮询守护服务证书序列号变化的默认兜底周期。
pub const DAEMON_CERT_WATCH_INTERVAL: Duration = Duration::from_secs(30);

/// 唤醒引擎线程的回调类型（与 `engine::EngineEventWaker` 一致）。
pub type WatcherEventWaker = Arc<dyn Fn() + Send + Sync>;

fn fire_waker(slot: &Mutex<Option<WatcherEventWaker>>) {
    let cb = slot.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(cb) = cb {
        cb();
    }
}

/// 跨路径单写者设备证书同步器。
///
/// `sync_io_lock` 仅由后台线程（[`DaemonCertWatcher`] 与信令 `on_meta` 回调）持有，
/// 严禁在持有 `Engine` 锁的代码路径上获取；微秒级 `last_synced_cert_serial` 锁单独管理，
/// 避免 `stop_services()` / `apply_activation_outcome()` 被在途 `get_public_device_cert()` IPC 阻塞。
#[derive(Default)]
pub struct DaemonCertSyncer {
    sync_io_lock: Mutex<()>,
}

/// 同步一次证书变化所需的共享上下文引用。
pub struct CertSyncTarget<'a> {
    /// 认证会话管理器（持有用户态 `CertManager` 与 `ServerConfig`）。
    pub manager: &'a AuthSessionManager,
    /// 用户态 `server.json` 路径。
    pub server_path: &'a Path,
    /// 单调激活代次原子计数器（防登出/重新激活后的旧代次回写）。
    pub activation_gen: &'a AtomicU64,
    /// 本轮激活期望代次。
    pub expected_gen: u64,
    /// 守护侧最新认证代次原子槽。
    pub daemon_epoch: &'a AtomicU64,
    /// 已同步证书序列号的微秒级叶锁槽。
    pub last_synced_cert_serial: &'a Mutex<Option<String>>,
    /// 证书已更新待热刷标志。
    pub cert_renewed: &'a AtomicBool,
    /// 引擎事件唤醒器。
    pub event_waker: &'a Mutex<Option<WatcherEventWaker>>,
}

impl DaemonCertSyncer {
    /// 创建新的单写者同步器。
    pub fn new() -> Self {
        Self {
            sync_io_lock: Mutex::new(()),
        }
    }

    /// 生产默认同步入口：通过 `daemon_ipc::get_public_device_cert()` 拉取并写入用户态磁盘。
    pub fn sync_if_changed_default(
        &self,
        target: &CertSyncTarget<'_>,
        observed_serial: Option<&str>,
        observed_epoch: u64,
    ) -> Result<bool, String> {
        self.sync_if_changed_with(
            target,
            observed_serial,
            observed_epoch,
            || daemon_ipc::get_public_device_cert().map_err(|e| e.to_string()),
            |pub_cert| sync_public_cert_to_user_disk(target.manager, target.server_path, pub_cert),
        )
    }

    /// 处理信令 `on_meta` 回调：登录前模式仅热刷内存标记，用户态守护纳管模式走单写者磁盘同步。
    pub fn handle_token_meta_update(
        &self,
        is_prelogin: bool,
        target: &CertSyncTarget<'_>,
        serial_opt: Option<String>,
        epoch: u64,
    ) {
        if target.activation_gen.load(Ordering::Acquire) != target.expected_gen {
            return;
        }
        if is_prelogin {
            target.daemon_epoch.store(epoch, Ordering::Release);
            if let Some(serial) = serial_opt {
                let mut guard = target
                    .last_synced_cert_serial
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if guard.as_deref() != Some(serial.as_str()) {
                    *guard = Some(serial);
                    drop(guard);
                    target.cert_renewed.store(true, Ordering::Release);
                    fire_waker(target.event_waker);
                }
            }
        } else {
            let _ = self.sync_if_changed_default(target, serial_opt.as_deref(), epoch);
        }
    }

    /// 可注入拉取与写盘逻辑的确定性同步核心：
    /// 1. 仅当 `observed_serial` 为 `Some` 且非空，且相对 `last_synced_cert_serial` 或 `daemon_epoch` 发生变化时拉证；
    /// 2. 写盘成功后在微秒锁内二次复核 `activation_gen == expected_gen` 再推进 `last_synced_cert_serial` 并置 `cert_renewed`；
    /// 3. 拉证或写盘瞬态失败时绝不推进 `last_synced_cert_serial`，确保下拍自动重试。
    pub fn sync_if_changed_with<FFetch, FWrite>(
        &self,
        target: &CertSyncTarget<'_>,
        observed_serial: Option<&str>,
        observed_epoch: u64,
        fetch_cert: FFetch,
        write_cert: FWrite,
    ) -> Result<bool, String>
    where
        FFetch: FnOnce() -> Result<PublicDeviceCert, String>,
        FWrite: FnOnce(&PublicDeviceCert) -> Result<bool, String>,
    {
        let Some(serial) = observed_serial.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(false);
        };
        if target.activation_gen.load(Ordering::Acquire) != target.expected_gen {
            return Ok(false);
        }

        let _io_guard = self.sync_io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if target.activation_gen.load(Ordering::Acquire) != target.expected_gen {
            return Ok(false);
        }

        let prev_epoch = target.daemon_epoch.load(Ordering::Acquire);
        let needs_sync = {
            let guard = target
                .last_synced_cert_serial
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.as_deref() != Some(serial)
                || (observed_epoch != 0 && prev_epoch != 0 && observed_epoch != prev_epoch)
        };
        if !needs_sync {
            return Ok(false);
        }

        let pub_cert = fetch_cert()?;
        if target.activation_gen.load(Ordering::Acquire) != target.expected_gen {
            return Ok(false);
        }

        let _disk_changed = write_cert(&pub_cert)?;
        let synced_serial = if pub_cert.meta.serial_hex.trim().is_empty() {
            serial.to_string()
        } else {
            pub_cert.meta.serial_hex.clone()
        };

        let committed = {
            let mut guard = target
                .last_synced_cert_serial
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if target.activation_gen.load(Ordering::Acquire) != target.expected_gen {
                false
            } else {
                *guard = Some(synced_serial);
                if observed_epoch != 0 {
                    target.daemon_epoch.store(observed_epoch, Ordering::Release);
                }
                true
            }
        };

        if committed {
            target.cert_renewed.store(true, Ordering::Release);
            fire_waker(target.event_waker);
        }
        Ok(committed)
    }
}

struct WatcherSignal {
    stopped: bool,
    wake_seq: u64,
}

/// 守护纳管模式下的可中断后台证书观察者（支持 30s 兜底轮询与 `< 1ms` 即时唤醒）。
pub struct DaemonCertWatcher {
    signal: Arc<(Mutex<WatcherSignal>, Condvar)>,
    #[cfg_attr(not(test), allow(dead_code))]
    join: Option<JoinHandle<()>>,
}

/// 启动 [`DaemonCertWatcher`] 所需的共享上下文句柄。
pub struct WatcherContext {
    /// 单写者同步器。
    pub syncer: Arc<DaemonCertSyncer>,
    /// 认证会话管理器。
    pub manager: Arc<AuthSessionManager>,
    /// 用户态 `server.json` 路径。
    pub server_path: PathBuf,
    /// 单调激活代次原子计数器。
    pub activation_gen: Arc<AtomicU64>,
    /// 本轮激活期望代次。
    pub expected_gen: u64,
    /// 守护侧认证代次原子槽。
    pub daemon_epoch: Arc<AtomicU64>,
    /// 已同步证书序列号的微秒级叶锁槽。
    pub last_synced_cert_serial: Arc<Mutex<Option<String>>>,
    /// 证书更新待热刷原子标志。
    pub cert_renewed: Arc<AtomicBool>,
    /// 需要重新登录原因槽。
    pub relogin: Arc<Mutex<Option<String>>>,
    /// 引擎事件唤醒器槽。
    pub event_waker: Arc<Mutex<Option<WatcherEventWaker>>>,
}

impl DaemonCertWatcher {
    /// 以默认 30s 周期和真实 `daemon_ipc` 后端启动后台观察线程。
    pub fn spawn(ctx: WatcherContext) -> Self {
        Self::spawn_with_backend(
            ctx,
            DAEMON_CERT_WATCH_INTERVAL,
            || daemon_ipc::binding_status().map_err(|e| e.to_string()),
            || daemon_ipc::get_public_device_cert().map_err(|e| e.to_string()),
            |manager, server_path, pub_cert| {
                sync_public_cert_to_user_disk(manager, server_path, pub_cert)
            },
        )
    }

    /// 以可注入后端与自定义周期启动后台观察线程（供生产与确定性单元测试共用）。
    pub fn spawn_with_backend<FPoll, FFetch, FWrite>(
        ctx: WatcherContext,
        interval: Duration,
        mut poll_status: FPoll,
        mut fetch_cert: FFetch,
        mut write_cert: FWrite,
    ) -> Self
    where
        FPoll: FnMut() -> Result<BindingStatus, String> + Send + 'static,
        FFetch: FnMut() -> Result<PublicDeviceCert, String> + Send + 'static,
        FWrite: FnMut(&AuthSessionManager, &Path, &PublicDeviceCert) -> Result<bool, String>
            + Send
            + 'static,
    {
        let signal = Arc::new((
            Mutex::new(WatcherSignal {
                stopped: false,
                wake_seq: 0,
            }),
            Condvar::new(),
        ));
        let signal_bg = Arc::clone(&signal);
        let wait_interval = interval.max(Duration::from_millis(5));

        let join = thread::Builder::new()
            .name("rc-host-daemon-cert-watcher".to_string())
            .spawn(move || {
                let mut seen_wake_seq = 0u64;
                loop {
                    {
                        let (lock, cv) = &*signal_bg;
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.stopped {
                            break;
                        }
                        if guard.wake_seq == seen_wake_seq {
                            let (next_guard, _) = cv
                                .wait_timeout_while(guard, wait_interval, |s| {
                                    !s.stopped && s.wake_seq == seen_wake_seq
                                })
                                .unwrap_or_else(|e| e.into_inner());
                            guard = next_guard;
                        }
                        if guard.stopped {
                            break;
                        }
                        seen_wake_seq = guard.wake_seq;
                    }

                    if ctx.activation_gen.load(Ordering::Acquire) != ctx.expected_gen {
                        break;
                    }

                    match poll_status() {
                        Ok(st) => {
                            if ctx.activation_gen.load(Ordering::Acquire) != ctx.expected_gen {
                                break;
                            }
                            match st.state {
                                BindingState::BoundSelf => {
                                    if st.cert_serial_hex.is_some() {
                                        let target = CertSyncTarget {
                                            manager: &ctx.manager,
                                            server_path: &ctx.server_path,
                                            activation_gen: &ctx.activation_gen,
                                            expected_gen: ctx.expected_gen,
                                            daemon_epoch: &ctx.daemon_epoch,
                                            last_synced_cert_serial: &ctx.last_synced_cert_serial,
                                            cert_renewed: &ctx.cert_renewed,
                                            event_waker: &ctx.event_waker,
                                        };
                                        if let Err(err) = ctx.syncer.sync_if_changed_with(
                                            &target,
                                            st.cert_serial_hex.as_deref(),
                                            st.auth_epoch,
                                            &mut fetch_cert,
                                            |cert| write_cert(&ctx.manager, &ctx.server_path, cert),
                                        ) {
                                            diag_log!(
                                                "后台守护证书同步暂态失败（下拍重试）：{err}"
                                            );
                                        }
                                    }
                                }
                                BindingState::ReloginRequired => {
                                    let reason = st
                                        .last_error
                                        .filter(|s| !s.trim().is_empty())
                                        .unwrap_or_else(|| "登录已失效，请重新登录".to_string());
                                    if ctx.activation_gen.load(Ordering::Acquire)
                                        == ctx.expected_gen
                                    {
                                        let mut slot =
                                            ctx.relogin.lock().unwrap_or_else(|e| e.into_inner());
                                        if slot.is_none() {
                                            *slot = Some(reason);
                                        }
                                        drop(slot);
                                        fire_waker(&ctx.event_waker);
                                    }
                                    break;
                                }
                                BindingState::Unbound | BindingState::BoundOtherUser => {
                                    // 不在此处贸然登出，避免与 handoff 暂态窗口竞态。
                                }
                            }
                        }
                        Err(err) => {
                            diag_log!("后台守护证书状态巡检暂态失败：{err}");
                        }
                    }
                }
            })
            .ok();

        Self { signal, join }
    }

    /// `< 1ms` 非阻塞立即唤醒后台观察线程执行一次守护证书核对与热刷。
    pub fn trigger_now(&self) {
        let (lock, cv) = &*self.signal;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.stopped {
            guard.wake_seq = guard.wake_seq.wrapping_add(1);
            cv.notify_one();
        }
    }

    /// `< 1ms` 非阻塞置位停机标志并唤醒退出（绝不阻塞调用方，可安全在持有 `Engine` 锁时调用）。
    pub fn stop_nonblocking(&self) {
        let (lock, cv) = &*self.signal;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.stopped = true;
        cv.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn stop_and_join_for_test(&mut self) {
        self.stop_nonblocking();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DaemonCertWatcher {
    fn drop(&mut self) {
        self.stop_nonblocking();
    }
}

#[cfg(test)]
#[path = "daemon_cert_watcher_tests.rs"]
mod tests;
