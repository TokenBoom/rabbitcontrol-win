//! BYTE 模式并发命名管道服务端与 4 字节小端长度前缀持久化双工流。
//!
//! 并发与安全不变量：
//! - [`ConcurrentPipeServer`] 首实例强制 `FILE_FLAG_FIRST_PIPE_INSTANCE` 防同名劫持；
//!   每次 `accept` 成功后**先预创建下一个监听实例再移交当前连接句柄**，确保内核实例数永不归零；
//! - [`LengthPrefixedPipe`] 归单一连接线程独占（`Send` 但 `!Sync`），通过 `cancel_events: &[HANDLE]`
//!   在各自线程内部对其独占管道执行 `CancelIoEx + GetOverlappedResult(..., true)`，严禁跨线程裸句柄撤单；
//! - 帧格式为 `[u32_le len][payload]`（`1 <= len <= MAX_LENGTH_PREFIXED_FRAME_BYTES` = 4 MiB），
//!   彻底消除 `PIPE_READMODE_BYTE` 粘包、半包与消息截断。

use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    ERROR_SEM_TIMEOUT, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_FIRST_PIPE_INSTANCE,
    FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_NONE, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, WaitNamedPipeW, NMPWAIT_NOWAIT,
    PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{ResetEvent, WaitForSingleObject, INFINITE};
use windows::Win32::System::IO::OVERLAPPED;
use zeroize::Zeroizing;

use super::{
    any_event_signaled, classify_io_error, encode_wide, is_broken_pipe_error, run_overlapped_io,
    wait_pending_overlapped, AtomicWriteError, OverlappedWait, OwnedEvent, OwnedHandle, PipeError,
    PipeSecurity,
};

/// 长度前缀帧最大载荷上限（4 MiB，足以覆盖 256×256 光标与大批量输入，同时封堵 OOM DoS）。
pub const MAX_LENGTH_PREFIXED_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// 并发管道默认最大实例数（同时容纳采集连接 + 多条输入/唤醒连接 + 交接期重叠连接）。
const DEFAULT_MAX_INSTANCES: u32 = 16;

/// 管道内核读写缓冲区大小（64 KiB，单次原子写入所有控制帧无需拆包）。
const PIPE_BUFFER_BYTES: u32 = 64 * 1024;

/// 当空闲读头超时为 `INFINITE` 时，收到头部后读取完整载荷体的最长容忍时间（毫秒，防半包挂死）。
const BODY_TIMEOUT_ON_INFINITE_HEADER_MS: u32 = 10_000;

/// 并发多实例 BYTE 模式命名管道服务端（用于 `desktop-helper` 等持久化双工通道）。
pub struct ConcurrentPipeServer {
    wide_name: Vec<u16>,
    security: Option<PipeSecurity>,
    max_instances: u32,
    max_frame_bytes: usize,
    next_listener: Option<OwnedHandle>,
    connect_event: OwnedEvent,
}

