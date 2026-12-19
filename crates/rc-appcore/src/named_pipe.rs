//! 命名管道（本机进程间通信）：零 UB Overlapped 骨架、并发长度前缀流与带超时的客户端。
//!
//! - [`PipeServer`] 与 [`round_trip`]：行分隔 JSON MESSAGE 模式管道（供 `rc-daemon` 控制面与
//!   `rc-host-agent` 状态面使用），全部 Overlapped I/O 均保证超时/停机前完成
//!   `CancelIoEx` + `GetOverlappedResult(..., true)`，消除 Stack UAF 与 `FILE_FLAG_OVERLAPPED` 同步调用 UB；
//! - [`ConcurrentPipeServer`]、[`LengthPrefixedPipe`] 与 [`PersistentPipeClient`]（见子模块）：
//!   BYTE 模式 + 4 字节小端长度前缀（上限 4 MiB）持久化双工流，供 `desktop-helper` 零粘包、
//!   零半包、可按每连接独立 [`OwnedEvent`] 即时撤单的高频采集与输入通道使用。

#![allow(unsafe_code)] // Win32 管道 FFI 边界

#[path = "named_pipe_message_pool.rs"]
mod message_pool;
#[path = "named_pipe_stream.rs"]
mod stream;

pub use message_pool::{
    ConcurrentMessagePipeServer, MessagePipeConnection, DEFAULT_MESSAGE_PIPE_INSTANCES,
    MAX_MESSAGE_FRAME_BYTES,
};
pub use stream::{
    pipe_server_exists, ConcurrentPipeServer, LengthPrefixedPipe, PersistentPipeClient,
    MAX_LENGTH_PREFIXED_FRAME_BYTES,
};

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING,
    ERROR_MORE_DATA, ERROR_NO_DATA, ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    ERROR_PIPE_NOT_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, WAIT_FAILED, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_FIRST_PIPE_INSTANCE,
    FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_NONE, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, SetNamedPipeHandleState,
    WaitNamedPipeW, PIPE_READMODE_MESSAGE, PIPE_TYPE_MESSAGE, PIPE_WAIT,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, ResetEvent, SetEvent, WaitForMultipleObjects,
    WaitForSingleObject,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

/// 等待客户端连入时检查停止标志的间隔（毫秒）。
const WAIT_POLL_MS: u32 = 200;
/// 服务端单帧读写超时（毫秒，避免恶意或卡死客户端永久占住 MESSAGE 模式服务端）。
const SERVER_IO_TIMEOUT_MS: u32 = 5_000;
/// 写完应答后等客户端关闭连接的最长时间（毫秒）。
const CLIENT_CLOSE_WAIT_MS: u32 = 3_000;
/// `wait_overlapped` 支持的最大额外取消事件数（`io_event` + 最多 7 个取消事件）。
const MAX_CANCEL_EVENTS: usize = 7;

/// 管道调用失败的种类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipeError {
    /// 管道不存在：对端进程没在运行。
    NotFound,
    /// 对端在限定时间内没有完成这一步。
    TimedOut(&'static str),
    /// 被调用方传入的停止/取消事件中断（零字节残留，安全撤单）。
    Cancelled,
    /// 对端已断开连接（`ERROR_BROKEN_PIPE` / `ERROR_NO_DATA` / `ERROR_PIPE_NOT_CONNECTED`）。
    BrokenPipe,
    /// 打开或读写出错。
    Io(String),
}

impl fmt::Display for PipeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PipeError::NotFound => write!(f, "对端进程未运行"),
            PipeError::TimedOut(what) => write!(f, "{what}超时"),
            PipeError::Cancelled => write!(f, "管道操作已取消"),
            PipeError::BrokenPipe => write!(f, "管道对端已断开"),
            PipeError::Io(message) => write!(f, "{message}"),
        }
    }
}

/// 原子写帧结果细分（供跨进程句柄移交 `RemoteHandleGuard` 精确判定是否允许回滚远端句柄）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtomicWriteError {
    /// 确定 0 字节写入管道（立即错误，或 `CancelIoEx` + `GetOverlappedResult` 确认为 `ERROR_OPERATION_ABORTED`）：
    /// 调用方可 100% 安全地通过 `DUPLICATE_CLOSE_SOURCE` 回收远端孤儿句柄。
    ZeroBytesDelivered(PipeError),
    /// 已有部分字节写入管道（或出现非 `ERROR_OPERATION_ABORTED` 的竞态错误）：
    /// 禁止盲目远程关闭对端句柄。
    PartiallyDelivered(PipeError),
}

