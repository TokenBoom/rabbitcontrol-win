//! 守护服务凭据观察者（`DaemonAuthWatcher`，拆自 `daemon_auth.rs` 控文件体积）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rc_appcore::daemon_ipc::{self, BindingState, DaemonAuthError, DaemonManagedMarker};
use rc_client_core::auth_client::AuthSessionManager;

use super::{
    has_current_user_managed_marker, remove_managed_marker, sync_public_cert_to_user_disk,
};

/// `DaemonAuthWatcher` 轮询周期。
const WATCHER_INTERVAL: Duration = Duration::from_secs(15);

/// 守护服务凭据观察者（替代服务纳管态的 Core `AuthMaintainer`，15 秒可中断轮询，非阻塞停机）。
pub struct DaemonAuthWatcher {
    stopped: Arc<AtomicBool>,
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    join: Option<JoinHandle<()>>,
}

impl DaemonAuthWatcher {
    /// 启动观察线程：同步守护服务续签后的公开设备证书、感知 `ReloginRequired`。
    pub fn spawn(
        manager: Arc<AuthSessionManager>,
        server_path: PathBuf,
        handoff_paused: Arc<AtomicBool>,
        on_cert_synced: impl Fn(Option<u64>) + Send + Sync + 'static,
        on_relogin: impl Fn(String) + Send + Sync + 'static,
    ) -> Self {
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_bg = Arc::clone(&stopped);
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let signal_bg = Arc::clone(&stop_signal);
        let join = thread::Builder::new()
            .name("rc-ui-daemon-auth-watcher".to_string())
            .spawn(move || {
                let mut last_serial = manager
                    .cert_manager()
                    .load_device_cert_metadata()
                    .map(|m| m.serial_hex);
                let mut last_device_id = manager.server_config().cached_device_id;
                let mut last_epoch: u64 = 0;
                let mut relogin_sent = false;

                loop {
                    // 等待一个周期，或被 stop() 立即唤醒退出
                    {
                        let (lock, cvar) = &*signal_bg;
                        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        if *guard || stopped_bg.load(Ordering::Acquire) {
                            break;
                        }
                        let (guard, _) = cvar
                            .wait_timeout(guard, WATCHER_INTERVAL)
                            .unwrap_or_else(|e| e.into_inner());
                        if *guard || stopped_bg.load(Ordering::Acquire) {
                            break;
                        }
                    }

                    if handoff_paused.load(Ordering::Acquire) {
                        continue;
                    }

                    match daemon_ipc::binding_status() {
                        Ok(st) => {
                            if stopped_bg.load(Ordering::Acquire) {
                                break;
                            }
                            match st.state {
                                BindingState::BoundSelf => {
                                    relogin_sent = false;
                                    let changed = st.cert_serial_hex != last_serial
                                        || st.device_id != last_device_id
                                        || (last_epoch != 0 && st.auth_epoch != last_epoch);
                                    if changed || last_epoch == 0 {
                                        if let Ok(sanitized) = daemon_ipc::ensure_access_token(None)
                                        {
                                            if stopped_bg.load(Ordering::Acquire) {
                                                break;
                                            }
                                            let _ = manager.apply_external_session_if_logged_in(
                                                sanitized.into_memory_stored_session(),
                                            );
                                        }
                                        if stopped_bg.load(Ordering::Acquire) {
                                            break;
                                        }
                                        if let Ok(pub_cert) = daemon_ipc::get_public_device_cert() {
                                            if stopped_bg.load(Ordering::Acquire) {
                                                break;
                                            }
                                            if let Ok(disk_changed) = sync_public_cert_to_user_disk(
                                                &manager,
                                                &server_path,
                                                &pub_cert,
                                            ) {
                                                if (disk_changed || changed)
                                                    && !stopped_bg.load(Ordering::Acquire)
                                                {
                                                    on_cert_synced(Some(st.auth_epoch));
                                                }
                                            }
                                        }
                                        last_serial = st.cert_serial_hex;
                                        last_device_id = st.device_id;
                                        last_epoch = st.auth_epoch;
                                    }
                                }
                                BindingState::ReloginRequired => {
                                    if !relogin_sent && !stopped_bg.load(Ordering::Acquire) {
                                        relogin_sent = true;
                                        let reason = st.last_error.unwrap_or_else(|| {
                                            "登录已失效，请重新登录".to_string()
                                        });
                                        on_relogin(reason);
                                    }
                                }
                                BindingState::Unbound => {
                                    // 若当前没有交还暂存文件且曾标记为纳管态，说明守护被其他入口退出/解绑
                                    let staging = DaemonManagedMarker::handoff_staging_path();
                                    if !stopped_bg.load(Ordering::Acquire)
                                        && !handoff_paused.load(Ordering::Acquire)
                                        && !staging.exists()
                                        && has_current_user_managed_marker()
                                        && !relogin_sent
                                    {
                                        relogin_sent = true;
                                        remove_managed_marker();
                                        on_relogin(
                                            "后台服务的账号登录态已退出，请重新登录".to_string(),
                                        );
                                    }
                                }
                                BindingState::BoundOtherUser => {
                                    // 守护已被管理员覆盖绑定至其他用户
                                    if !stopped_bg.load(Ordering::Acquire)
                                        && has_current_user_managed_marker()
                                        && !relogin_sent
                                    {
                                        relogin_sent = true;
                                        remove_managed_marker();
                                        on_relogin(
                                            "后台服务已切换绑定账号，请重新登录".to_string(),
                                        );
                                    }
                                }
                            }
                        }
                        Err(
                            DaemonAuthError::HandoffInProgress
                            | DaemonAuthError::Stopping
                            | DaemonAuthError::Network(_)
                            | DaemonAuthError::NotRunning
                            | DaemonAuthError::Denied(_)
                            | DaemonAuthError::Other(_),
                        ) => {
                            // 静默退避：绝不因停服交接、重启或瞬态错误踢回登录页
                        }
                        Err(DaemonAuthError::ReloginRequired(msg)) => {
                            if !relogin_sent && !stopped_bg.load(Ordering::Acquire) {
                                relogin_sent = true;
                                on_relogin(msg);
                            }
                        }
                    }
                }
            })
            .ok();
        Self {
            stopped,
            stop_signal,
            join,
        }
    }

    /// 立即置位停止标志并唤醒观察线程；绝不在 UI 线程同步 `join()` 阻塞在途网络 IPC。
    pub fn stop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        let (lock, cvar) = &*self.stop_signal;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cvar.notify_all();
        // 分离回收句柄：后台线程在当前 IPC 返回后因 stopped 标志立即静默退出，不卡 UI / 注销
        let _ = self.join.take();
    }
}

impl Drop for DaemonAuthWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}
