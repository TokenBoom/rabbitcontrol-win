//! RabbitControl Windows 剪贴板后端（Win32 剪贴板非阻塞直读直写）。
//!
//! # 设计说明（相对方案 v2 的简化）
//!
//! core 的 [`ClipboardBackend`] 是**轮询契约**（`change_count` 由会话线程按
//! 50ms/100ms 节流调用），而 `GetClipboardSequenceNumber` / `OpenClipboard` /
//! `GetClipboardData` 是纯 User32 API——**无 COM 套间要求**、可安全在会话线程
//! 直接调用。方案中的「STA 代理线程 + message-only 窗口」是为事件驱动
//! （`WM_CLIPBOARDUPDATE`）设计准备的；轮询契约下属过度设计，故不做代理线程。
//!
//! - **全程零 `sleep`（绝不阻塞 60/120Hz 媒体线程）**：`read_text` 与 `write_text` 均只做单次
//!   非阻塞 `OpenClipboard(None)`；
//! - 变更检测：`GetClipboardSequenceNumber`（零成本，无需打开剪贴板）；
//! - 文本读取：遇到宿主短时占用或句柄暂不可锁时，在 `MAX_READ_BUSY_RETRIES`（6 拍 ≈ 300ms）
//!   上限内返回 `Err` 交由 core 下一拍重试，超过上限后降级 `Ok(None)` 推进序号止损，
//!   日志按首次失败/止损去重，彻底杜绝 20Hz 媒体线程卡顿与日志风暴；
//! - 文本写入：单次非阻塞 `OpenClipboard(None)` + `EmptyClipboard` + `SetClipboardData`
//!   （`GMEM_MOVEABLE` 句柄所有权移交系统；失败时 `GlobalFree` 自回收）；若遇短暂占用，
//!   存入单槽最新优先 `pending_write` 并在后续 `change_count` 拍非阻塞冲刷（最多
//!   `MAX_WRITE_BUSY_RETRIES` 拍）；若期间本机新复制、锁屏或重试超限，自动取消挂起并置位
//!   `pending_invalidation` 使 core 清除过期 `last_written` 去重基准；
//! - 回环抑制、65535 字节上限与 100ms 节流由 core 剪贴板通道负责（铁律 4）。

#![deny(missing_docs)]
#![allow(unsafe_code)] // 本 crate 整体为 Win32 剪贴板 FFI 边界

use std::sync::Arc;

use rc_session::ClipboardBackend;
use rc_types::{Error, Result};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;

/// `read_text` 在 20Hz（50ms）轮询拍下允许对同一剪贴板序号返回瞬态 `Err` 的最大重试次数（6 × 50ms = 300ms）。
///
/// 超过该上限后降级返回 `Ok(None)` 令上层推进 `last_count`，杜绝长期占用或异常句柄导致的持续 20Hz 报错与日志风暴。
const MAX_READ_BUSY_RETRIES: u8 = 6;
/// `write_text` 遇到 `OpenClipboard` 短时占用时在后续轮询拍中非阻塞重试的最大拍数（6 × 50ms = 300ms）。
const MAX_WRITE_BUSY_RETRIES: u8 = 6;

/// 单槽最新优先的待补写远端剪贴板文本（避免在 60/120Hz 媒体线程内 `sleep` 等待 `OpenClipboard`）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingWrite {
    text: String,
    attempts: u8,
}