impl ConcurrentPipeServer {
    /// 创建并发管道服务端：首实例带 `FILE_FLAG_FIRST_PIPE_INSTANCE`，若同名管道已存在则立即报错。
    ///
    /// - `sddl` 为 `None` 时使用进程默认 DACL；非 `None` 时以相同安全描述符应用于每个后续实例；
    /// - `max_instances` 夹紧在 `2..=254`（传 `0` 使用默认值 `16`）。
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
            DEFAULT_MAX_INSTANCES
        } else {
            max_instances.clamp(2, 254)
        };
        let max_frame_bytes = max_frame_bytes.clamp(1024, MAX_LENGTH_PREFIXED_FRAME_BYTES);
        let mut server = Self {
            wide_name: encode_wide(name),
            security,
            max_instances,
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
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                self.max_instances,
                PIPE_BUFFER_BYTES,
                PIPE_BUFFER_BYTES,
                0,
                sa_ptr,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(windows::core::Error::from_win32());
        }
        Ok(OwnedHandle(handle))
    }

    /// 阻塞等待下一条客户端连接；当 `stop_event` 触发时立即返回 `Ok(None)`（零泄漏、零 UAF）。
    ///
    /// 接受连接后**立即预创建下一个监听实例**再把已连接句柄包装为 [`LengthPrefixedPipe`] 返回，
    /// 保证内核监听实例数永不归零。
    pub fn accept(
        &mut self,
        stop_event: &OwnedEvent,
    ) -> Result<Option<LengthPrefixedPipe>, PipeError> {
        loop {
            if stop_event.is_signaled() {
                return Ok(None);
            }
            let listener = match self.next_listener.take() {
                Some(h) => h,
                None => match self.create_instance(false) {
                    Ok(h) => h,
                    Err(err) if err.code() == ERROR_PIPE_BUSY.to_hresult() => {
                        // 所有实例槽位正忙：等待停机事件最多 50 ms 后重试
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
                            // 停机退出：把监听句柄放回结构体内待 Drop，绝不在运行期提前归零内核实例。
                            self.next_listener = Some(listener);
                            return Ok(None);
                        }
                        OverlappedWait::Failed { err, .. } => {
                            // 握手期失败：先断开并归还监听句柄，确保内核管道实例数永不归零（防劫持窗口）。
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
                // 若在客户端连入竞态瞬间已收到停机信号，直接断开并退出，不再移交新连接。
                if stop_event.is_signaled() {
                    unsafe {
                        let _ = DisconnectNamedPipe(listener.0);
                    }
                    self.next_listener = Some(listener);
                    return Ok(None);
                }
                // 在移交当前连接前先补齐下一个监听实例，确保内核实例数永不归零。
                if let Ok(next) = self.create_instance(false) {
                    self.next_listener = Some(next);
                }
                let pipe = LengthPrefixedPipe::new(listener, self.max_frame_bytes, true)?;
                return Ok(Some(pipe));
            }
        }
    }
}

/// 4 字节小端长度前缀的 Overlapped 持久化双工管道（独占句柄，`Send` 且 `!Sync`）。
pub struct LengthPrefixedPipe {
    handle: OwnedHandle,
    io_event: OwnedEvent,
    max_frame_bytes: usize,
    is_server: bool,
}

// SAFETY: 句柄与事件均为本结构体独占拥有，转移至单一处理线程安全（故意不实现 Sync）。
unsafe impl Send for LengthPrefixedPipe {}

impl LengthPrefixedPipe {
    pub(crate) fn new(
        handle: OwnedHandle,
        max_frame_bytes: usize,
        is_server: bool,
    ) -> Result<Self, PipeError> {
        let io_event = OwnedEvent::new_manual_reset()
            .map_err(|err| PipeError::Io(format!("创建管道 I/O 事件失败：{err}")))?;
        Ok(Self {
            handle,
            io_event,
            max_frame_bytes: max_frame_bytes.clamp(1024, MAX_LENGTH_PREFIXED_FRAME_BYTES),
            is_server,
        })
    }

    /// 底层原始管道句柄（供服务端调用 `GetNamedPipeClientProcessId` 鉴权，严禁关闭或跨线程撤单）。
    pub fn raw_handle(&self) -> HANDLE {
        self.handle.0
    }

    /// 读取一整帧载荷（`[u32_le len][payload]`）。
    ///
    /// - `timeout_ms == INFINITE` 时，等待帧头不超时，但一旦收到头部则帧体必须在 10 秒内读齐（防半包挂死）；
    /// - `cancel_events` 任一事件置位时，当前线程立即执行 `CancelIoEx + GetOverlappedResult(..., true)` 并返回 [`PipeError::Cancelled`]。
    pub fn read_frame(
        &self,
        timeout_ms: u32,
        cancel_events: &[HANDLE],
    ) -> Result<Vec<u8>, PipeError> {
        let mut header = [0u8; 4];
        let deadline = if timeout_ms == INFINITE {
            None
        } else {
            Some(Instant::now() + Duration::from_millis(u64::from(timeout_ms)))
        };
        self.read_exact_with_deadline(&mut header, deadline, cancel_events, "读取帧头")?;

        let payload_len = u32::from_le_bytes(header) as usize;
        if payload_len == 0 || payload_len > self.max_frame_bytes {
            return Err(PipeError::Io(format!(
                "收到非法帧长度 {payload_len}（合法范围 1..={}）",
                self.max_frame_bytes
            )));
        }

        let body_deadline = deadline.unwrap_or_else(|| {
            Instant::now() + Duration::from_millis(u64::from(BODY_TIMEOUT_ON_INFINITE_HEADER_MS))
        });
        let mut payload = Zeroizing::new(vec![0u8; payload_len]);
        self.read_exact_with_deadline(
            &mut payload,
            Some(body_deadline),
            cancel_events,
            "读取帧体",
        )?;
        Ok(std::mem::take(&mut *payload))
    }

    fn read_exact_with_deadline(
        &self,
        mut dst: &mut [u8],
        deadline: Option<Instant>,
        cancel_events: &[HANDLE],
        what: &'static str,
    ) -> Result<(), PipeError> {
        while !dst.is_empty() {
            if any_event_signaled(cancel_events) {
                return Err(PipeError::Cancelled);
            }
            let remaining_ms = match deadline {
                None => INFINITE,
                Some(dl) => {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(PipeError::TimedOut(what));
                    }
                    (rem.as_millis().min(u128::from(u32::MAX - 1)) as u32).max(1)
                }
            };
            let n = match run_overlapped_io(
                self.handle.0,
                self.io_event.raw(),
                cancel_events,
                remaining_ms,
                |overlapped| unsafe { ReadFile(self.handle.0, Some(dst), None, Some(overlapped)) },
            ) {
                OverlappedWait::Completed(0) => return Err(PipeError::BrokenPipe),
                OverlappedWait::Completed(n) => n as usize,
                OverlappedWait::TimedOut { .. } => return Err(PipeError::TimedOut(what)),
                OverlappedWait::Cancelled { .. } => return Err(PipeError::Cancelled),
                OverlappedWait::Failed { err, .. } => return Err(classify_io_error(what, err)),
            };
            if n > dst.len() {
                return Err(PipeError::Io(format!("{what}返回了越界字节数 {n}")));
            }
            dst = &mut dst[n..];
        }
        Ok(())
    }

    /// 写入一整帧载荷（常规错误接口）。
    pub fn write_frame(
        &self,
        payload: &[u8],
        timeout_ms: u32,
        cancel_events: &[HANDLE],
    ) -> Result<(), PipeError> {
        self.write_frame_atomic_report(payload, timeout_ms, cancel_events)
            .map_err(AtomicWriteError::into_pipe_error)
    }

    /// 写入一整帧载荷，并向调用方精确汇报失败时是否确定「0 字节送达管道」。
    ///
    /// 4 字节长度前缀与 `payload` 合并为单块连续缓冲一次写入；在发送含跨进程 `DuplicateHandle`
    /// 句柄的 `SurfaceReady` 帧时，仅当返回 [`AtomicWriteError::ZeroBytesDelivered`] 时才回滚远端句柄。
    pub fn write_frame_atomic_report(
        &self,
        payload: &[u8],
        timeout_ms: u32,
        cancel_events: &[HANDLE],
    ) -> Result<(), AtomicWriteError> {
        if payload.is_empty() || payload.len() > self.max_frame_bytes {
            return Err(AtomicWriteError::ZeroBytesDelivered(PipeError::Io(
                format!(
                    "发送帧长度非法 {}（合法范围 1..={}）",
                    payload.len(),
                    self.max_frame_bytes
                ),
            )));
        }
        let mut framed = Zeroizing::new(Vec::with_capacity(4 + payload.len()));
        framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        framed.extend_from_slice(payload);

        let deadline = if timeout_ms == INFINITE {
            None
        } else {
            Some(Instant::now() + Duration::from_millis(u64::from(timeout_ms)))
        };

        let mut offset = 0usize;
        while offset < framed.len() {
            if any_event_signaled(cancel_events) {
                return Err(if offset == 0 {
                    AtomicWriteError::ZeroBytesDelivered(PipeError::Cancelled)
                } else {
                    AtomicWriteError::PartiallyDelivered(PipeError::Cancelled)
                });
            }
            let remaining_ms = match deadline {
                None => INFINITE,
                Some(dl) => {
                    let rem = dl.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(if offset == 0 {
                            AtomicWriteError::ZeroBytesDelivered(PipeError::TimedOut("写入帧"))
                        } else {
                            AtomicWriteError::PartiallyDelivered(PipeError::TimedOut("写入帧"))
                        });
                    }
                    (rem.as_millis().min(u128::from(u32::MAX - 1)) as u32).max(1)
                }
            };
            let slice = &framed[offset..];
            match run_overlapped_io(
                self.handle.0,
                self.io_event.raw(),
                cancel_events,
                remaining_ms,
                |overlapped| unsafe {
                    WriteFile(self.handle.0, Some(slice), None, Some(overlapped))
                },
            ) {
                OverlappedWait::Completed(0) => {
                    return Err(if offset == 0 {
                        AtomicWriteError::ZeroBytesDelivered(PipeError::BrokenPipe)
                    } else {
                        AtomicWriteError::PartiallyDelivered(PipeError::BrokenPipe)
                    });
                }
                OverlappedWait::Completed(n) => {
                    let n = n as usize;
                    if n > slice.len() {
                        return Err(AtomicWriteError::PartiallyDelivered(PipeError::Io(
                            format!("写入帧返回越界字节数 {n}"),
                        )));
                    }
                    offset += n;
                }
                OverlappedWait::TimedOut { transferred } => {
                    return Err(if offset == 0 && transferred == 0 {
                        AtomicWriteError::ZeroBytesDelivered(PipeError::TimedOut("写入帧"))
                    } else {
                        AtomicWriteError::PartiallyDelivered(PipeError::TimedOut("写入帧"))
                    });
                }
                OverlappedWait::Cancelled { transferred } => {
                    return Err(if offset == 0 && transferred == 0 {
                        AtomicWriteError::ZeroBytesDelivered(PipeError::Cancelled)
                    } else {
                        AtomicWriteError::PartiallyDelivered(PipeError::Cancelled)
                    });
                }
                OverlappedWait::Failed {
                    err,
                    transferred,
                    started_pending,
                } => {
                    let zero_confirmed = offset == 0
                        && transferred == 0
                        && (!started_pending || is_broken_pipe_error(&err));
                    let pe = classify_io_error("写入帧", err);
                    return Err(if zero_confirmed {
                        AtomicWriteError::ZeroBytesDelivered(pe)
                    } else {
                        AtomicWriteError::PartiallyDelivered(pe)
                    });
                }
            }
        }
        Ok(())
    }
}

