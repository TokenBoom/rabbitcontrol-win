//! Windows 命名管道本地 IPC 传输（当前用户 SID 独占 SDDL + `FILE_FLAG_FIRST_PIPE_INSTANCE` + 双向身份校验，零 `unsafe`）。

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rc_appcore::named_pipe::{
    current_session_id, round_trip_with_options_cancellable, ConcurrentMessagePipeServer,
    OwnedEvent, PipeError,
};
use rc_ctl_core::error::{CtlError, CtlErrorCode};
use rc_ctl_core::ipc::{LocalIpcTransport, MAX_IPC_LINE_BYTES};

const MAX_IPC_CONNS: usize = 32;

/// 规范化 Windows 路径用于管道名哈希：消除相对路径、正反斜杠、尾部反斜杠与 `\\?\` 差异。
pub fn normalize_config_dir_for_pipe_hash(config_dir: &Path) -> String {
    let abs = std::fs::canonicalize(config_dir).unwrap_or_else(|_| {
        if config_dir.is_absolute() {
            config_dir.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(config_dir))
                .unwrap_or_else(|_| config_dir.to_path_buf())
        }
    });

    // 剥离 Windows verbatim 前缀 `\\?\`（并将 `\\?\UNC\server\share` 归回 `\\server\share`）。
    let raw = abs.to_string_lossy();
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };

    // 统一分隔符为 `\`，折叠 `.` 与重复分隔符。
    let unified = stripped.replace('/', r"\");
    let mut normalized = PathBuf::new();
    for comp in Path::new(&unified).components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }

    let mut s = normalized.to_string_lossy().replace('/', r"\");
    // 去除末尾多余反斜杠（保留盘符根目录如 `C:\`）。
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    s.to_ascii_lowercase()
}