/// Win32 剪贴板后端（零 `sleep`、锁屏/UAC 安全桌面期间冻结并在解锁时无声重锚，防泄密与媒体线程卡顿）。
#[derive(Debug, Default)]
pub struct WinClipboard {
    /// 对外上报的合成单调变更序号（仅在未锁屏且系统序号相对上次未锁屏基线真实推进时递增）。
    reported_count: u64,
    /// 最近一次在未锁屏桌面采样的 Win32 `GetClipboardSequenceNumber()` 基线。
    last_raw_seq: Option<u64>,
    /// 上一次观测或操作是否处于锁屏 / UAC 安全桌面（用于解锁瞬间无声重锚）。
    was_locked: bool,
    /// 锁屏抑制写入、挂起写入被本机新复制覆盖或超限放弃时置位，通知 core 清除过期 `last_written` 去重基准。
    pending_invalidation: bool,
    /// 当前正在重试读取的合成变更序号（用于按序号计次与日志去重）。
    read_busy_seq: Option<u64>,
    /// 同一 `read_busy_seq` 连续读取失败（`OpenClipboard` 占用或 `GlobalLock` 等瞬态错）的次数。
    read_busy_attempts: u8,
    /// 遇到 `OpenClipboard` 短时占用而延后到下一拍非阻塞补写的最新远端文本（单槽最新优先）。
    pending_write: Option<PendingWrite>,
    /// 写入非占用 API 错误的日志限频标记（成功写入或纪元重置后清零）。
    write_error_logged: bool,
}

/// `read_text_with_state` 内部结果分类，供调用方按首次失败/放弃边界限频记日志。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadBusyLogEvent {
    /// 无需额外日志。
    None,
    /// 当前序号首次读取失败，进入有界拍重试。
    FirstBusy,
    /// 当前序号连续失败超过上限，已放弃本拍并推进序号止损。
    GaveUp,
}

/// `write_text_with_state` / `flush_pending_write_with_state` 日志事件分类（严格去重防风暴）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteLogEvent {
    /// 无需额外日志。
    None,
    /// 进入 `OpenClipboard` 占用延后补写周期（每段连续占用仅记一次）。
    DeferredBusy,
    /// 延后补写连续占用超过上限已放弃并置位 `pending_invalidation`。
    GaveUpBusy,
    /// 已打开剪贴板但 Win32 写入 API 失败（每段连续错误仅记一次）。
    WriteApiError,
}

impl WinClipboard {
    /// 创建后端实例。
    pub fn new() -> Result<Self> {
        Ok(Self::default())
    }

    /// 清除读取重试状态。
    fn clear_read_busy(&mut self) {
        self.read_busy_seq = None;
        self.read_busy_attempts = 0;
    }

    /// 将同一序号上的读取错误（`OpenClipboard` 占用或 `read_locked` 失败）统一纳入有界重试与止损状态机。
    fn handle_read_failure(&mut self, err: Error) -> (Result<Option<String>>, ReadBusyLogEvent) {
        let cur_seq = self.reported_count;
        if self.read_busy_seq != Some(cur_seq) {
            self.read_busy_seq = Some(cur_seq);
            self.read_busy_attempts = 1;
        } else {
            self.read_busy_attempts = self.read_busy_attempts.saturating_add(1);
        }
        if self.read_busy_attempts <= MAX_READ_BUSY_RETRIES {
            let log_ev = if self.read_busy_attempts == 1 {
                ReadBusyLogEvent::FirstBusy
            } else {
                ReadBusyLogEvent::None
            };
            return (Err(err), log_ev);
        }
        self.clear_read_busy();
        (Ok(None), ReadBusyLogEvent::GaveUp)
    }