impl AtomicWriteError {
    /// 取出底层 [`PipeError`]。
    pub fn into_pipe_error(self) -> PipeError {
        match self {
            AtomicWriteError::ZeroBytesDelivered(e) | AtomicWriteError::PartiallyDelivered(e) => e,
        }
    }
}

impl fmt::Display for AtomicWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AtomicWriteError::ZeroBytesDelivered(e) | AtomicWriteError::PartiallyDelivered(e) => {
                write!(f, "{e}")
            }
        }
    }
}

/// RAII Win32 手动重置事件对象守卫（线程安全，供跨线程即时唤醒与安全撤单使用）。
pub struct OwnedEvent(HANDLE);

// SAFETY: Win32 Event 内核对象支持在任意线程调用 SetEvent / ResetEvent / WaitForMultipleObjects。
unsafe impl Send for OwnedEvent {}
unsafe impl Sync for OwnedEvent {}

impl OwnedEvent {
    /// 创建一个匿名手动重置事件（初始无信号）。
    pub fn new_manual_reset() -> windows::core::Result<Self> {
        let handle = unsafe { CreateEventW(None, true, false, None)? };
        Ok(Self(handle))
    }

    /// 接管一个已创建的 Win32 Event 句柄（无效句柄返回 `None`）。
    pub fn from_raw(handle: HANDLE) -> Option<Self> {
        (!handle.is_invalid()).then_some(Self(handle))
    }

    /// 置为有信号态，立即唤醒所有等待该事件的线程。
    pub fn set(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }

    /// 重置为无信号态。
    pub fn reset(&self) {
        unsafe {
            let _ = ResetEvent(self.0);
        }
    }

    /// 非阻塞查询当前是否处于有信号态。
    pub fn is_signaled(&self) -> bool {
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
    }

    /// 底层原始句柄（仅用于 `WaitForMultipleObjects` 等只读等待，严禁外部 `CloseHandle`）。
    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// 由 SDDL 字符串构造的 RAII 安全描述符（供 [`ConcurrentPipeServer`] 跨多实例复用 DACL）。
pub struct PipeSecurity {
    sd: PSECURITY_DESCRIPTOR,
}

// SAFETY: `sd` 由 Win32 `LocalAlloc` 分配且只读使用，Drop 时由 `LocalFree` 唯一释放。
unsafe impl Send for PipeSecurity {}
unsafe impl Sync for PipeSecurity {}

impl PipeSecurity {
    /// 从 SDDL 字符串解析安全描述符（例如 `"D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)"`）。
    pub fn from_sddl(sddl: &str) -> windows::core::Result<Self> {
        let wide = encode_wide(sddl);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )?;
        }
        Ok(Self { sd })
    }

    /// 构造指向本描述符的 `SECURITY_ATTRIBUTES`（返回值生命周期不得超过 `&self`）。
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd.0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        if !self.sd.0.is_null() {
            unsafe {
                let _ = LocalFree(HLOCAL(self.sd.0));
            }
        }
    }
}

/// RAII 关闭内核句柄。
pub(crate) struct OwnedHandle(pub(crate) HANDLE);

// SAFETY: Win32 管道/文件句柄归单一所有者持有，允许在线程间移交所有权。
unsafe impl Send for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Overlapped 异步操作等待结果（完整保留已传输字节数与是否曾进入 pending 态，防止竞态误判）。
pub(crate) enum OverlappedWait {
    /// 操作已完成，并已传输 `transferred` 字节。
    Completed(u32),
    /// 超过 `timeout_ms` 且经 `CancelIoEx` + `GetOverlappedResult(..., true)` 确认以 `ERROR_OPERATION_ABORTED` 撤单；
    /// `transferred` 为撤单前实际落入/读出的字节数。
    TimedOut { transferred: u32 },
    /// 命中任一取消事件且确认以 `ERROR_OPERATION_ABORTED` 撤单（或发 I/O 前已取消）；
    /// `transferred` 为撤单前实际传输字节数。
    Cancelled { transferred: u32 },
    /// 底层 Win32 I/O 失败（携带已传输字节数以及错误是否发生在 `ERROR_IO_PENDING` 之后的异步阶段）。
    Failed {
        err: windows::core::Error,
        transferred: u32,
        started_pending: bool,
    },
}

