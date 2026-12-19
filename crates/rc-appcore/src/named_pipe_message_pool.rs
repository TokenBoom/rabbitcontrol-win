//! MESSAGE 模式并发多实例命名管道服务端（行分隔 JSON，供 `rc-daemon` 与 `rc-host-agent` 8 并发控制面使用）。
//!
//! 并发与安全不变量：
//! - 首实例强制 `FILE_FLAG_FIRST_PIPE_INSTANCE` 防同名劫持；
//! - 每次 `accept` 成功后**先预创建下一个监听实例再移交当前连接**，确保内核监听实例数永不归零；
//! - 单个 [`MessagePipeConnection`] 归单一连接/工作线程独占（`Send` 且 `!Sync`），读写均走 Overlapped + `cancel_events`，
//!   并在读帧时支持 `ERROR_MORE_DATA (234)` 循环续读至上限（默认 `512 KiB`）；
//! - 停机时触发 `stop_event` 可毫秒级中断 `accept` 与 `finish_session` 等待，绝不卡死 SCM 停服。

use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_MORE_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_MESSAGE,
    PIPE_TYPE_MESSAGE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{ResetEvent, WaitForSingleObject, INFINITE};
use windows::Win32::System::IO::OVERLAPPED;

use super::{
    any_event_signaled, classify_io_error, encode_wide, is_broken_pipe_error, run_overlapped_io,
    run_overlapped_io_with_flag, wait_pending_overlapped, OverlappedWait, OwnedEvent, OwnedHandle,
    PipeError, PipeSecurity, CLIENT_CLOSE_WAIT_MS,
};

/// MESSAGE 模式并发管道默认最大实例数。
pub const DEFAULT_MESSAGE_PIPE_INSTANCES: u32 = 8;

/// MESSAGE 模式单帧最大安全上限（512 KiB，兼顾大账号增量同步与防 OOM DoS）。
pub const MAX_MESSAGE_FRAME_BYTES: usize = 512 * 1024;

/// 管道内核读写缓冲区大小（64 KiB）。
const MESSAGE_PIPE_BUFFER_BYTES: u32 = 64 * 1024;

/// 读消息帧单块缓冲大小（64 KiB；遇 `ERROR_MORE_DATA` 自动循环续读）。
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// MESSAGE 模式循环续读一帧（完整支持 `ERROR_MORE_DATA (234)`，遵守总截止时间与 `max_frame_bytes`）。
pub(crate) fn read_message_frame(
    handle: HANDLE,
    io_event: HANDLE,
    cancel_events: &[HANDLE],
    max_frame_bytes: usize,
    timeout_ms: u32,
) -> Result<String, PipeError> {
    read_message_frame_with_flag(
        handle,
        io_event,
        cancel_events,
        None,
        max_frame_bytes,
        timeout_ms,
    )
}

pub(crate) fn read_message_frame_with_flag(
    handle: HANDLE,
    io_event: HANDLE,
    cancel_events: &[HANDLE],
    cancel_flag: Option<&AtomicBool>,
    max_frame_bytes: usize,
    timeout_ms: u32,
) -> Result<String, PipeError> {
    let cap = max_frame_bytes.clamp(1024, MAX_MESSAGE_FRAME_BYTES);
    let chunk_size = cap.min(READ_CHUNK_BYTES);
    let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
    let mut out = Vec::new();
    let mut chunk = vec![0u8; chunk_size];

    loop {
        let remaining_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(u128::from(u32::MAX - 1)) as u32;
        if remaining_ms == 0 && !out.is_empty() {
            return Err(PipeError::TimedOut("读取消息帧"));
        }
        let step_timeout = remaining_ms.max(1);
        match run_overlapped_io_with_flag(
            handle,
            io_event,
            cancel_events,
            cancel_flag,
            step_timeout,
            |overlapped| unsafe { ReadFile(handle, Some(&mut chunk), None, Some(overlapped)) },
        ) {
            OverlappedWait::Completed(read) => {
                let n = (read as usize).min(chunk.len());
                if out.len().saturating_add(n) > cap {
                    return Err(PipeError::Io(format!("消息帧超出上限（>{cap} 字节）")));
                }
                out.extend_from_slice(&chunk[..n]);
                break;
            }
            OverlappedWait::Failed {
                err, transferred, ..
            } if err.code() == ERROR_MORE_DATA.to_hresult() => {
                let n = if transferred > 0 {
                    (transferred as usize).min(chunk.len())
                } else {
                    chunk.len()
                };
                if out.len().saturating_add(n) > cap {
                    return Err(PipeError::Io(format!("消息帧超出上限（>{cap} 字节）")));
                }
                out.extend_from_slice(&chunk[..n]);
                continue;
            }
            OverlappedWait::TimedOut { .. } => return Err(PipeError::TimedOut("读取消息帧")),
            OverlappedWait::Cancelled { .. } => return Err(PipeError::Cancelled),
            OverlappedWait::Failed { err, .. } => return Err(classify_io_error("读取消息帧", err)),
        }
    }

    let text = String::from_utf8_lossy(&out).into_owned();
    Ok(text.trim_end_matches(['\n', '\r']).to_string())
}