    /// 在 `change_count` 拍上非阻塞尝试冲刷挂起的远端待写文本（零 `sleep`）：
    /// - 锁屏：丢弃挂起写入并置位 `pending_invalidation`；
    /// - 若本机剪贴板序号在等待期间已推进：本机新复制优先，丢弃过期远端待写并置位 `pending_invalidation`；
    /// - 否则尝试单次非阻塞打开并写入：成功则同步重锚 `last_raw_seq`（免回环重读）；
    ///   占用则递增重试计数，达 `MAX_WRITE_BUSY_RETRIES` 后放弃并置位 `pending_invalidation`。
    pub(crate) fn flush_pending_write_with_state<FRaw, FOpen, FWrite, E>(
        &mut self,
        locked: bool,
        mut raw_seq: FRaw,
        open_clipboard: FOpen,
        write_locked: FWrite,
    ) -> (WriteLogEvent, Option<String>)
    where
        FRaw: FnMut() -> u64,
        FOpen: FnOnce() -> std::result::Result<(), E>,
        FWrite: FnOnce(&str) -> Result<u64>,
        E: std::fmt::Display,
    {
        if self.pending_write.is_none() {
            return (WriteLogEvent::None, None);
        }
        if locked {
            self.pending_write = None;
            self.note_suppressed_write();
            return (WriteLogEvent::None, None);
        }
        let seq_before = raw_seq();
        if self.last_raw_seq.is_some_and(|prev| prev != seq_before) {
            // 等待期间本机发生了新复制：本机优先，放弃过期挂起写入并让 core 清除旧 last_written。
            self.pending_write = None;
            self.pending_invalidation = true;
            return (WriteLogEvent::None, None);
        }
        match open_clipboard() {
            Ok(()) => {
                let pending = self
                    .pending_write
                    .take()
                    .expect("pending_write checked Some above");
                match write_locked(&pending.text) {
                    Ok(post_write_seq) => {
                        self.write_error_logged = false;
                        // 使用持剪贴板锁期间（CloseClipboard 之前）采样的精确序号重锚，
                        // 彻底关闭关锁后微秒竞态并避免无谓回声重读。
                        self.last_raw_seq = Some(post_write_seq);
                        self.was_locked = false;
                        self.clear_read_busy();
                        (WriteLogEvent::None, None)
                    }
                    Err(err) => {
                        self.pending_invalidation = true;
                        let ev = if self.write_error_logged {
                            WriteLogEvent::None
                        } else {
                            self.write_error_logged = true;
                            WriteLogEvent::WriteApiError
                        };
                        (ev, Some(err.to_string()))
                    }
                }
            }
            Err(open_err) => {
                let exhausted = {
                    let pending = self
                        .pending_write
                        .as_mut()
                        .expect("pending_write checked Some above");
                    pending.attempts = pending.attempts.saturating_add(1);
                    pending.attempts >= MAX_WRITE_BUSY_RETRIES
                };
                if exhausted {
                    self.pending_write = None;
                    self.pending_invalidation = true;
                    return (WriteLogEvent::GaveUpBusy, Some(open_err.to_string()));
                }
                (WriteLogEvent::None, None)
            }
        }
    }

    /// 按安全桌面门控计算剪贴板合成变更序号（纯逻辑，便于无锁屏单测覆盖）：
    /// - 锁屏 / UAC 安全桌面期间置位 `was_locked` 并返回冻结的 `reported_count`，绝不调用 `raw_seq`；
    /// - 首次未锁屏采样或由锁屏切回未锁屏时，仅无声重锚 `last_raw_seq = Some(seq)`、**绝不递增**
    ///   `reported_count`，彻底防止连接前旧剪贴板或锁屏期间后台变更在解锁瞬间外泄；
    /// - 稳态未锁屏下仅当 `last_raw_seq != Some(seq)` 时递增 `reported_count`。
    pub(crate) fn change_count_with_state(
        &mut self,
        locked: bool,
        raw_seq: impl FnOnce() -> u64,
    ) -> u64 {
        if locked {
            self.was_locked = true;
            self.clear_read_busy();
            return self.reported_count;
        }
        let seq = raw_seq();
        if self.last_raw_seq.is_none() || self.was_locked {
            self.last_raw_seq = Some(seq);
            self.was_locked = false;
            return self.reported_count;
        }
        if self.last_raw_seq != Some(seq) {
            self.last_raw_seq = Some(seq);
            self.reported_count = self.reported_count.saturating_add(1);
            self.clear_read_busy();
        }
        self.reported_count
    }

    /// 记录一次锁屏 / UAC 期间被抑制的对端写入。
    pub(crate) fn note_suppressed_write(&mut self) {
        self.was_locked = true;
        self.pending_invalidation = true;
    }

    /// 按锁定态消费「需重置 `last_written`」标记（仅解锁后消费一次）。
    pub(crate) fn take_invalidation_with_state(&mut self, locked: bool) -> bool {
        if locked || !self.pending_invalidation {
            return false;
        }
        self.pending_invalidation = false;
        true
    }