/// 判定是否为对端断连类 Win32 错误码。
pub(crate) fn is_broken_pipe_error(err: &windows::core::Error) -> bool {
    let code = err.code();
    code == ERROR_BROKEN_PIPE.to_hresult()
        || code == ERROR_NO_DATA.to_hresult()
        || code == ERROR_PIPE_NOT_CONNECTED.to_hresult()
}

/// 将 Win32 错误码分类为 [`PipeError`]。
pub(crate) fn classify_io_error(what: &'static str, err: windows::core::Error) -> PipeError {
    if is_broken_pipe_error(&err) {
        PipeError::BrokenPipe
    } else {
        PipeError::Io(format!("{what}失败：{err}"))
    }
}

/// 检查取消事件列表中是否已有任一事件处于有信号态。
pub(crate) fn any_event_signaled(cancel_events: &[HANDLE]) -> bool {
    cancel_events
        .iter()
        .any(|&ev| !ev.is_invalid() && unsafe { WaitForSingleObject(ev, 0) == WAIT_OBJECT_0 })
}

/// 等待已返回 `ERROR_IO_PENDING` 的 Overlapped I/O 完成；若超时或命中取消事件，
/// 必须执行 `CancelIoEx(handle, Some(overlapped))` + `GetOverlappedResult(..., true)` 彻底收回内核引用，
/// 杜绝调用方栈上 `OVERLAPPED` 与缓冲区 UAF。
pub(crate) fn wait_pending_overlapped(
    handle: HANDLE,
    io_event: HANDLE,
    overlapped: &mut OVERLAPPED,
    cancel_events: &[HANDLE],
    timeout_ms: u32,
) -> OverlappedWait {
    wait_pending_overlapped_with_flag(
        handle,
        io_event,
        overlapped,
        cancel_events,
        None,
        timeout_ms,
    )
}

pub(crate) fn wait_pending_overlapped_with_flag(
    handle: HANDLE,
    io_event: HANDLE,
    overlapped: &mut OVERLAPPED,
    cancel_events: &[HANDLE],
    cancel_flag: Option<&AtomicBool>,
    timeout_ms: u32,
) -> OverlappedWait {
    let mut handles = [HANDLE::default(); 1 + MAX_CANCEL_EVENTS];
    handles[0] = io_event;
    let mut count = 1usize;
    for &ev in cancel_events.iter().take(MAX_CANCEL_EVENTS) {
        if !ev.is_invalid() {
            handles[count] = ev;
            count += 1;
        }
    }

    let (wait, cancelled_by_flag) = if let Some(flag) = cancel_flag {
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(u64::from(timeout_ms));
        loop {
            if flag.load(Ordering::Acquire) {
                break (WAIT_TIMEOUT, true);
            }
            let rem_ms = deadline
                .saturating_duration_since(std::time::Instant::now())
                .as_millis()
                .min(u128::from(u32::MAX - 1)) as u32;
            if rem_ms == 0 {
                break (WAIT_TIMEOUT, false);
            }
            let slice_ms = rem_ms.min(25);
            let w = unsafe { WaitForMultipleObjects(&handles[..count], false, slice_ms) };
            if w != WAIT_TIMEOUT {
                break (w, false);
            }
        }
    } else {
        (
            unsafe { WaitForMultipleObjects(&handles[..count], false, timeout_ms) },
            false,
        )
    };

    if wait == WAIT_OBJECT_0 {
        let mut transferred = 0u32;
        return match unsafe { GetOverlappedResult(handle, overlapped, &mut transferred, false) } {
            Ok(()) => OverlappedWait::Completed(transferred),
            Err(err) => OverlappedWait::Failed {
                err,
                transferred,
                started_pending: true,
            },
        };
    }

    // WAIT_FAILED 需先捕获 GetLastError()，避免后续 CancelIoEx / GetOverlappedResult 覆盖并误判为 Cancelled。
    let wait_failed_err = (wait == WAIT_FAILED).then(windows::core::Error::from_win32);

    // 超时、命中取消事件或 WaitForMultipleObjects 异常：必须撤单并同步等内核释放 OVERLAPPED 与数据缓冲。
    let mut transferred = 0u32;
    let final_res = unsafe {
        let _ = CancelIoEx(handle, Some(overlapped));
        GetOverlappedResult(handle, overlapped, &mut transferred, true)
    };
    match final_res {
        // 竞态完成：I/O 在撤单前已经真正落地，如实汇报 Completed，绝不误判为未送达！
        Ok(()) => OverlappedWait::Completed(transferred),
        Err(err) if err.code() == ERROR_OPERATION_ABORTED.to_hresult() => {
            if let Some(wait_err) = wait_failed_err {
                OverlappedWait::Failed {
                    err: wait_err,
                    transferred,
                    started_pending: true,
                }
            } else if cancelled_by_flag {
                OverlappedWait::Cancelled { transferred }
            } else if wait == WAIT_TIMEOUT {
                OverlappedWait::TimedOut { transferred }
            } else {
                OverlappedWait::Cancelled { transferred }
            }
        }
        Err(err) => OverlappedWait::Failed {
            err,
            transferred,
            started_pending: true,
        },
    }
}