/// MESSAGE 模式单连接独占句柄（归单个工作线程独占，`Send` 且 `!Sync`）。
pub struct MessagePipeConnection {
    handle: OwnedHandle,
    io_event: OwnedEvent,
    max_frame_bytes: usize,
}

impl MessagePipeConnection {
    /// 底层管道原始句柄（供调用方做 `ImpersonateNamedPipeClient` 或 `GetNamedPipeClientProcessId` 鉴权）。
    pub fn raw_handle(&self) -> HANDLE {
        self.handle.0
    }

    /// 读一帧客户端请求（支持 `ERROR_MORE_DATA` 循环续读与即时取消）。
    pub fn read_frame(
        &self,
        cancel_events: &[HANDLE],
        timeout_ms: u32,
    ) -> Result<String, PipeError> {
        read_message_frame(
            self.handle.0,
            self.io_event.raw(),
            cancel_events,
            self.max_frame_bytes,
            timeout_ms,
        )
    }

    /// 写一帧响应（追加 `\n` 结尾，带超时与即时取消）。
    pub fn write_frame(
        &self,
        frame: &str,
        cancel_events: &[HANDLE],
        timeout_ms: u32,
    ) -> Result<(), PipeError> {
        let mut data = frame.as_bytes().to_vec();
        data.push(b'\n');
        match run_overlapped_io(
            self.handle.0,
            self.io_event.raw(),
            cancel_events,
            timeout_ms,
            |overlapped| unsafe { WriteFile(self.handle.0, Some(&data), None, Some(overlapped)) },
        ) {
            OverlappedWait::Completed(_) => Ok(()),
            OverlappedWait::TimedOut { .. } => Err(PipeError::TimedOut("发送响应")),
            OverlappedWait::Cancelled { .. } => Err(PipeError::Cancelled),
            OverlappedWait::Failed { err, .. } => Err(classify_io_error("发送响应", err)),
        }
    }

    /// 优雅等待客户端读完并关闭连接（可被 `cancel_events` 立即中断），随后断开本实例。
    pub fn finish_session(self, cancel_events: &[HANDLE]) {
        if !any_event_signaled(cancel_events) {
            let mut scratch = [0u8; 256];
            let _ = run_overlapped_io(
                self.handle.0,
                self.io_event.raw(),
                cancel_events,
                CLIENT_CLOSE_WAIT_MS,
                |overlapped| unsafe {
                    ReadFile(self.handle.0, Some(&mut scratch), None, Some(overlapped))
                },
            );
        }
        unsafe {
            let _ = DisconnectNamedPipe(self.handle.0);
        }
    }
}

/// 并发多实例 MESSAGE 模式命名管道服务端（首实例 `FILE_FLAG_FIRST_PIPE_INSTANCE`）。
pub struct ConcurrentMessagePipeServer {
    wide_name: Vec<u16>,
    security: Option<PipeSecurity>,
    max_instances: u32,
    max_frame_bytes: usize,
    next_listener: Option<OwnedHandle>,
    connect_event: OwnedEvent,
}

impl ConcurrentMessagePipeServer {
    /// 创建多实例 MESSAGE 管道服务端；`sddl` 为 `None` 时用进程默认 DACL，`max_instances == 0` 默认 8。
    pub fn create(
        name: &str,
        sddl: Option<&str>,
        max_instances: u32,
        max_frame_bytes: usize,
    ) -> windows::core::Result<Self> {
        let security = match sddl {
            Some(s) => Some(PipeSecurity::from_sddl(s)?),
            None => None,
        };
        let connect_event = OwnedEvent::new_manual_reset()?;
        let max_instances = if max_instances == 0 {
            DEFAULT_MESSAGE_PIPE_INSTANCES
        } else {
            max_instances.clamp(2, 63)
        };
        // 额外保留 1 个待命监听槽位：即使工作线程池满负荷占满 max_instances，内核监听实例数也永不归零。
        let kernel_max_instances = max_instances.saturating_add(1).min(64);
        let max_frame_bytes = max_frame_bytes.clamp(1024, MAX_MESSAGE_FRAME_BYTES);
        let mut server = Self {
            wide_name: encode_wide(name),
            security,
            max_instances: kernel_max_instances,
            max_frame_bytes,
            next_listener: None,
            connect_event,
        };
        let first = server.create_instance(true)?;
        server.next_listener = Some(first);
        Ok(server)
    }

