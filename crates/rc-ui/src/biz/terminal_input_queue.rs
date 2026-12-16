//! 终端输入异步分块背压队列（GUI-free，对齐 macOS `terminal-xterm.js` 输入管线）。
//!
//! 保障：
//! - 按 UTF-8 字符边界做 16 KiB 安全切片，绝不拆断多字节字符；
//! - 单终端队列上限 16 MiB（粘贴入口在 `replace` 分配前即前置校验，杜绝峰值 OOM）；
//! - `QueueFull` 时保留分块按 tick 退避重试（单 tick 最多发 4 块防阻塞 UI，最长等待 10 秒）；
//! - 粘贴积压期间按 `Ctrl+C`（`[0x03]`）立即清空剩余队列，若已进入括号粘贴则先补 `\x1b[201~` 再发 `0x03`。

use std::collections::{HashMap, VecDeque};

/// 单次发往 `terminal_input` 的安全分块上限（16 KiB，与 macOS 一致）。
pub const INPUT_CHUNK_BYTES: usize = 16 * 1024;

/// 单终端入队待发字节上限（16 MiB，与 macOS 一致）。
pub const INPUT_QUEUE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// 单 tick（50ms）最多连续发出的分块数，防大粘贴阻塞 UI 线程事件泵。
pub const MAX_CHUNKS_PER_TICK: usize = 4;

/// `QueueFull` 退避重试总上限（200 ticks × 50ms = 10 秒，与 macOS `10000ms` 一致）。
pub const QUEUE_FULL_MAX_WAIT_TICKS: u64 = 200;

const BRACKET_START: &[u8] = b"\x1b[200~";
const BRACKET_END: &[u8] = b"\x1b[201~";

/// 队列内单条待发分块。
#[derive(Debug, Clone, PartialEq, Eq)]
struct InputChunk {
    bytes: Vec<u8>,
    /// 本块发送后是否进入括号粘贴打开态。
    opens_bracket: bool,
    /// 本块发送后是否闭合括号粘贴态。
    closes_bracket: bool,
}

/// 单终端发送队列状态。
#[derive(Debug, Default)]
struct TermQueue {
    items: VecDeque<InputChunk>,
    queued_bytes: usize,
    next_retry_tick: u64,
    retry_wait_ticks: u64,
    in_bracketed_paste: bool,
}

/// 入队操作结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnqueueOutcome {
    /// 正常入队（含空输入无操作）。
    Queued,
    /// `Ctrl+C` 中止了剩余粘贴队列并已入队中断字节。
    AbortedPaste,
    /// 超过 16 MiB 容量上限被拒收。
    TooLarge,
}

/// 底层 `terminal_input_typed` 发送结果抽象。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendResult {
    Ok,
    QueueFull,
    Fatal(String),
}

/// 单 tick 排空结果（需要提示用户的异常信息）。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DrainOutcome {
    pub sent_chunks: usize,
    pub errors: Vec<(u32, String)>,
}

/// 多终端输入背压队列集合。
#[derive(Debug, Default)]
pub struct TerminalInputQueue {
    queues: HashMap<u32, TermQueue>,
}