/// 在 `FILE_FLAG_OVERLAPPED` 句柄上执行一次完整的异步 I/O（带事件重置、同步/异步双路径、安全撤单）。
pub(crate) fn run_overlapped_io(
    handle: HANDLE,
    io_event: HANDLE,
    cancel_events: &[HANDLE],
    timeout_ms: u32,
    io: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
) -> OverlappedWait {
    run_overlapped_io_with_flag(handle, io_event, cancel_events, None, timeout_ms, io)
}

pub(crate) fn run_overlapped_io_with_flag(
    handle: HANDLE,
    io_event: HANDLE,
    cancel_events: &[HANDLE],
    cancel_flag: Option<&AtomicBool>,
    timeout_ms: u32,
    io: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
) -> OverlappedWait {
    if any_event_signaled(cancel_events) || cancel_flag.is_some_and(|f| f.load(Ordering::Acquire)) {
        return OverlappedWait::Cancelled { transferred: 0 };
    }
    unsafe {
        let _ = ResetEvent(io_event);
    }
    let mut overlapped = OVERLAPPED {
        hEvent: io_event,
        ..Default::default()
    };
    match io(&mut overlapped) {
        Ok(()) => {
            let mut transferred = 0u32;
            match unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, false) } {
                Ok(()) => OverlappedWait::Completed(transferred),
                Err(err) => OverlappedWait::Failed {
                    err,
                    transferred,
                    started_pending: false,
                },
            }
        }
        Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
            wait_pending_overlapped_with_flag(
                handle,
                io_event,
                &mut overlapped,
                cancel_events,
                cancel_flag,
                timeout_ms,
            )
        }
        Err(err) if err.code() == ERROR_MORE_DATA.to_hresult() => {
            let mut transferred = 0u32;
            let _ = unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, false) };
            OverlappedWait::Failed {
                err,
                transferred,
                started_pending: false,
            }
        }
        Err(err) => OverlappedWait::Failed {
            err,
            transferred: 0,
            started_pending: false,
        },
    }
}

/// 服务端管道实例（MESSAGE 模式，单线程顺序处理行分隔 JSON 请求；独占所有权，`Send` 且 `!Sync`）。
pub struct PipeServer {
    handle: OwnedHandle,
    connect_event: OwnedEvent,
    io_event: OwnedEvent,
    max_frame_bytes: usize,
}