    /// 按锁屏态与非阻塞 `OpenClipboard` 结果读取文本（纯逻辑包装，便于单测验证有界重试与止损契约）：
    /// - 锁屏 / UAC 安全桌面期间返回 `Ok(None)` 并置位 `was_locked`；
    /// - `OpenClipboard` 失败或 `read_locked`（如 `GlobalLock` 返回空指针）失败均零 `sleep`，
    ///   且统一受 `MAX_READ_BUSY_RETRIES`（6 拍 ≈ 300ms）上限约束；超限后返回 `Ok(None)`
    ///   令上层推进 `last_count` 彻底终止 20Hz 报错与日志风暴。
    pub(crate) fn read_text_with_state<FOpen, FRead, E>(
        &mut self,
        locked: bool,
        open_clipboard: FOpen,
        read_locked: FRead,
    ) -> (Result<Option<String>>, ReadBusyLogEvent)
    where
        FOpen: FnOnce() -> std::result::Result<(), E>,
        FRead: FnOnce() -> Result<Option<String>>,
        E: std::fmt::Display,
    {
        if locked {
            self.was_locked = true;
            self.clear_read_busy();
            return (Ok(None), ReadBusyLogEvent::None);
        }
        if let Err(open_err) = open_clipboard() {
            return self.handle_read_failure(Error::Io(std::io::Error::other(format!(
                "OpenClipboard 暂时被占用: {open_err}"
            ))));
        }
        match read_locked() {
            Ok(text) => {
                self.clear_read_busy();
                (Ok(text), ReadBusyLogEvent::None)
            }
            Err(err) => self.handle_read_failure(err),
        }
    }

    /// 按锁屏态与非阻塞 `OpenClipboard` 结果写入远端文本（纯逻辑包装，全程零 `sleep`）：
    /// - 锁屏 / UAC 安全桌面期间丢弃写入并置位 `pending_invalidation`；
    /// - `OpenClipboard` 占用时立刻采样当前系统序号锚定 `last_raw_seq`（吸收此前未轮询变更，遵循 CB5
    ///   后到权威覆盖，同时确保仅「入队后发生的新本机复制」才会取消挂起），存入单槽最新优先 `pending_write`
    ///   并返回 `Ok(())`，由后续 `change_count` 拍非阻塞冲刷，绝不阻塞 60/120Hz 媒体线程；
    /// - 立即写入成功时使用持剪贴板锁期间（`CloseClipboard` 前）采样的精确序号更新 `last_raw_seq`，
    ///   防止紧随其后的竞争写入误判为本机新复制而丢数据或回声覆写对端；
    /// - 已打开剪贴板但 Win32 写入 API 失败时返回 `Err`（并按连续错误限频记日志）。
    pub(crate) fn write_text_with_state<FRaw, FOpen, FWrite, E>(
        &mut self,
        locked: bool,
        text: &str,
        mut raw_seq: FRaw,
        open_clipboard: FOpen,
        write_locked: FWrite,
    ) -> (Result<()>, WriteLogEvent, Option<String>)
    where
        FRaw: FnMut() -> u64,
        FOpen: FnOnce() -> std::result::Result<(), E>,
        FWrite: FnOnce(&str) -> Result<u64>,
        E: std::fmt::Display,
    {
        if locked {
            self.pending_write = None;
            self.note_suppressed_write();
            return (Ok(()), WriteLogEvent::None, None);
        }
        if let Err(open_err) = open_clipboard() {
            let was_pending = self.pending_write.is_some();
            // 锚定入队瞬间系统序号并清除 was_locked，吸收早于本次对端写入的未轮询/锁屏期变更（CB5）。
            self.last_raw_seq = Some(raw_seq());
            self.was_locked = false;
            self.clear_read_busy();
            self.pending_write = Some(PendingWrite {
                text: text.to_string(),
                attempts: 0,
            });
            let ev = if was_pending {
                WriteLogEvent::None
            } else {
                WriteLogEvent::DeferredBusy
            };
            return (Ok(()), ev, Some(open_err.to_string()));
        }
        self.pending_write = None;
        match write_locked(text) {
            Ok(post_write_seq) => {
                self.write_error_logged = false;
                self.last_raw_seq = Some(post_write_seq);
                self.was_locked = false;
                self.clear_read_busy();
                (Ok(()), WriteLogEvent::None, None)
            }
            Err(err) => {
                // 可能已丢弃先前挂起的 pending_write（其对应 last_written 从未真实落盘），
                // 或 EmptyClipboard 已清空系统板；必须置位 pending_invalidation 使 core 清除过期去重基准。
                self.pending_invalidation = true;
                let ev = if self.write_error_logged {
                    WriteLogEvent::None
                } else {
                    self.write_error_logged = true;
                    WriteLogEvent::WriteApiError
                };
                let detail = err.to_string();
                (Err(err), ev, Some(detail))
            }
        }
    }
}

