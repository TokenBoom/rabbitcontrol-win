//! 同步后端“一进一出”契约的纯逻辑状态机（不依赖 CUDA / D3D11，可在任意平台单测）。
//!
//! 对应方案文档 §3.2“同步后端契约”：`supports_pipelined_decode() == false`，每次
//! `decode()` 返回**恰好一个**结果；一个码流包可能触发 0 / 1 / n 次 display 回调：
//!
//! | 本包产出 | 结果 |
//! |---|---|
//! | 0 张 | 等关键帧 → `NeedKeyframe`，否则 `Nothing` |
//! | 1 张 | `Frame` |
//! | n 张 | 返回**最新**一张，其余丢弃并计数（绝不把旧画面留到下一次） |
//!
//! 语义与 `rc-decode-mf` 对齐：`flush` 后 `waiting_keyframe = true`；IDR 在送入时即清除等待位；
//! 解出任意画面也清除等待位；等待期间拒收 P 帧。

use std::collections::VecDeque;

/// 输出队列容量上限（有界）。同步后端正常情况下每包最多 1 张，4 张已是异常多产出。
pub const OUTPUT_QUEUE_CAP: usize = 4;

/// 有界输出队列：满了丢最旧的并计数。
#[derive(Debug)]
pub struct OutputQueue<T> {
    items: VecDeque<T>,
    cap: usize,
}

impl<T> OutputQueue<T> {
    /// 以默认容量 [`OUTPUT_QUEUE_CAP`] 创建。
    pub fn new() -> Self {
        Self::with_capacity(OUTPUT_QUEUE_CAP)
    }

    /// 指定容量（至少 1）。
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            items: VecDeque::new(),
            cap: cap.max(1),
        }
    }

    /// 入队；超过容量时丢最旧的，返回被挤掉的数量（0 或 1）。
    pub fn push(&mut self, item: T) -> usize {
        let mut evicted = 0;
        while self.items.len() >= self.cap {
            self.items.pop_front();
            evicted += 1;
        }
        self.items.push_back(item);
        evicted
    }

    /// 当前长度。
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// 清空，返回被丢弃的数量。
    pub fn clear(&mut self) -> usize {
        let n = self.items.len();
        self.items.clear();
        n
    }

    /// 取走最新一张并丢弃其余；返回 `(最新, 被丢弃数)`。
    pub fn take_latest(&mut self) -> (Option<T>, usize) {
        let n = self.items.len();
        let latest = self.items.pop_back();
        self.items.clear();
        (latest, n.saturating_sub(1))
    }
}

impl<T> Default for OutputQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// `decode()` 对一个输入包的最终裁决。
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict<T> {
    /// 交出一帧。
    Frame(T),
    /// 参考链断裂/等关键帧（与 `needs_keyframe()` 同时为真）。
    NeedKeyframe,
    /// 本包无画面。
    Nothing,
}

/// 送入前的准入结果。
#[derive(Debug, PartialEq, Eq)]
pub enum Admit {
    /// 送给 parser。
    Feed,
    /// 不送，直接以 `NeedKeyframe` 返回。
    SkipNeedKeyframe,
    /// 不送，直接以 `Nothing` 返回。
    SkipNothing,
}

/// 同步后端的关键帧等待 / 丢弃计数状态。
#[derive(Debug)]
pub struct SyncGate {
    waiting_keyframe: bool,
    /// 下一个包需要带 `CUVID_PKT_DISCONTINUITY`（flush / 错误后让 parser 丢弃跨包状态）。
    discontinuity: bool,
    dropped_total: u64,
}

impl SyncGate {
    /// 新建：入会后尚未解出过 IDR，等待关键帧。
    pub fn new() -> Self {
        Self {
            waiting_keyframe: true,
            // 首包不带 DISCONTINUITY：真机实测（RTX 3080 Ti，HEVC/H.264）带该标志的首个 IDR 包
            // 会被 parser 丢弃（decode 回调落后一包、H.264 整段零输出）。
            discontinuity: false,
            dropped_total: 0,
        }
    }

