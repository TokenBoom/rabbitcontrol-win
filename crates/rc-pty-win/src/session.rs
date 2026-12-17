//! Windows ConPTY 伪终端会话实现（[`WinConPtySession`]）。
//!
//! 并发与生命周期不变量：
//! - 所有 Win32 句柄均由 RAII [`OwnedHandle`] 或线程独占所有，绝不跨线程并发关闭同一句柄；
//! - `write_input` / `try_flush_count` / `try_read_output_up_to` / `try_wait` 全程非阻塞，
//!   绝不拖慢宿主 `host_bridge` 的视频采集/编码/输入热路径；
//! - `Drop` 严格遵循「标记丢弃读缓冲 → 通知写线程停机 → 无条件终止 `ChildJobGuard` 进程树
//!   → 先 `ClosePseudoConsole` 关闭双端管道 → 再有界等待并回收写/读线程」顺序，
//!   彻底消除 `ClosePseudoConsole` 管道满死锁与 `CancelSynchronousIo` TOCTOU 死锁，
//!   保证 8 路并发会话在 `WM_ENDSESSION` / `HostHandle::stop`（3s）预算内平稳退场。

#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rc_tools::{PtySession, PtyWriteError, PTY_OUTPUT_BUFFER_CAP, PTY_PENDING_WRITE_CAP};
use rc_win32core::job::ChildJobGuard;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows::Win32::System::Console::{COORD, HPCON};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, ResumeThread, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
};
use windows::Win32::System::IO::CancelSynchronousIo;

use crate::conpty_api::ConPtyApi;
use crate::shell::{build_unicode_env_block, encode_path_wide, resolve_initial_cwd, resolve_shell};

/// 单次 `WriteFile` 最大分块（4 KiB），确保大段粘贴时每块前均可响应停机信号。
const WRITER_CHUNK_CAP: usize = 4096;
/// 待写队列排空后触发堆容量回收的阈值（64 KiB），对齐 `pty_unix.rs`。
const PENDING_WRITE_SHRINK_THRESHOLD: usize = 64 * 1024;
/// `Drop` 等待子进程退出的短暂有界窗口（毫秒）。
const DROP_PROCESS_WAIT_MS: u32 = 50;
/// `Drop` 回收单个 I/O 线程的硬超时上限（毫秒），保证 8 路并发仍处于 3s 停机预算内。
const DROP_THREAD_JOIN_CAP: Duration = Duration::from_millis(150);
/// `Drop` 等待线程退出时的单次轮询切片（毫秒）。
const DROP_THREAD_WAIT_SLICE: Duration = Duration::from_millis(10);

/// 独占所有权的 Win32 内核句柄 RAII 包装。
struct OwnedHandle(HANDLE);

// SAFETY: Win32 管道、进程与线程内核句柄均不绑定创建线程，可安全跨线程转移并在目标线程独占关闭。
unsafe impl Send for OwnedHandle {}