/// 单次非阻塞打开剪贴板（零 `sleep`，直接保留精确 Win32 错误码）。
fn try_open_clipboard() -> std::result::Result<(), windows::core::Error> {
    unsafe { OpenClipboard(None) }
}

impl ClipboardBackend for WinClipboard {
    fn change_count(&mut self) -> Result<u64> {
        let locked = rc_win32core::is_secure_desktop_or_locked();
        let (write_ev, write_detail) = self.flush_pending_write_with_state(
            locked,
            || unsafe { u64::from(GetClipboardSequenceNumber()) },
            try_open_clipboard,
            |text| {
                let outcome = unsafe { write_locked_text(text) }.map(|()| unsafe {
                    // 在持有剪贴板锁期间（CloseClipboard 之前）采样序号，确保零跨进程竞态。
                    u64::from(GetClipboardSequenceNumber())
                });
                let _ = unsafe { CloseClipboard() };
                outcome
            },
        );
        match write_ev {
            WriteLogEvent::GaveUpBusy => {
                tracing::warn!(
                    win32 = write_detail.as_deref().unwrap_or("unknown"),
                    max_retries = MAX_WRITE_BUSY_RETRIES,
                    "[rc-clipboard-win] write_text 延后非阻塞重试超限，已放弃并触发 last_written 失效"
                );
            }
            WriteLogEvent::WriteApiError => {
                tracing::warn!(
                    error = write_detail.as_deref().unwrap_or("unknown"),
                    "[rc-clipboard-win] write_text 延后写入剪贴板 API 失败"
                );
            }
            WriteLogEvent::None | WriteLogEvent::DeferredBusy => {}
        }
        Ok(self.change_count_with_state(locked, || unsafe {
            u64::from(GetClipboardSequenceNumber())
        }))
    }

    fn read_text(&mut self) -> Result<Option<String>> {
        let locked = rc_win32core::is_secure_desktop_or_locked();
        let (res, log_ev) = self.read_text_with_state(locked, try_open_clipboard, || {
            let outcome = unsafe { read_locked_text() };
            let _ = unsafe { CloseClipboard() };
            outcome
        });
        match (&res, log_ev) {
            (Err(err), ReadBusyLogEvent::FirstBusy) => {
                tracing::warn!(
                    error = %err,
                    max_retries = MAX_READ_BUSY_RETRIES,
                    "[rc-clipboard-win] read_text 暂时失败，保留旧序号等待下一拍非阻塞重试"
                );
            }
            (Ok(None), ReadBusyLogEvent::GaveUp) => {
                tracing::warn!(
                    max_retries = MAX_READ_BUSY_RETRIES,
                    "[rc-clipboard-win] read_text 连续失败超过上限，本拍降级跳过以防媒体线程持续重试"
                );
            }
            _ => {}
        }
        res
    }

    fn write_text(&mut self, text: &str) -> Result<()> {
        let locked = rc_win32core::is_secure_desktop_or_locked();
        let (res, log_ev, detail) = self.write_text_with_state(
            locked,
            text,
            || unsafe { u64::from(GetClipboardSequenceNumber()) },
            try_open_clipboard,
            |t| {
                let outcome = unsafe { write_locked_text(t) }.map(|()| unsafe {
                    // 在持有剪贴板锁期间（CloseClipboard 之前）采样序号，确保零跨进程竞态。
                    u64::from(GetClipboardSequenceNumber())
                });
                let _ = unsafe { CloseClipboard() };
                outcome
            },
        );
        match log_ev {
            WriteLogEvent::DeferredBusy => {
                tracing::warn!(
                    win32 = detail.as_deref().unwrap_or("unknown"),
                    text_bytes = text.len(),
                    max_retries = MAX_WRITE_BUSY_RETRIES,
                    "[rc-clipboard-win] write_text OpenClipboard 暂时被占用，转入非阻塞单槽延后重试"
                );
            }
            WriteLogEvent::WriteApiError => {
                tracing::warn!(
                    error = detail.as_deref().unwrap_or("unknown"),
                    text_bytes = text.len(),
                    "[rc-clipboard-win] write_text 写入剪贴板失败"
                );
            }
            WriteLogEvent::None | WriteLogEvent::GaveUpBusy => {}
        }
        res
    }