impl Drop for LengthPrefixedPipe {
    fn drop(&mut self) {
        if self.is_server && !self.handle.0.is_invalid() {
            unsafe {
                let _ = DisconnectNamedPipe(self.handle.0);
            }
        }
    }
}

/// 持久化长度前缀管道客户端（连接一次可复用多次请求/响应，自动处理 `ERROR_PIPE_BUSY` 退避）。
pub struct PersistentPipeClient {
    pipe: LengthPrefixedPipe,
}

impl PersistentPipeClient {
    /// 连接到指定 BYTE 模式命名管道（`connect_timeout_ms` 内自动重试 `ERROR_PIPE_BUSY`）。
    pub fn connect(pipe_name: &str, connect_timeout_ms: u32) -> Result<Self, PipeError> {
        let wide = encode_wide(pipe_name);
        let deadline =
            Instant::now() + Duration::from_millis(u64::from(connect_timeout_ms.max(50)));
        loop {
            let opened = unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED as FILE_FLAGS_AND_ATTRIBUTES,
                    None,
                )
            };
            match opened {
                Ok(handle) => {
                    let pipe = LengthPrefixedPipe::new(
                        OwnedHandle(handle),
                        MAX_LENGTH_PREFIXED_FRAME_BYTES,
                        false,
                    )?;
                    return Ok(Self { pipe });
                }
                Err(err) if err.code() == ERROR_PIPE_BUSY.to_hresult() => {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(PipeError::TimedOut("等待管道空闲"));
                    }
                    let wait_ms = rem.as_millis().min(500) as u32;
                    unsafe {
                        let _ = WaitNamedPipeW(PCWSTR(wide.as_ptr()), wait_ms.max(1));
                    }
                }
                Err(err) if err.code() == ERROR_FILE_NOT_FOUND.to_hresult() => {
                    return Err(PipeError::NotFound);
                }
                Err(err) => return Err(PipeError::Io(format!("连接持久化管道失败：{err}"))),
            }
        }
    }

    /// 写入一帧请求载荷。
    pub fn write_frame(&self, payload: &[u8], timeout_ms: u32) -> Result<(), PipeError> {
        self.pipe.write_frame(payload, timeout_ms, &[])
    }

    /// 读取一帧响应载荷。
    pub fn read_frame(&self, timeout_ms: u32) -> Result<Vec<u8>, PipeError> {
        self.pipe.read_frame(timeout_ms, &[])
    }

    /// 在持久连接上执行一次「写请求帧 → 读响应帧」。
    pub fn round_trip(&self, request: &[u8], timeout_ms: u32) -> Result<Vec<u8>, PipeError> {
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        self.pipe.write_frame(request, timeout_ms, &[])?;
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(PipeError::TimedOut("读取响应"));
        }
        let rem_ms = rem.as_millis().min(u128::from(u32::MAX - 1)) as u32;
        self.pipe.read_frame(rem_ms.max(1), &[])
    }
}

/// 零阻塞快速探测命名管道服务端是否已存在（供热路径判定 `desktop-helper` 可用性）。
///
/// 使用 `WaitNamedPipeW(..., NMPWAIT_NOWAIT)`（0 ms 立即返回，避免传 0 触发 `NMPWAIT_USE_DEFAULT_WAIT`）：
/// - 有空闲监听实例时立即返回 `true`（约数十微秒，不占用连接实例）；
/// - 返回 `ERROR_SEM_TIMEOUT` 说明管道存在但瞬时满载，同样返回 `true`；
/// - 管道不存在（`ERROR_FILE_NOT_FOUND`）或无权访问（`ERROR_ACCESS_DENIED`）立即返回 `false`。
pub fn pipe_server_exists(pipe_name: &str) -> bool {
    let wide = encode_wide(pipe_name);
    if unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), NMPWAIT_NOWAIT) }.as_bool() {
        return true;
    }
    windows::core::Error::from_win32().code() == ERROR_SEM_TIMEOUT.to_hresult()
}