impl PipeServer {
    /// 创建监听管道实例（最多 4 个实例；缓冲区 = `max_frame_bytes`）。
    ///
    /// 带首个实例标志：同名管道已存在时直接失败——服务端不加入别人抢先创建的
    /// 同名管道，免得被冒充。`security` 为 `None` 时用进程默认 DACL。
    pub fn create(
        name: &str,
        max_frame_bytes: usize,
        security: Option<*const SECURITY_ATTRIBUTES>,
    ) -> windows::core::Result<Self> {
        let name = encode_wide(name);
        let connect_event = OwnedEvent::new_manual_reset()?;
        let io_event = OwnedEvent::new_manual_reset()?;
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT,
                4,
                max_frame_bytes as u32,
                max_frame_bytes as u32,
                0,
                security,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(windows::core::Error::from_win32());
        }
        Ok(Self {
            handle: OwnedHandle(handle),
            connect_event,
            io_event,
            max_frame_bytes,
        })
    }

    /// 底层句柄（供调用方校验对端进程身份）。
    pub fn raw_handle(&self) -> HANDLE {
        self.handle.0
    }

    /// 等一个客户端连入；停止标志置位或管道出错时返回 `false`（严格取消未决 Overlapped I/O）。
    pub fn wait_client(&self, stop: &AtomicBool) -> bool {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        self.connect_event.reset();
        let mut overlapped = OVERLAPPED {
            hEvent: self.connect_event.raw(),
            ..Default::default()
        };
        let connected = unsafe { ConnectNamedPipe(self.handle.0, Some(&mut overlapped)) };
        let pending = match connected {
            Ok(()) => false,
            // ERROR_IO_PENDING(997) = 连入中；ERROR_PIPE_CONNECTED(536) = 先于调用已连入
            Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => true,
            Err(err) if err.code() == ERROR_PIPE_CONNECTED.to_hresult() => false,
            Err(_) => return false,
        };
        if pending {
            loop {
                if stop.load(Ordering::SeqCst) {
                    let mut transferred = 0u32;
                    let completed = unsafe {
                        let _ = CancelIoEx(self.handle.0, Some(&overlapped));
                        GetOverlappedResult(self.handle.0, &overlapped, &mut transferred, true)
                    };
                    if completed.is_ok() {
                        unsafe {
                            let _ = DisconnectNamedPipe(self.handle.0);
                        }
                    }
                    return false;
                }
                match unsafe { WaitForSingleObject(self.connect_event.raw(), WAIT_POLL_MS) } {
                    WAIT_OBJECT_0 => break,
                    WAIT_TIMEOUT => continue,
                    _ => {
                        let mut transferred = 0u32;
                        unsafe {
                            let _ = CancelIoEx(self.handle.0, Some(&overlapped));
                            let _ = GetOverlappedResult(
                                self.handle.0,
                                &overlapped,
                                &mut transferred,
                                true,
                            );
                        }
                        return false;
                    }
                }
            }
            let mut transferred = 0u32;
            if unsafe { GetOverlappedResult(self.handle.0, &overlapped, &mut transferred, false) }
                .is_err()
            {
                return false;
            }
        }
        true
    }

    /// 读一帧请求（Overlapped MESSAGE 模式，支持 `ERROR_MORE_DATA` 续读）。
    pub fn read_frame(&self) -> windows::core::Result<String> {
        message_pool::read_message_frame(
            self.handle.0,
            self.io_event.raw(),
            &[],
            self.max_frame_bytes,
            SERVER_IO_TIMEOUT_MS,
        )
        .map_err(|_| windows::core::Error::from_hresult(ERROR_OPERATION_ABORTED.to_hresult()))
    }

    /// 写一帧响应（追加 `\n` 结尾，Overlapped 模式带超时）。
    pub fn write_frame(&self, frame: &str) -> windows::core::Result<()> {
        let mut data = frame.as_bytes().to_vec();
        data.push(b'\n');
        match run_overlapped_io(
            self.handle.0,
            self.io_event.raw(),
            &[],
            SERVER_IO_TIMEOUT_MS,
            |overlapped| unsafe { WriteFile(self.handle.0, Some(&data), None, Some(overlapped)) },
        ) {
            OverlappedWait::Completed(_) => Ok(()),
            OverlappedWait::TimedOut { .. } | OverlappedWait::Cancelled { .. } => Err(
                windows::core::Error::from_hresult(ERROR_OPERATION_ABORTED.to_hresult()),
            ),
            OverlappedWait::Failed { err, .. } => Err(err),
        }
    }

    /// 结束本轮会话，准备接受下一个客户端。
    ///
    /// 断开前先等客户端自己关闭连接（最多 [`CLIENT_CLOSE_WAIT_MS`]）：管道断开时
    /// 客户端还没读走的数据会被系统直接丢弃——应答刚写完就断开的话，读得慢
    /// 一点的客户端会读到空。
    pub fn finish_session(&self) {
        self.wait_client_closed();
        unsafe {
            let _ = DisconnectNamedPipe(self.handle.0);
        }
    }

    /// 等客户端关闭连接（或超时）。对端关闭后，挂在管道上的读会以失败结束。
    fn wait_client_closed(&self) {
        let mut scratch = [0u8; 256];
        let _ = run_overlapped_io(
            self.handle.0,
            self.io_event.raw(),
            &[],
            CLIENT_CLOSE_WAIT_MS,
            |overlapped| unsafe {
                ReadFile(self.handle.0, Some(&mut scratch), None, Some(overlapped))
            },
        );
    }
}