    fn on_epoch_reset(&mut self) {
        self.last_raw_seq = None;
        self.was_locked = false;
        self.pending_invalidation = false;
        self.clear_read_busy();
        self.pending_write = None;
        self.write_error_logged = false;
    }

    fn take_external_invalidation(&mut self) -> bool {
        self.take_invalidation_with_state(rc_win32core::is_secure_desktop_or_locked())
    }
}

/// 前置条件：剪贴板已打开。读取 `CF_UNICODETEXT`（无该 flavor / 非 UTF-16 → `None`）。
unsafe fn read_locked_text() -> Result<Option<String>> {
    // 无该 flavor（图片/文件/空板，CB7）时 GetClipboardData 返回 Err
    let Ok(handle) = (unsafe { GetClipboardData(CF_UNICODETEXT.0 as u32) }) else {
        return Ok(None);
    };
    let hglb = HGLOBAL(handle.0);
    let units = unsafe { GlobalSize(hglb) } / 2; // UTF-16 单元上界（含 NUL）
    if units == 0 {
        return Ok(None);
    }
    let ptr = unsafe { GlobalLock(hglb) };
    if ptr.is_null() {
        let win32_err = windows::core::Error::from_win32();
        return Err(Error::Io(std::io::Error::other(format!(
            "GlobalLock 失败: {win32_err}"
        ))));
    }
    let slice = std::slice::from_raw_parts(ptr.cast::<u16>(), units);
    let len = slice.iter().position(|&c| c == 0).unwrap_or(units);
    let text = String::from_utf16_lossy(&slice[..len]);
    let _ = unsafe { GlobalUnlock(hglb) };
    Ok(Some(text))
}

/// 前置条件：剪贴板已打开。覆盖写入 UTF-16 文本（句柄所有权移交系统）。
unsafe fn write_locked_text(text: &str) -> Result<()> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0); // NUL 终止
    let byte_len = units.len() * 2;

    unsafe { EmptyClipboard() }
        .map_err(|e| Error::Io(std::io::Error::other(format!("EmptyClipboard 失败: {e}"))))?;
    let hglb = unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) }
        .map_err(|e| Error::Io(std::io::Error::other(format!("GlobalAlloc 失败: {e}"))))?;
    let ptr = unsafe { GlobalLock(hglb) };
    if ptr.is_null() {
        let win32_err = windows::core::Error::from_win32();
        let _ = unsafe { GlobalFree(hglb) };
        return Err(Error::Io(std::io::Error::other(format!(
            "GlobalLock 失败: {win32_err}"
        ))));
    }
    unsafe {
        std::ptr::copy_nonoverlapping(units.as_ptr().cast::<u8>(), ptr.cast::<u8>(), byte_len)
    };
    let _ = unsafe { GlobalUnlock(hglb) };
    // SetClipboardData 成功后句柄所有权移交系统，不得 GlobalFree
    if let Err(e) = unsafe { SetClipboardData(CF_UNICODETEXT.0 as u32, HANDLE(hglb.0)) } {
        let _ = unsafe { GlobalFree(hglb) };
        return Err(Error::Io(std::io::Error::other(format!(
            "SetClipboardData 失败: {e}"
        ))));
    }
    Ok(())
}

/// 注册 Win32 剪贴板提供者（幂等）。
pub fn register() -> bool {
    rc_session::register_clipboard_provider(Arc::new(|| {
        WinClipboard::new().map(|c| Box::new(c) as Box<dyn ClipboardBackend>)
    }))
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