impl OwnedHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` 由本 `OwnedHandle` 独占所有，析构时仅关闭一次。
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = HANDLE::default();
        }
    }
}

/// 指针自然对齐的 `PROC_THREAD_ATTRIBUTE_LIST` RAII 包装。
struct ProcThreadAttrList {
    _storage: Vec<usize>,
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl ProcThreadAttrList {
    fn with_pseudoconsole(hpc: HPCON) -> Result<Self, String> {
        let mut bytes_needed = 0usize;
        // SAFETY: 首次传入空属性列表仅查询所需字节大小（Win32 预期返回 `ERROR_INSUFFICIENT_BUFFER`）。
        let _ = unsafe {
            InitializeProcThreadAttributeList(
                LPPROC_THREAD_ATTRIBUTE_LIST::default(),
                1,
                0,
                &mut bytes_needed,
            )
        };
        if bytes_needed == 0 {
            return Err("InitializeProcThreadAttributeList 返回所需缓冲区大小为 0".to_string());
        }

        let words = bytes_needed.div_ceil(std::mem::size_of::<usize>());
        let mut storage = vec![0usize; words];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast::<c_void>());

        // SAFETY: `storage` 按 `usize` 对齐且长度 `>= bytes_needed`，在返回前不会重新分配或移动。
        unsafe { InitializeProcThreadAttributeList(list, 1, 0, &mut bytes_needed) }
            .map_err(|e| format!("InitializeProcThreadAttributeList 失败：{e}"))?;

        let guard = Self {
            _storage: storage,
            list,
        };

        // SAFETY: `guard.list` 已初始化成功；Win32 规定 `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`
        // 必须按 `HPCON` 句柄值本身（非二级指针）传入 `lpValue`，`cbSize = size_of::<HPCON>()`。
        unsafe {
            UpdateProcThreadAttribute(
                guard.list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                Some(hpc.0 as *const c_void),
                std::mem::size_of::<HPCON>(),
                None,
                None,
            )
        }
        .map_err(|e| format!("UpdateProcThreadAttribute(PSEUDOCONSOLE) 失败：{e}"))?;

        Ok(guard)
    }

    fn as_raw(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.list
    }
}

impl Drop for ProcThreadAttrList {
    fn drop(&mut self) {
        if !self.list.0.is_null() {
            // SAFETY: `self.list` 已由 `InitializeProcThreadAttributeList` 成功初始化，且底层 `_storage` 仍存活。
            unsafe {
                DeleteProcThreadAttributeList(self.list);
            }
            self.list = LPPROC_THREAD_ATTRIBUTE_LIST::default();
        }
    }
}

struct WriteQueueState {
    pending: VecDeque<u8>,
    in_flight_bytes: usize,
    written_since_poll: usize,
    fatal_error: Option<String>,
    stop: bool,
}

impl WriteQueueState {
    fn new() -> Self {
        Self {
            pending: VecDeque::new(),
            in_flight_bytes: 0,
            written_since_poll: 0,
            fatal_error: None,
            stop: false,
        }
    }

    fn clear_and_shrink(&mut self) {
        self.pending.clear();
        self.pending.shrink_to(0);
        self.in_flight_bytes = 0;
    }
}

struct ThreadDoneSignal {
    done: Mutex<bool>,
    cv: Condvar,
}

impl ThreadDoneSignal {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            done: Mutex::new(false),
            cv: Condvar::new(),
        })
    }

    fn mark_done(&self) {
        let mut g = self.done.lock().unwrap_or_else(|e| e.into_inner());
        *g = true;
        self.cv.notify_all();
    }

    fn wait_bounded_with_cancel(&self, handle: JoinHandle<()>, cap: Duration) {
        let raw_thread = HANDLE(handle.as_raw_handle());
        let deadline = Instant::now() + cap;
        let finished = loop {
            let guard = self.done.lock().unwrap_or_else(|e| e.into_inner());
            if *guard {
                break true;
            }
            let now = Instant::now();
            if now >= deadline {
                break false;
            }
            let slice = DROP_THREAD_WAIT_SLICE.min(deadline.saturating_duration_since(now));
            let (guard, _) = self
                .cv
                .wait_timeout(guard, slice)
                .unwrap_or_else(|e| e.into_inner());
            if *guard {
                break true;
            }
            drop(guard);
            // SAFETY: `handle` 尚未被消费或释放，其底层 OS 线程句柄在此期间保持有效；
            // 若目标线程未处于同步 I/O，Win32 返回 `ERROR_NOT_FOUND`，安全忽略。
            unsafe {
                let _ = CancelSynchronousIo(raw_thread);
            }
        };

        if finished {
            let _ = handle.join();
        } else {
            tracing::warn!(
                timeout_ms = cap.as_millis() as u64,
                "ConPTY I/O 线程在有界停机窗口内未退出，已安全分离（管道句柄仍由线程独占释放）"
            );
            drop(handle);
        }
    }
}

struct WriterExitGuard {
    state: Arc<(Mutex<WriteQueueState>, Condvar)>,
    done: Arc<ThreadDoneSignal>,
}

impl Drop for WriterExitGuard {
    fn drop(&mut self) {
        let mut st = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        st.clear_and_shrink();
        if !st.stop && st.fatal_error.is_none() {
            st.fatal_error = Some("ConPTY 写线程已退出".to_string());
        }
        drop(st);
        self.done.mark_done();
    }
}

struct ReaderExitGuard {
    reader_eof: Arc<AtomicBool>,
    done: Arc<ThreadDoneSignal>,
}

impl Drop for ReaderExitGuard {
    fn drop(&mut self) {
        self.reader_eof.store(true, Ordering::Release);
        self.done.mark_done();
    }
}

/// 单个 Windows ConPTY 伪终端子进程会话。
pub(crate) struct WinConPtySession {
    api: ConPtyApi,
    hpc: HPCON,
    process: OwnedHandle,
    job: Option<ChildJobGuard>,
    exited: bool,
    exit_code: Option<i32>,
    title: String,
    cwd: String,
    write_state: Arc<(Mutex<WriteQueueState>, Condvar)>,
    writer_stop: Arc<AtomicBool>,
    writer_done: Arc<ThreadDoneSignal>,
    writer_thread: Option<JoinHandle<()>>,
    output_buf: Arc<Mutex<VecDeque<u8>>>,
    discard_output: Arc<AtomicBool>,
    reader_eof: Arc<AtomicBool>,
    reader_done: Arc<ThreadDoneSignal>,
    reader_thread: Option<JoinHandle<()>>,
}

impl WinConPtySession {
    /// 启动新的 Windows ConPTY 交互式 Shell 会话。
    pub(crate) fn spawn(cols: u16, rows: u16) -> Result<Self, String> {
        let api = ConPtyApi::load()?;
        let shell = resolve_shell()?;
        let cwd_path = resolve_initial_cwd();
        let cwd = cwd_path.to_string_lossy().into_owned();

        let size = clamp_coord(cols, rows);

        // 1. 创建两条非继承匿名管道（bInheritHandle = FALSE）：
        //    - 输入管：parent 持有 pty_in_write，ConPTY 接收 pty_in_read
        //    - 输出管：parent 持有 pty_out_read，ConPTY 接收 pty_out_write
        let (pty_in_read, pty_in_write) = create_non_inheritable_pipe()?;
        let (pty_out_read, pty_out_write) = create_non_inheritable_pipe()?;

        // 2. 创建伪终端（dwFlags = 0：禁用 PSEUDOCONSOLE_INHERIT_CURSOR，防止后台建壳阻塞等 ESC[6n]）。
        let hpc = api.create(size, pty_in_read.raw(), pty_out_write.raw(), 0)?;

        // 立即关闭父进程持有的 ConPTY 侧管道端；若遗漏关闭 pty_out_write，读线程将永不收到 EOF。
        drop(pty_in_read);
        drop(pty_out_write);

        // 3. 构造 PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE 与挂起态子进程。
        let spawn_result = (|| -> Result<(OwnedHandle, Option<ChildJobGuard>), String> {
            let attr_list = ProcThreadAttrList::with_pseudoconsole(hpc)?;
            let si_ex = STARTUPINFOEXW {
                StartupInfo: STARTUPINFOW {
                    cb: std::mem::size_of::<STARTUPINFOEXW>() as u32,
                    // 关键：显式置位 `STARTF_USESTDHANDLES` 并将三路标准句柄清零（NULL），
                    // 彻底斩断父进程（如守护服务/日志重定向/CI runner）重定向 stdio 句柄的隐式继承，
                    // 强制子进程 stdin/stdout/stderr 100% 绑定至 ConPTY 伪终端通道。
                    dwFlags: STARTF_USESTDHANDLES,
                    hStdInput: HANDLE::default(),
                    hStdOutput: HANDLE::default(),
                    hStdError: HANDLE::default(),
                    ..Default::default()
                },
                lpAttributeList: attr_list.as_raw(),
            };

            let app_wide = encode_path_wide(&shell.exe_path);
            let mut cmd_wide = shell.build_command_line_wide();
            let cwd_wide = encode_path_wide(&cwd_path);
            let env_block = build_unicode_env_block();
            let mut pi = PROCESS_INFORMATION::default();

            // SAFETY:
            // - `app_wide` / `cwd_wide` 为 NUL 结尾 UTF-16；`cmd_wide` 为可变 NUL 结尾 UTF-16；
            // - `env_block` 为双 NUL 结尾排序去重 UTF-16 环境块（配 `CREATE_UNICODE_ENVIRONMENT`）；
            // - `si_ex` 的 `StartupInfo.cb == size_of::<STARTUPINFOEXW>()`，且以整个 `STARTUPINFOEXW` 指针转换传入；
            // - `bInheritHandles = false` + `STARTF_USESTDHANDLES`（三路句柄置 NULL）杜绝父进程句柄与重定向 stdio 泄漏；不传 `CREATE_NO_WINDOW`。
            unsafe {
                CreateProcessW(
                    PCWSTR(app_wide.as_ptr()),
                    PWSTR(cmd_wide.as_mut_ptr()),
                    None,
                    None,
                    false,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
                    Some(env_block.as_ptr().cast::<c_void>()),
                    PCWSTR(cwd_wide.as_ptr()),
                    std::ptr::from_ref(&si_ex).cast::<STARTUPINFOW>(),
                    &mut pi,
                )
            }
            .map_err(|e| format!("启动 Windows 终端 '{}' 失败：{e}", shell.title))?;

            let proc_handle = OwnedHandle(pi.hProcess);
            let thread_handle = OwnedHandle(pi.hThread);

            // 挂起状态下即刻纳入 `KILL_ON_JOB_CLOSE` Job Object，保证进程树可完整回收。
            let job = ChildJobGuard::attach_raw(proc_handle.raw());

            // SAFETY: `thread_handle` 来自刚刚成功创建的子进程主线程，尚未恢复。
            let prev_suspend = unsafe { ResumeThread(thread_handle.raw()) };
            if prev_suspend == u32::MAX {
                if let Some(ref j) = job {
                    j.terminate(1);
                } else {
                    // SAFETY: 启动恢复失败，立即终止挂起子进程。
                    unsafe {
                        let _ = TerminateProcess(proc_handle.raw(), 1);
                    }
                }
                return Err(format!("恢复 Windows 终端 '{}' 主线程失败", shell.title));
            }
            drop(thread_handle);
            Ok((proc_handle, job))
        })();

        let (process, job) = match spawn_result {
            Ok(pair) => pair,
            Err(err) => {
                // 尚未启动读线程前清理：先关闭管道端（防止 conhost.exe 阻塞写输出管），再关闭 HPCON。
                drop(pty_out_read);
                drop(pty_in_write);
                api.close(hpc);
                return Err(err);
            }
        };

        // 4. 启动独立后台读线程与写线程（各自独占其管道句柄）。
        let output_buf = Arc::new(Mutex::new(VecDeque::with_capacity(4096)));
        let discard_output = Arc::new(AtomicBool::new(false));
        let reader_eof = Arc::new(AtomicBool::new(false));
        let reader_done = ThreadDoneSignal::new();

        let reader_thread = match thread::Builder::new()
            .name("rc-conpty-reader".to_string())
            .spawn({
                let output_buf = Arc::clone(&output_buf);
                let discard_output = Arc::clone(&discard_output);
                let reader_eof = Arc::clone(&reader_eof);
                let reader_done = Arc::clone(&reader_done);
                move || {
                    conpty_reader_loop(
                        pty_out_read,
                        output_buf,
                        discard_output,
                        reader_eof,
                        reader_done,
                    );
                }
            }) {
            Ok(th) => th,
            Err(e) => {
                if let Some(ref j) = job {
                    j.terminate(1);
                } else {
                    // SAFETY: 读线程创建失败，立即终止子进程。
                    unsafe {
                        let _ = TerminateProcess(process.raw(), 1);
                    }
                }
                drop(pty_in_write);
                api.close(hpc);
                return Err(format!("启动 ConPTY 读取线程失败：{e}"));
            }
        };

        let write_state = Arc::new((Mutex::new(WriteQueueState::new()), Condvar::new()));
        let writer_stop = Arc::new(AtomicBool::new(false));
        let writer_done = ThreadDoneSignal::new();
        let writer_thread = match thread::Builder::new()
            .name("rc-conpty-writer".to_string())
            .spawn({
                let write_state = Arc::clone(&write_state);
                let writer_stop = Arc::clone(&writer_stop);
                let writer_done = Arc::clone(&writer_done);
                move || {
                    conpty_writer_loop(pty_in_write, write_state, writer_stop, writer_done);
                }
            }) {
            Ok(th) => th,
            Err(e) => {
                discard_output.store(true, Ordering::Release);
                if let Some(ref j) = job {
                    j.terminate(1);
                } else {
                    // SAFETY: 写线程创建失败，立即终止子进程。
                    unsafe {
                        let _ = TerminateProcess(process.raw(), 1);
                    }
                }
                api.close(hpc);
                reader_done.wait_bounded_with_cancel(reader_thread, DROP_THREAD_JOIN_CAP);
                return Err(format!("启动 ConPTY 写入线程失败：{e}"));
            }
        };

        Ok(Self {
            api,
            hpc,
            process,
            job,
            exited: false,
            exit_code: None,
            title: shell.title,
            cwd,
            write_state,
            writer_stop,
            writer_done,
            writer_thread: Some(writer_thread),
            output_buf,
            discard_output,
            reader_eof,
            reader_done,
            reader_thread: Some(reader_thread),
        })
    }
}

impl PtySession for WinConPtySession {
    fn title(&self) -> &str {
        &self.title
    }

    fn cwd(&self) -> &str {
        &self.cwd
    }

    fn pending_write_len(&self) -> usize {
        let st = self.write_state.0.lock().unwrap_or_else(|e| e.into_inner());
        st.pending.len().saturating_add(st.in_flight_bytes)
    }

    fn has_exited(&self) -> bool {
        self.exited
    }

    fn try_flush_count(&mut self) -> Result<usize, String> {
        let mut st = self.write_state.0.lock().unwrap_or_else(|e| e.into_inner());
        let written = st.written_since_poll;
        st.written_since_poll = 0;
        if written > 0 {
            return Ok(written);
        }
        if let Some(ref err) = st.fatal_error {
            return Err(err.clone());
        }
        Ok(0)
    }

    fn write_input(&mut self, data: &[u8]) -> Result<(), PtyWriteError> {
        if data.is_empty() {
            return Ok(());
        }
        let mut st = self.write_state.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref err) = st.fatal_error {
            return Err(PtyWriteError::Io(err.clone()));
        }
        if st.stop {
            return Err(PtyWriteError::Io("ConPTY 写入通道已关闭".to_string()));
        }
        let used = st.pending.len().saturating_add(st.in_flight_bytes);
        let avail = PTY_PENDING_WRITE_CAP.saturating_sub(used);
        if data.len() > avail {
            return Err(PtyWriteError::BufferFull);
        }
        st.pending.extend(data);
        self.write_state.1.notify_one();
        Ok(())
    }

    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), String> {
        if self.hpc.is_invalid() {
            return Err("ConPTY 伪终端已关闭".to_string());
        }
        self.api.resize(self.hpc, clamp_coord(cols, rows))
    }

    fn try_read_output_up_to(&mut self, max_bytes: usize) -> Vec<u8> {
        if max_bytes == 0 {
            return Vec::new();
        }
        let Ok(mut guard) = self.output_buf.lock() else {
            return Vec::new();
        };
        if guard.is_empty() {
            return Vec::new();
        }
        let take = guard.len().min(max_bytes);
        guard.drain(..take).collect()
    }

    fn try_wait(&mut self) -> Option<i32> {
        if self.exited {
            return self.exit_code;
        }
        // 严禁仅凭 `GetExitCodeProcess != STILL_ACTIVE (259)` 判定退出（子进程可能合法 `exit 259`）；
        // 必须先以非阻塞 `WaitForSingleObject(0)` 确认进程已终结。
        // SAFETY: `self.process` 在整个 `WinConPtySession` 存活期保持有效。
        let wait = unsafe { WaitForSingleObject(self.process.raw(), 0) };
        if wait == WAIT_TIMEOUT {
            return None;
        }
        if wait == WAIT_OBJECT_0 {
            let mut raw_code = 0u32;
            // SAFETY: 进程已处于 signaled 状态，`&mut raw_code` 指向有效可写栈变量。
            let code = if unsafe { GetExitCodeProcess(self.process.raw(), &mut raw_code) }.is_ok() {
                raw_code as i32
            } else {
                -1
            };
            self.exited = true;
            self.exit_code = Some(code);
            return Some(code);
        }
        self.exited = true;
        self.exit_code = Some(-1);
        Some(-1)
    }

    fn is_reader_eof(&self) -> bool {
        self.reader_eof.load(Ordering::Acquire)
    }
}

impl Drop for WinConPtySession {
    fn drop(&mut self) {
        // 1. 保持读线程持续排空输出管道，避免后续 `ClosePseudoConsole` 因管道满死锁。
        self.discard_output.store(true, Ordering::Release);

        // 2. 通知写线程停机、释放全部待写内存，并尽力取消可能阻塞的 `WriteFile`。
        self.writer_stop.store(true, Ordering::Release);
        {
            let mut st = self.write_state.0.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            st.clear_and_shrink();
            self.write_state.1.notify_all();
        }
        if let Some(ref th) = self.writer_thread {
            // SAFETY: `th` 尚未释放，其线程句柄有效；未在同步 I/O 中时安全忽略。
            unsafe {
                let _ = CancelSynchronousIo(HANDLE(th.as_raw_handle()));
            }
        }

        // 3. 无条件终止 Job 内整棵子进程树（即使主 Shell 已退出，孙进程仍可能占用控制台）。
        if let Some(ref job) = self.job {
            job.terminate(1);
        } else if !self.exited {
            // SAFETY: 无 Job 兜底且进程尚未退出，直接终止子进程。
            unsafe {
                let _ = TerminateProcess(self.process.raw(), 1);
            }
        }
        if !self.exited {
            // SAFETY: 有界短暂等待进程终止（上限 50ms），绝不使用 INFINITE。
            let _ = unsafe { WaitForSingleObject(self.process.raw(), DROP_PROCESS_WAIT_MS) };
            self.exited = true;
        }

        // 4. 先关闭伪终端（早于 join 写/读线程！）：此时子进程树已终结且读线程正在排空，
        //    `conhost.exe` 会立即关闭双端管道，使阻塞中的 `WriteFile` 与 `ReadFile` 同时退出。
        if !self.hpc.is_invalid() {
            self.api.close(self.hpc);
            self.hpc = HPCON::default();
        }

        // 5. 有界等待并回收写/读线程（各线程独占释放自己的管道句柄，零并发 CloseHandle UB）。
        if let Some(th) = self.writer_thread.take() {
            self.writer_done
                .wait_bounded_with_cancel(th, DROP_THREAD_JOIN_CAP);
        }
        if let Some(th) = self.reader_thread.take() {
            self.reader_done
                .wait_bounded_with_cancel(th, DROP_THREAD_JOIN_CAP);
        }

        // 6. 释放 Job Object（`self.process` 随后随字段析构关闭）。
        drop(self.job.take());
    }
}

fn create_non_inheritable_pipe() -> Result<(OwnedHandle, OwnedHandle), String> {
    let mut read_h = HANDLE::default();
    let mut write_h = HANDLE::default();
    // SAFETY: 传入 `None` 确保 `bInheritHandle = FALSE`，`&mut read_h`/`&mut write_h` 为有效栈指针。
    unsafe { CreatePipe(&mut read_h, &mut write_h, None, 0) }
        .map_err(|e| format!("CreatePipe 失败：{e}"))?;
    Ok((OwnedHandle(read_h), OwnedHandle(write_h)))
}

fn clamp_coord(cols: u16, rows: u16) -> COORD {
    COORD {
        X: cols.clamp(1, i16::MAX as u16) as i16,
        Y: rows.clamp(1, i16::MAX as u16) as i16,
    }
}

fn conpty_reader_loop(
    pipe_read: OwnedHandle,
    output_buf: Arc<Mutex<VecDeque<u8>>>,
    discard_output: Arc<AtomicBool>,
    reader_eof: Arc<AtomicBool>,
    reader_done: Arc<ThreadDoneSignal>,
) {
    let _exit_guard = ReaderExitGuard {
        reader_eof,
        done: reader_done,
    };
    let mut buf = [0u8; 8192];
    loop {
        let mut read_n = 0u32;
        // SAFETY: `pipe_read` 由本线程独占拥有，`buf` 为有效可写栈缓冲，同步读取不传 `OVERLAPPED`。
        let res = unsafe { ReadFile(pipe_read.raw(), Some(&mut buf), Some(&mut read_n), None) };
        match res {
            Ok(()) if read_n > 0 => {
                if !discard_output.load(Ordering::Acquire) {
                    push_bounded(&output_buf, &buf[..read_n as usize]);
                }
            }
            Ok(()) | Err(_) => break,
        }
    }
    drop(pipe_read);
}

fn conpty_writer_loop(
    pipe_write: OwnedHandle,
    state: Arc<(Mutex<WriteQueueState>, Condvar)>,
    writer_stop: Arc<AtomicBool>,
    writer_done: Arc<ThreadDoneSignal>,
) {
    let _exit_guard = WriterExitGuard {
        state: Arc::clone(&state),
        done: writer_done,
    };
    let mut chunk = [0u8; WRITER_CHUNK_CAP];
    loop {
        let chunk_len = {
            let mut st = state.0.lock().unwrap_or_else(|e| e.into_inner());
            while st.pending.is_empty() && !st.stop {
                st = state.1.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if st.stop {
                break;
            }
            let take = st.pending.len().min(WRITER_CHUNK_CAP);
            for slot in &mut chunk[..take] {
                if let Some(b) = st.pending.pop_front() {
                    *slot = b;
                }
            }
            st.in_flight_bytes = take;
            take
        };

        let mut offset = 0usize;
        let mut failed: Option<String> = None;
        while offset < chunk_len {
            if writer_stop.load(Ordering::Acquire) {
                break;
            }
            let mut written_n = 0u32;
            // SAFETY: `pipe_write` 由本线程独占拥有，`&chunk[offset..chunk_len]` 为有效只读切片。
            let res = unsafe {
                WriteFile(
                    pipe_write.raw(),
                    Some(&chunk[offset..chunk_len]),
                    Some(&mut written_n),
                    None,
                )
            };
            match res {
                Ok(()) if written_n > 0 => {
                    let count = written_n as usize;
                    offset = offset.saturating_add(count);
                    let mut st = state.0.lock().unwrap_or_else(|e| e.into_inner());
                    st.in_flight_bytes = st.in_flight_bytes.saturating_sub(count);
                    st.written_since_poll = st.written_since_poll.saturating_add(count);
                }
                Ok(()) => {
                    if !writer_stop.load(Ordering::Acquire) {
                        failed = Some("ConPTY 管道写入返回 0 字节".to_string());
                    }
                    break;
                }
                Err(e) => {
                    if !writer_stop.load(Ordering::Acquire) {
                        failed = Some(format!("ConPTY 管道写入失败：{e}"));
                    }
                    break;
                }
            }
        }

        let mut st = state.0.lock().unwrap_or_else(|e| e.into_inner());
        st.in_flight_bytes = 0;
        if let Some(err) = failed {
            st.fatal_error = Some(err);
            st.clear_and_shrink();
            break;
        }
        if st.stop {
            st.clear_and_shrink();
            break;
        }
        if st.pending.is_empty() && st.pending.capacity() > PENDING_WRITE_SHRINK_THRESHOLD {
            st.pending.shrink_to(0);
        }
    }
    drop(pipe_write);
}

fn push_bounded(output_buf: &Arc<Mutex<VecDeque<u8>>>, data: &[u8]) {
    let Ok(mut guard) = output_buf.lock() else {
        return;
    };
    if data.len() >= PTY_OUTPUT_BUFFER_CAP {
        guard.clear();
        guard.extend(&data[data.len() - PTY_OUTPUT_BUFFER_CAP..]);
        return;
    }
    let overflow = (guard.len() + data.len()).saturating_sub(PTY_OUTPUT_BUFFER_CAP);
    if overflow > 0 {
        guard.drain(..overflow);
    }
    guard.extend(data);
}