impl TerminalInputQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// 清空并回收指定终端或全部终端的队列槽位（防止长会话滞留空 HashMap 条目）。
    pub fn clear(&mut self, term_id: Option<u32>) {
        match term_id {
            Some(id) => {
                self.queues.remove(&id);
            }
            None => {
                self.queues.clear();
            }
        }
    }

    /// 是否仍有任意待发分块。
    pub fn has_pending(&self) -> bool {
        self.queues.values().any(|q| !q.items.is_empty())
    }

    /// 查询指定终端待发字节数（单测与观测用）。
    #[cfg(test)]
    pub fn queued_bytes(&self, term_id: u32) -> usize {
        self.queues.get(&term_id).map_or(0, |q| q.queued_bytes)
    }

    /// 将普通键盘/UTF-8 文本或原始控制字节入队。
    pub fn enqueue_bytes(&mut self, term_id: u32, data: &[u8]) -> EnqueueOutcome {
        if data.is_empty() {
            return EnqueueOutcome::Queued;
        }
        let is_manual_ctrl_c = data == [0x03];
        if !is_manual_ctrl_c {
            let existing = self.queues.get(&term_id).map_or(0, |q| q.queued_bytes);
            if existing.saturating_add(data.len()) > INPUT_QUEUE_MAX_BYTES {
                return EnqueueOutcome::TooLarge;
            }
        }
        let q = self.queues.entry(term_id).or_default();

        let mut aborted = false;
        if is_manual_ctrl_c && !q.items.is_empty() {
            q.items.clear();
            q.queued_bytes = 0;
            q.next_retry_tick = 0;
            q.retry_wait_ticks = 0;
            aborted = true;
            if q.in_bracketed_paste {
                q.items.push_back(InputChunk {
                    bytes: BRACKET_END.to_vec(),
                    opens_bracket: false,
                    closes_bracket: true,
                });
                q.queued_bytes = q.queued_bytes.saturating_add(BRACKET_END.len());
            }
        }

        if q.queued_bytes.saturating_add(data.len()) > INPUT_QUEUE_MAX_BYTES {
            return EnqueueOutcome::TooLarge;
        }

        let chunks = split_utf8_safe_bytes(data, INPUT_CHUNK_BYTES);
        for chunk in chunks {
            q.queued_bytes = q.queued_bytes.saturating_add(chunk.len());
            q.items.push_back(InputChunk {
                bytes: chunk,
                opens_bracket: false,
                closes_bracket: false,
            });
        }
        if aborted {
            EnqueueOutcome::AbortedPaste
        } else {
            EnqueueOutcome::Queued
        }
    }

    /// 将剪贴板文本按需封装为括号粘贴并安全分块入队（在任何字符串归一化分配前先拦截超限内容）。
    pub fn enqueue_paste(
        &mut self,
        term_id: u32,
        raw_text: &str,
        bracketed_paste: bool,
    ) -> EnqueueOutcome {
        if raw_text.is_empty() {
            return EnqueueOutcome::Queued;
        }
        let overhead = if bracketed_paste {
            BRACKET_START.len() + BRACKET_END.len()
        } else {
            0
        };
        let existing = self.queues.get(&term_id).map_or(0, |q| q.queued_bytes);
        if raw_text.len() > INPUT_QUEUE_MAX_BYTES
            || existing
                .saturating_add(raw_text.len())
                .saturating_add(overhead)
                > INPUT_QUEUE_MAX_BYTES
        {
            return EnqueueOutcome::TooLarge;
        }

        let normalized = raw_text.replace("\r\n", "\r").replace('\n', "\r");
        let q = self.queues.entry(term_id).or_default();
        if q.queued_bytes
            .saturating_add(normalized.len())
            .saturating_add(overhead)
            > INPUT_QUEUE_MAX_BYTES
        {
            return EnqueueOutcome::TooLarge;
        }

        if bracketed_paste {
            q.items.push_back(InputChunk {
                bytes: BRACKET_START.to_vec(),
                opens_bracket: true,
                closes_bracket: false,
            });
            q.queued_bytes = q.queued_bytes.saturating_add(BRACKET_START.len());
        }

        for piece in split_utf8_safe_str(&normalized, INPUT_CHUNK_BYTES) {
            let bytes = piece.as_bytes().to_vec();
            q.queued_bytes = q.queued_bytes.saturating_add(bytes.len());
            q.items.push_back(InputChunk {
                bytes,
                opens_bracket: false,
                closes_bracket: false,
            });
        }

        if bracketed_paste {
            q.items.push_back(InputChunk {
                bytes: BRACKET_END.to_vec(),
                opens_bracket: false,
                closes_bracket: true,
            });
            q.queued_bytes = q.queued_bytes.saturating_add(BRACKET_END.len());
        }
        EnqueueOutcome::Queued
    }

    /// 排空当前 tick 可发送的分块（每终端最多 [`MAX_CHUNKS_PER_TICK`] 块，绝不阻塞 UI 线程）。
    pub fn drain_tick<FAllow, FSend>(
        &mut self,
        now_tick: u64,
        mut is_sendable: FAllow,
        mut send_fn: FSend,
    ) -> DrainOutcome
    where
        FAllow: FnMut(u32) -> bool,
        FSend: FnMut(u32, &[u8]) -> SendResult,
    {
        let mut outcome = DrainOutcome::default();
        let term_ids: Vec<u32> = self.queues.keys().copied().collect();
        let mut to_remove = Vec::new();
        for term_id in term_ids {
            let Some(q) = self.queues.get_mut(&term_id) else {
                continue;
            };
            if q.items.is_empty() {
                if !q.in_bracketed_paste {
                    to_remove.push(term_id);
                }
                continue;
            }
            if !is_sendable(term_id) {
                to_remove.push(term_id);
                continue;
            }
            if now_tick < q.next_retry_tick {
                continue;
            }

            let mut sent_this_term = 0usize;
            while sent_this_term < MAX_CHUNKS_PER_TICK {
                let Some(chunk) = q.items.pop_front() else {
                    break;
                };
                match send_fn(term_id, &chunk.bytes) {
                    SendResult::Ok => {
                        q.queued_bytes = q.queued_bytes.saturating_sub(chunk.bytes.len());
                        q.next_retry_tick = 0;
                        q.retry_wait_ticks = 0;
                        if chunk.opens_bracket {
                            q.in_bracketed_paste = true;
                        }
                        if chunk.closes_bracket {
                            q.in_bracketed_paste = false;
                        }
                        sent_this_term += 1;
                        outcome.sent_chunks += 1;
                    }
                    SendResult::QueueFull => {
                        q.items.push_front(chunk);
                        q.retry_wait_ticks = q.retry_wait_ticks.saturating_add(1);
                        if q.retry_wait_ticks >= QUEUE_FULL_MAX_WAIT_TICKS {
                            to_remove.push(term_id);
                            outcome.errors.push((
                                term_id,
                                "终端输入队列持续繁忙超时，请稍后重试".to_string(),
                            ));
                        } else {
                            q.next_retry_tick = now_tick.saturating_add(1);
                        }
                        break;
                    }
                    SendResult::Fatal(err) => {
                        to_remove.push(term_id);
                        outcome.errors.push((term_id, err));
                        break;
                    }
                }
            }
            if q.items.is_empty() && !q.in_bracketed_paste {
                to_remove.push(term_id);
            }
        }
        for id in to_remove {
            self.queues.remove(&id);
        }
        outcome
    }
}

/// 按 UTF-8 字符边界把字符串安全切分为不超过 `max_bytes` 的片段。
pub fn split_utf8_safe_str(text: &str, max_bytes: usize) -> Vec<&str> {
    let max_bytes = max_bytes.max(4);
    if text.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut cur = 0usize;
    for (idx, ch) in text.char_indices() {
        let len = ch.len_utf8();
        if cur > 0 && cur + len > max_bytes {
            out.push(&text[start..idx]);
            start = idx;
            cur = 0;
        }
        cur += len;
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// 将任意字节切片分块：若本身是合法 UTF-8 则严格按字符边界切片，否则按原始字节切片。
pub fn split_utf8_safe_bytes(data: &[u8], max_bytes: usize) -> Vec<Vec<u8>> {
    let max_bytes = max_bytes.max(4);
    if data.is_empty() {
        return Vec::new();
    }
    if let Ok(text) = std::str::from_utf8(data) {
        return split_utf8_safe_str(text, max_bytes)
            .into_iter()
            .map(|s| s.as_bytes().to_vec())
            .collect();
    }
    data.chunks(max_bytes).map(<[u8]>::to_vec).collect()
}

#[cfg(test)]
#[path = "terminal_input_queue_tests.rs"]
mod tests;
