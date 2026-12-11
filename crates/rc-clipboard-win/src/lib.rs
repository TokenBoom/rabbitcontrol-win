//! RabbitControl Windows 剪贴板后端（Win32 剪贴板直读直写）。
//!
//! # 设计说明（相对方案 v2 的简化）
//!
//! core 的 [`ClipboardBackend`] 是**轮询契约**（`change_count` 由会话线程按
//! 100ms 节流调用），而 `GetClipboardSequenceNumber` / `OpenClipboard` /
//! `GetClipboardData` 是纯 User32 API——**无 COM 套间要求**、可安全在会话线程
//! 直接调用。方案中的「STA 代理线程 + message-only 窗口」是为事件驱动
//! （`WM_CLIPBOARDUPDATE`）设计准备的；轮询契约下属过度设计，故不做代理线程。
//!
//! - 变更检测：`GetClipboardSequenceNumber`（零成本，无需打开剪贴板）；
//! - 文本读写：`OpenClipboard` + `CF_UNICODETEXT`；`OpenClipboard` 有界重试
//!   （剪贴板被其它进程短时占用属常态），重试耗尽按「无文本」处理不阻塞会话线程；
//! - 写入：`EmptyClipboard` + `SetClipboardData`（`GMEM_MOVEABLE` 句柄所有权
//!   移交系统；失败时 `GlobalFree` 自回收）；
//! - 回环抑制、65535 字节上限与 100ms 节流由 core 剪贴板通道负责（铁律 4）。

#![deny(missing_docs)]
#![allow(unsafe_code)] // 本 crate 整体为 Win32 剪贴板 FFI 边界

use std::sync::Arc;
use std::time::Duration;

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

/// `OpenClipboard` 有界重试上界（被占用属常态，不无限等待）。
const OPEN_RETRIES: u32 = 8;
/// 每次重试间隔。
const OPEN_RETRY_INTERVAL: Duration = Duration::from_millis(2);

/// Win32 剪贴板后端（锁屏/UAC 安全桌面期间冻结变更序号并在解锁时无声重锚，防泄密与解锁后误回放旧板）。
#[derive(Debug, Default)]
pub struct WinClipboard {
    /// 对外上报的合成单调变更序号（仅在未锁屏且系统序号相对上次未锁屏基线真实推进时递增）。
    reported_count: u64,
    /// 最近一次在未锁屏桌面采样的 Win32 `GetClipboardSequenceNumber()` 基线。
    last_raw_seq: Option<u64>,
    /// 上一次观测或操作是否处于锁屏 / UAC 安全桌面（用于解锁瞬间无声重锚）。
    was_locked: bool,
    /// 锁屏 / UAC 期间是否丢弃过对端写入（解锁后通知 core 清除旧 `last_written` 去重基准）。
    pending_invalidation: bool,
}

impl WinClipboard {
    /// 创建后端实例。
    pub fn new() -> Result<Self> {
        Ok(Self::default())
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
        }
        self.reported_count
    }

    /// 记录一次锁屏 / UAC 期间被抑制的对端写入。
    pub(crate) fn note_suppressed_write(&mut self) {
        self.was_locked = true;
        self.pending_invalidation = true;
    }

    /// 按锁定态消费「锁屏期抑制写入导致需重置 `last_written`」标记（仅解锁后消费一次）。
    pub(crate) fn take_invalidation_with_state(&mut self, locked: bool) -> bool {
        if locked || !self.pending_invalidation {
            return false;
        }
        self.pending_invalidation = false;
        true
    }
}

/// 有界重试打开剪贴板；耗尽返回 `false`（调用方按无文本/忙碌降级）。
fn open_clipboard_bounded() -> bool {
    for _ in 0..OPEN_RETRIES {
        if unsafe { OpenClipboard(None) }.is_ok() {
            return true;
        }
        std::thread::sleep(OPEN_RETRY_INTERVAL);
    }
    false
}

impl ClipboardBackend for WinClipboard {
    fn change_count(&mut self) -> Result<u64> {
        Ok(
            self.change_count_with_state(rc_win32core::is_secure_desktop_or_locked(), || unsafe {
                u64::from(GetClipboardSequenceNumber())
            }),
        )
    }

    fn read_text(&mut self) -> Result<Option<String>> {
        if rc_win32core::is_secure_desktop_or_locked() {
            self.was_locked = true;
            return Ok(None);
        }
        if !open_clipboard_bounded() {
            // 板被其它进程长时间占用：按「当前无文本」降级，节流后 core 会再轮询
            return Ok(None);
        }
        let outcome = unsafe { read_locked_text() };
        let _ = unsafe { CloseClipboard() };
        outcome
    }

    fn write_text(&mut self, text: &str) -> Result<()> {
        if rc_win32core::is_secure_desktop_or_locked() {
            self.note_suppressed_write();
            return Ok(());
        }
        if !open_clipboard_bounded() {
            return Err(Error::Io(std::io::Error::other(
                "OpenClipboard: 有界重试耗尽",
            )));
        }
        let outcome = unsafe { write_locked_text(text) };
        let _ = unsafe { CloseClipboard() };
        outcome
    }

    fn on_epoch_reset(&mut self) {
        self.last_raw_seq = None;
        self.was_locked = false;
        self.pending_invalidation = false;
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
        return Err(Error::Io(std::io::Error::other("GlobalLock 失败")));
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
        .map_err(|_| Error::Io(std::io::Error::other("EmptyClipboard 失败")))?;
    let Ok(hglb) = (unsafe { GlobalAlloc(GMEM_MOVEABLE, byte_len) }) else {
        return Err(Error::Io(std::io::Error::other("GlobalAlloc 失败")));
    };
    let ptr = unsafe { GlobalLock(hglb) };
    if ptr.is_null() {
        let _ = unsafe { GlobalFree(hglb) };
        return Err(Error::Io(std::io::Error::other("GlobalLock 失败")));
    }
    unsafe {
        std::ptr::copy_nonoverlapping(units.as_ptr().cast::<u8>(), ptr.cast::<u8>(), byte_len)
    };
    let _ = unsafe { GlobalUnlock(hglb) };
    // SetClipboardData 成功后句柄所有权移交系统，不得 GlobalFree
    if unsafe { SetClipboardData(CF_UNICODETEXT.0 as u32, HANDLE(hglb.0)) }.is_err() {
        let _ = unsafe { GlobalFree(hglb) };
        return Err(Error::Io(std::io::Error::other("SetClipboardData 失败")));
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