/// 计算按 `(session_id, normalized_config_dir)` 隔离的确定性 Windows 命名管道名。
#[must_use]
pub fn pipe_name_for_config_dir(config_dir: &Path) -> String {
    let sid = current_session_id();
    let normalized = normalize_config_dir_for_pipe_hash(config_dir);
    let hash = fnv1a_64(normalized.as_bytes());
    format!(r"\\.\pipe\rabbitcontrol-cli-s{sid}-{hash:016x}")
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Windows 命名管道本地 IPC 实现（复用 `rc-appcore::named_pipe` 零 UB Overlapped 引擎）。
#[derive(Debug, Default)]
pub struct WinNamedPipeIpc;

impl LocalIpcTransport for WinNamedPipeIpc {
    fn round_trip(
        &self,
        config_dir: &Path,
        line: &str,
        timeout: Duration,
    ) -> Result<String, CtlError> {
        let pipe = pipe_name_for_config_dir(config_dir);
        let timeout_ms = timeout.as_millis().clamp(200, u128::from(u32::MAX - 1)) as u32;

        // 校验服务端可执行文件名与当前进程同目录同映像（兼容生产 rcctl.exe 与测试二进制）。
        let exe_name = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
        let server_identity_rejected = AtomicBool::new(false);
        let verify_cb = |pipe_handle: windows::Win32::Foundation::HANDLE| {
            let ok = exe_name.as_deref().is_some_and(|name| {
                rc_win32core::session_probe::verify_pipe_server_same_dir(pipe_handle, &[name])
            });
            if !ok {
                server_identity_rejected.store(true, Ordering::Release);
            }
            ok
        };

        // 强制 `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION` 防 Named Pipe Impersonation LPE。
        match round_trip_with_options_cancellable(
            &pipe,
            line,
            MAX_IPC_LINE_BYTES,
            timeout_ms,
            true,
            Some(&verify_cb),
            &[],
        ) {
            Ok(reply) => Ok(reply),
            Err(_) if server_identity_rejected.load(Ordering::Acquire) => Err(CtlError::new(
                CtlErrorCode::AuthRequired,
                "守护命名管道服务端进程身份校验未通过，已拒绝发送本地凭据",
            )),
            Err(PipeError::NotFound) => Err(CtlError::new(
                CtlErrorCode::DaemonNotRunning,
                format!("Windows 守护命名管道未运行 ({pipe})"),
            )),
            Err(PipeError::TimedOut("连接管道")) => Err(CtlError::new(
                CtlErrorCode::IoError,
                format!("等待守护命名管道空闲超时 ({pipe})"),
            )),
            Err(err) => Err(CtlError::new(
                CtlErrorCode::IoError,
                format!("守护命名管道通信失败: {err}"),
            )
            .with_side_effect_possible(true)),
        }
    }

    fn serve_loop(
        &self,
        config_dir: &Path,
        stop: Arc<AtomicBool>,
        handler: Arc<dyn Fn(String) -> String + Send + Sync>,
    ) -> Result<(), CtlError> {
        std::fs::create_dir_all(config_dir)
            .map_err(|e| CtlError::new(CtlErrorCode::IoError, format!("创建配置目录失败: {e}")))?;

        let my_sid_str =
            rc_win32core::session_probe::current_user_sid_string().ok_or_else(|| {
                CtlError::new(
                    CtlErrorCode::IoError,
                    "无法查询当前 Windows 用户 SID，拒绝暴露命名管道",
                )
            })?;
        let my_sid_bytes = Arc::new(
            rc_win32core::session_probe::current_user_sid_bytes().ok_or_else(|| {
                CtlError::new(
                    CtlErrorCode::IoError,
                    "无法查询当前 Windows 用户 SID 字节序列",
                )
            })?,
        );
        // 严格仅授权当前 Windows 用户 SID（D:P 保护 DACL 防止继承宽松权限）。
        let sddl = format!("D:P(A;;GA;;;{my_sid_str})");
        let pipe = pipe_name_for_config_dir(config_dir);

        let mut server =
            ConcurrentMessagePipeServer::create(&pipe, Some(&sddl), 8, MAX_IPC_LINE_BYTES)
                .map_err(|e| {
                    // `FILE_FLAG_FIRST_PIPE_INSTANCE` 在同名管道已被存活守护占用时返回 ERROR_ACCESS_DENIED (5)。
                    if e.code() == windows::Win32::Foundation::ERROR_ACCESS_DENIED.to_hresult() {
                        CtlError::new(
                            CtlErrorCode::DeviceAlreadyConnected,
                            "已有存活的 rcctl daemon 正在监听该配置目录",
                        )
                    } else {
                        CtlError::new(
                            CtlErrorCode::IoError,
                            format!("创建 Windows 命名管道失败 ({pipe}): {e}"),
                        )
                    }
                })?;

        let stop_event =
            Arc::new(OwnedEvent::new_manual_reset().map_err(|e| {
                CtlError::new(CtlErrorCode::IoError, format!("创建停机事件失败: {e}"))
            })?);

        // 轻量停机信号桥接线程：将 AtomicBool 立即映射为 Win32 Event 唤醒 accept。
        let bridge_stop = Arc::clone(&stop);
        let bridge_event = Arc::clone(&stop_event);
        let bridge_exit = Arc::new(AtomicBool::new(false));
        let bridge_exit_bg = Arc::clone(&bridge_exit);
        let bridge_thread = std::thread::Builder::new()
            .name("rcctl-pipe-stop-bridge".to_string())
            .spawn(move || {
                while !bridge_exit_bg.load(Ordering::Acquire) {
                    if bridge_stop.load(Ordering::Acquire) {
                        bridge_event.set();
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            })
            .ok();

        let active_conns = Arc::new(AtomicUsize::new(0));
        let inflight = Arc::new((Mutex::new(0usize), Condvar::new()));

        while !stop.load(Ordering::Acquire) {
            match server.accept(&stop_event) {
                Ok(Some(conn)) => {
                    if active_conns.fetch_add(1, Ordering::AcqRel) >= MAX_IPC_CONNS {
                        active_conns.fetch_sub(1, Ordering::AcqRel);
                        // 立即关闭句柄，绝不在 accept 线程调用 3s finish_session 阻塞正常客户端。
                        drop(conn);
                        continue;
                    }
                    {
                        let mut n = inflight.0.lock().unwrap_or_else(|e| e.into_inner());
                        *n += 1;
                    }
                    let h = Arc::clone(&handler);
                    let active_bg = Arc::clone(&active_conns);
                    let inflight_bg = Arc::clone(&inflight);
                    let worker_stop = Arc::clone(&stop_event);
                    let stop_flag = Arc::clone(&stop);
                    let expected_sid = Arc::clone(&my_sid_bytes);
                    let spawned = std::thread::Builder::new()
                        .name("rcctl-pipe-conn".to_string())
                        .spawn(move || {
                            struct Guard(Arc<AtomicUsize>, Arc<(Mutex<usize>, Condvar)>);
                            impl Drop for Guard {
                                fn drop(&mut self) {
                                    self.0.fetch_sub(1, Ordering::AcqRel);
                                    let mut n = self.1 .0.lock().unwrap_or_else(|e| e.into_inner());
                                    *n = n.saturating_sub(1);
                                    self.1 .1.notify_all();
                                }
                            }
                            let _guard = Guard(active_bg, inflight_bg);
                            let mut keep_flush_for_stop = false;
                            if let Ok(req_line) = conn.read_frame(&[worker_stop.raw()], 30_000) {
                                // Win32 强制前置条件：ImpersonateNamedPipeClient 必须在至少完成一次 ReadFile 之后调用。
                                let peer_ok =
                                    rc_win32core::session_probe::impersonate_pipe_client_identity(
                                        conn.raw_handle(),
                                    )
                                    .is_some_and(|id| {
                                        id.at_least_medium && id.sid == *expected_sid
                                    });
                                if peer_ok {
                                    let was_stopped = stop_flag.load(Ordering::Acquire);
                                    let resp = h(req_line);
                                    // Stop 响应本身需要允许刷出，因此写响应不传 stop_event 取消，
                                    // 且写成功后 finish_session 亦不传入 worker_stop，避免 DisconnectNamedPipe 丢弃未读 ACK。
                                    if conn.write_frame(&resp, &[], 65_000).is_ok()
                                        && !was_stopped
                                        && stop_flag.load(Ordering::Acquire)
                                    {
                                        keep_flush_for_stop = true;
                                    }
                                }
                            }
                            if keep_flush_for_stop {
                                conn.finish_session(&[]);
                            } else {
                                conn.finish_session(&[worker_stop.raw()]);
                            }
                        });
                    if spawned.is_err() {
                        active_conns.fetch_sub(1, Ordering::AcqRel);
                        let mut n = inflight.0.lock().unwrap_or_else(|e| e.into_inner());
                        *n = n.saturating_sub(1);
                        inflight.1.notify_all();
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }

        bridge_exit.store(true, Ordering::Release);
        stop_event.set();
        if let Some(th) = bridge_thread {
            let _ = th.join();
        }

        // 等待在途连接（尤其是 Stop 响应）写完刷盘，上限 2 秒。
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut n = inflight.0.lock().unwrap_or_else(|e| e.into_inner());
        while *n > 0 {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (next, _) = inflight
                .1
                .wait_timeout(n, rem)
                .unwrap_or_else(|e| e.into_inner());
            n = next;
        }
        Ok(())
    }
}