/// UTF-16 编码（含 NUL 终止）。
pub fn encode_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 当前进程所在的 Windows 会话号（取不到时按 0 处理）。
///
/// 快速用户切换时每个会话各有自己的后台进程，管道名带上会话号就不会串。
pub fn current_session_id() -> u32 {
    let mut session = 0u32;
    unsafe {
        let _ = ProcessIdToSessionId(GetCurrentProcessId(), &mut session);
    }
    session
}

/// 客户端：打开管道 → 写一帧 → 读一帧 → 关闭（每一步 ≤ `timeout_ms` 毫秒，支持 `ERROR_MORE_DATA` 续读）。
pub fn round_trip(
    pipe: &str,
    frame: &str,
    max_frame_bytes: usize,
    timeout_ms: u32,
) -> Result<String, PipeError> {
    round_trip_with_options(pipe, frame, max_frame_bytes, timeout_ms, false, None)
}

/// 客户端增强调用：支持显式 `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`（防 `SYSTEM` 连用户态管道遭
/// Named Pipe Impersonation LPE）及写帧前对端服务端身份校验回调（如 `GetNamedPipeServerProcessId`）。
pub fn round_trip_with_options(
    pipe: &str,
    frame: &str,
    max_frame_bytes: usize,
    timeout_ms: u32,
    sqos_identification: bool,
    verify_server: Option<&dyn Fn(HANDLE) -> bool>,
) -> Result<String, PipeError> {
    round_trip_with_options_cancellable(
        pipe,
        frame,
        max_frame_bytes,
        timeout_ms,
        sqos_identification,
        verify_server,
        &[],
    )
}

/// 可按 [`AtomicBool`] 取消（25ms 切片、零额外线程、`CancelIoEx` 同步撤单）的客户端命名管道调用。
pub fn round_trip_cancellable_flag(
    pipe: &str,
    frame: &str,
    max_frame_bytes: usize,
    timeout_ms: u32,
    cancel: &AtomicBool,
) -> Result<String, PipeError> {
    round_trip_inner(
        pipe,
        frame,
        max_frame_bytes,
        timeout_ms,
        false,
        None,
        &[],
        Some(cancel),
    )
}