    fn create_instance(&self, first: bool) -> windows::core::Result<OwnedHandle> {
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let sa = self.security.as_ref().map(PipeSecurity::attributes);
        let sa_ptr = sa.as_ref().map(|attrs| attrs as *const _);
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(self.wide_name.as_ptr()),
                open_mode,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT,
                self.max_instances,
                MESSAGE_PIPE_BUFFER_BYTES,
                MESSAGE_PIPE_BUFFER_BYTES,
                0,
                sa_ptr,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(windows::core::Error::from_win32());
        }
        Ok(OwnedHandle(handle))
    }

    /// 阻塞等待下一条客户端连接；`stop_event` 置位时立即返回 `Ok(None)`（零泄漏、零 UAF）。
    ///
    /// 行为与 `ConcurrentPipeServer::accept` 对齐：
    /// - 实例满载（`ERROR_PIPE_BUSY`）时等待 `stop_event` 50 ms 后重试，不终止监听循环；
    /// - 客户端提前断开（`ERROR_NO_DATA` / `ERROR_BROKEN_PIPE`）时必先 `DisconnectNamedPipe` 再复用监听句柄，防止句柄滞留 `FILE_PIPE_CLOSING_STATE`；
    /// - 建连完成后再次检查 `stop_event`，防止同步建连竞态在停机瞬间放行新连接。
    pub fn accept(
        &mut self,
        stop_event: &OwnedEvent,
    ) -> Result<Option<MessagePipeConnection>, PipeError> {
        loop {
            if stop_event.is_signaled() {
                return Ok(None);
            }
            let listener = match self.next_listener.take() {
                Some(h) => h,
                None => match self.create_instance(false) {
                    Ok(h) => h,
                    Err(err) if err.code() == ERROR_PIPE_BUSY.to_hresult() => {
                        if unsafe { WaitForSingleObject(stop_event.raw(), 50) == WAIT_OBJECT_0 } {
                            return Ok(None);
                        }
                        continue;
                    }
                    Err(err) => {
                        return Err(PipeError::Io(format!("创建后续管道监听实例失败：{err}")));
                    }
                },
            };

            unsafe {
                let _ = ResetEvent(self.connect_event.raw());
            }
            let mut overlapped = OVERLAPPED {
                hEvent: self.connect_event.raw(),
                ..Default::default()
            };
            let connected = match unsafe { ConnectNamedPipe(listener.0, Some(&mut overlapped)) } {
                Ok(()) => true,
                Err(err) if err.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
                Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
                    match wait_pending_overlapped(
                        listener.0,
                        self.connect_event.raw(),
                        &mut overlapped,
                        &[stop_event.raw()],
                        INFINITE,
                    ) {
                        OverlappedWait::Completed(_) => true,
                        OverlappedWait::Cancelled { .. } | OverlappedWait::TimedOut { .. } => {
                            self.next_listener = Some(listener);
                            return Ok(None);
                        }
                        OverlappedWait::Failed { err, .. } => {
                            unsafe {
                                let _ = DisconnectNamedPipe(listener.0);
                            }
                            self.next_listener = Some(listener);
                            if is_broken_pipe_error(&err) {
                                continue;
                            }
                            return Err(classify_io_error("等待客户端连接", err));
                        }
                    }
                }
                Err(err) => {
                    unsafe {
                        let _ = DisconnectNamedPipe(listener.0);
                    }
                    self.next_listener = Some(listener);
                    if is_broken_pipe_error(&err) {
                        continue;
                    }
                    return Err(classify_io_error("等待客户端连接", err));
                }
            };

            if connected {
                if stop_event.is_signaled() {
                    unsafe {
                        let _ = DisconnectNamedPipe(listener.0);
                    }
                    self.next_listener = Some(listener);
                    return Ok(None);
                }
                // 先预创建下一个监听实例再移交当前连接，保证内核监听实例数永不归零
                match self.create_instance(false) {
                    Ok(next) => self.next_listener = Some(next),
                    Err(err) => {
                        tracing::debug!(
                            "[pipe] 预创建下一个 MESSAGE 管道监听实例暂缓（当前并发已达上限）：{err}"
                        );
                    }
                }
                let io_event = OwnedEvent::new_manual_reset()
                    .map_err(|err| PipeError::Io(format!("创建管道连接事件失败：{err}")))?;
                return Ok(Some(MessagePipeConnection {
                    handle: listener,
                    io_event,
                    max_frame_bytes: self.max_frame_bytes,
                }));
            }
        }
    }
}