    /// 是否在等关键帧（`Decoder::needs_keyframe` 的返回值）。
    pub fn waiting_keyframe(&self) -> bool {
        self.waiting_keyframe
    }

    /// 累计因“多产出”或“孤儿”被丢弃的画面数。
    pub fn dropped_total(&self) -> u64 {
        self.dropped_total
    }

    fn no_output(&self) -> Admit {
        if self.waiting_keyframe {
            Admit::SkipNeedKeyframe
        } else {
            Admit::SkipNothing
        }
    }

    /// 送入前准入：空包 → 无输出；IDR → 清等待位并放行；等关键帧期间拒收 P 帧。
    pub fn admit(&mut self, is_idr: bool, data_empty: bool) -> Admit {
        if data_empty {
            return self.no_output();
        }
        if is_idr {
            self.waiting_keyframe = false;
        } else if self.waiting_keyframe {
            return Admit::SkipNeedKeyframe;
        }
        Admit::Feed
    }

    /// 取走并清除“下一个包带 DISCONTINUITY”标志。
    pub fn take_discontinuity(&mut self) -> bool {
        std::mem::take(&mut self.discontinuity)
    }

    /// 记录入口处清掉的孤儿输出数量。
    pub fn note_orphans(&mut self, n: usize) {
        self.dropped_total += n as u64;
    }

    /// 一个包处理完毕：把队列收口成唯一裁决（最新一张胜出，其余计数丢弃，队列清空）。
    ///
    /// 返回 `(裁决, 本次丢弃数)`。
    pub fn finish<T>(&mut self, queue: &mut OutputQueue<T>) -> (Verdict<T>, usize) {
        let (latest, dropped) = queue.take_latest();
        self.dropped_total += dropped as u64;
        let verdict = match latest {
            Some(frame) => {
                self.waiting_keyframe = false;
                Verdict::Frame(frame)
            }
            None if self.waiting_keyframe => Verdict::NeedKeyframe,
            None => Verdict::Nothing,
        };
        (verdict, dropped)
    }

    /// 解码出错/参考链断裂：丢弃全部在途输出，进入等关键帧，且下一个包带 DISCONTINUITY。
    /// 返回被丢弃的输出数。
    pub fn fail<T>(&mut self, queue: &mut OutputQueue<T>) -> usize {
        let n = queue.clear();
        self.dropped_total += n as u64;
        self.waiting_keyframe = true;
        self.discontinuity = true;
        n
    }

    /// `Decoder::flush`：丢弃在途输出，进入等关键帧（与 MF 一致）。
    pub fn flush<T>(&mut self, queue: &mut OutputQueue<T>) {
        self.fail(queue);
    }
}

impl Default for SyncGate {
    fn default() -> Self {
        Self::new()
    }
}

/// 以裸指针为键的句柄表（环纹理指针 → `CUgraphicsResource` 等）。
///
/// 纯逻辑：不触碰任何 FFI，注册/注销由调用方在 `get_or_insert_with` / `drain` 的返回值上完成。
/// 线性查找：环只有 4 项，比哈希更快且无分配。
#[derive(Debug)]
pub struct KeyedHandles<H> {
    entries: Vec<(usize, H)>,
}

impl<H> KeyedHandles<H> {
    /// 空表。
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// 表项数。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 取 `key` 对应的句柄；不存在则用 `make` 惰性创建（失败不入表）。
    pub fn get_or_insert_with<E>(
        &mut self,
        key: usize,
        make: impl FnOnce() -> Result<H, E>,
    ) -> Result<&mut H, E> {
        let idx = match self.entries.iter().position(|(k, _)| *k == key) {
            Some(i) => i,
            None => {
                let h = make()?;
                self.entries.push((key, h));
                self.entries.len() - 1
            }
        };
        Ok(&mut self.entries[idx].1)
    }

    /// 取走全部句柄（重建环前 / Drop 时逐个注销）。
    pub fn drain(&mut self) -> Vec<H> {
        self.entries.drain(..).map(|(_, h)| h).collect()
    }
}

impl<H> Default for KeyedHandles<H> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[path = "output_queue_tests.rs"]
mod tests;