/// 可取消、受单一总截止时间约束的客户端增强调用（防占槽 tarpit DoS 与停服阻塞）。
///
/// 整段「连接（含 `ERROR_PIPE_BUSY` `<= 100ms` 切片重试）+ 写请求 + 读响应」共享同一个 `deadline`，
/// 且每次切片与 Overlapped I/O 均检查 `cancel_events`。
pub fn round_trip_with_options_cancellable(
    pipe: &str,
    frame: &str,
    max_frame_bytes: usize,
    timeout_ms: u32,
    sqos_identification: bool,
    verify_server: Option<&dyn Fn(HANDLE) -> bool>,
    cancel_events: &[HANDLE],
) -> Result<String, PipeError> {
    round_trip_inner(
        pipe,
        frame,
        max_frame_bytes,
        timeout_ms,
        sqos_identification,
        verify_server,
        cancel_events,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn round_trip_inner(
    pipe: &str,
    frame: &str,
    max_frame_bytes: usize,
    timeout_ms: u32,
    sqos_identification: bool,
    verify_server: Option<&dyn Fn(HANDLE) -> bool>,
    cancel_events: &[HANDLE],
    cancel_flag: Option<&AtomicBool>,
) -> Result<String, PipeError> {
    let is_cancelled = || {
        any_event_signaled(cancel_events) || cancel_flag.is_some_and(|f| f.load(Ordering::Acquire))
    };
    if is_cancelled() {
        return Err(PipeError::Cancelled);
    }
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_millis(u64::from(timeout_ms));
    let remaining_ms = |dl: std::time::Instant| -> u32 {
        dl.saturating_duration_since(std::time::Instant::now())
            .as_millis()
            .min(u128::from(u32::MAX - 1)) as u32
    };
    let name = encode_wide(pipe);
    let mut flags = FILE_FLAG_OVERLAPPED;
    if sqos_identification {
        flags |= SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION;
    }
    let handle = loop {
        if is_cancelled() {
            return Err(PipeError::Cancelled);
        }
        let opened = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                flags as FILE_FLAGS_AND_ATTRIBUTES,
                None,
            )
        };
        match opened {
            Ok(handle) => break handle,
            Err(err) if err.code() == ERROR_PIPE_BUSY.to_hresult() => {
                let rem = remaining_ms(deadline);
                if rem == 0 {
                    return Err(PipeError::TimedOut("连接管道"));
                }
                let slice = rem.min(if cancel_flag.is_some() { 25 } else { 100 });
                unsafe {
                    let _ = WaitNamedPipeW(PCWSTR(name.as_ptr()), slice);
                }
            }
            Err(err) if err.code() == ERROR_FILE_NOT_FOUND.to_hresult() => {
                return Err(PipeError::NotFound);
            }
            Err(err) => return Err(PipeError::Io(format!("连接管道失败：{err}"))),
        }
    };
    let handle = OwnedHandle(handle);
    if is_cancelled() {
        return Err(PipeError::Cancelled);
    }
    if let Some(check) = verify_server {
        if !check(handle.0) {
            return Err(PipeError::Io(
                "管道服务端身份校验未通过，已拒绝写入".to_string(),
            ));
        }
    }
    // Windows CreateFileW 打开 MESSAGE 模式管道时客户端句柄默认处于 PIPE_READMODE_BYTE；
    // 必须显式切换为 PIPE_READMODE_MESSAGE，否则超过 64 KiB 缓冲的响应不会返回 ERROR_MORE_DATA (234)，
    // 导致 read_message_frame 在第一块 64 KiB 处静默截断。
    let read_mode = PIPE_READMODE_MESSAGE;
    unsafe { SetNamedPipeHandleState(handle.0, Some(&read_mode), None, None) }
        .map_err(|err| PipeError::Io(format!("切换管道 MESSAGE 读模式失败：{err}")))?;
    let event = OwnedEvent::new_manual_reset()
        .map_err(|err| PipeError::Io(format!("创建事件失败：{err}")))?;

    let write_rem = remaining_ms(deadline);
    if write_rem == 0 {
        return Err(PipeError::TimedOut("发送请求"));
    }
    let mut data = frame.as_bytes().to_vec();
    data.push(b'\n');
    match run_overlapped_io_with_flag(
        handle.0,
        event.raw(),
        cancel_events,
        cancel_flag,
        write_rem,
        |overlapped| unsafe { WriteFile(handle.0, Some(&data), None, Some(overlapped)) },
    ) {
        OverlappedWait::Completed(_) => {}
        OverlappedWait::TimedOut { .. } => return Err(PipeError::TimedOut("发送请求")),
        OverlappedWait::Cancelled { .. } => return Err(PipeError::Cancelled),
        OverlappedWait::Failed { err, .. } => return Err(classify_io_error("发送请求", err)),
    }

    let read_rem = remaining_ms(deadline);
    if read_rem == 0 {
        return Err(PipeError::TimedOut("读取消息帧"));
    }
    message_pool::read_message_frame_with_flag(
        handle.0,
        event.raw(),
        cancel_events,
        cancel_flag,
        max_frame_bytes,
        read_rem,
    )
}

#[cfg(test)]
#[path = "named_pipe_tests.rs"]
mod extra_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_strings_are_nul_terminated() {
        assert_eq!(encode_wide("ab"), vec![97, 98, 0]);
        assert_eq!(encode_wide("").len(), 1);
    }

    #[test]
    fn wait_client_honors_an_already_set_stop_flag() {
        // 停止标志已置位：立即返回，不等待任何客户端（也不会挂住测试）
        let name = format!(r"\\.\pipe\rabbitcontrol-test-{}", std::process::id());
        let server = PipeServer::create(&name, 4096, None).expect("创建管道实例");
        let stop = AtomicBool::new(true);
        let started = std::time::Instant::now();
        assert!(!server.wait_client(&stop));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn a_taken_pipe_name_is_not_joined() {
        // 同名管道已经存在：带「首个实例」标志的创建必须失败，而不是加入它
        let name = format!(r"\\.\pipe\rabbitcontrol-test-first-{}", std::process::id());
        let first = PipeServer::create(&name, 4096, None).expect("首个实例");
        let second = PipeServer::create(&name, 4096, None);
        assert!(second.is_err(), "同名管道已存在时不应创建成功");
        drop(first);
        // 原实例释放后可以重新创建
        PipeServer::create(&name, 4096, None).expect("释放后重新创建");
    }

    #[test]
    fn error_texts_are_user_facing() {
        assert_eq!(PipeError::NotFound.to_string(), "对端进程未运行");
        assert_eq!(PipeError::TimedOut("读取响应").to_string(), "读取响应超时");
        assert_eq!(PipeError::Io("x".to_string()).to_string(), "x");
    }
}
