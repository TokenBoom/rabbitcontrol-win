//! 诊断计数器与调参开关（纯逻辑，无 CUDA 依赖，可在任意平台单测）。
//!
//! 计数器只在 decode 线程上被改写（回调与 `decode()` 同线程），故用普通整数即可。

use rc_decode_sync::output_queue::{Admit, OutputQueue, SyncGate, Verdict};
use rc_types::{Error, Result};

/// 回调/包级计数。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    /// 已送入 parser 的包数。
    pub packets: u64,
    /// SequenceCallback 次数。
    pub sequence_cb: u64,
    /// PictureDecode 回调次数。
    pub decode_cb: u64,
    /// PictureDisplay 回调次数（含被忽略/跳过的）。
    pub display_cb: u64,
    /// `cuvidParseVideoData` 返回非 0 的次数。
    pub parse_nonzero: u64,
    /// display 回调里 `picture_index < 0`（跳过帧）次数。
    pub display_negative: u64,
    /// 解码顺序模式下被忽略的 parser display 回调次数。
    pub display_ignored: u64,
    /// map + 拷贝成功次数。
    pub copy_ok: u64,
    /// map / 拷贝失败次数。
    pub copy_err: u64,
    /// 本包无任何画面（decode() 返回 Nothing/NeedKeyframe）的次数。
    pub empty_packets: u64,
}

impl Counters {
    /// 汇总行（固定格式，复测时便于 grep：`NVDEC诊断`）。
    pub fn summary(&self) -> String {
        format!(
            "NVDEC诊断 packets={} seq_cb={} decode_cb={} display_cb={} display_neg={} \
             display_ignored={} parse_nonzero={} copy_ok={} copy_err={} empty_packets={}",
            self.packets,
            self.sequence_cb,
            self.decode_cb,
            self.display_cb,
            self.display_negative,
            self.display_ignored,
            self.parse_nonzero,
            self.copy_ok,
            self.copy_err,
            self.empty_packets
        )
    }
}

pub use rc_decode_sync::diag::{log_due, LogDue};

/// 画面输出时机。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayMode {
    /// 以 cuvid parser 的 display 回调为准（标准用法；parser 可能为重排压住输出）。
    Parser,
    /// 以解码顺序输出：每包 parse 完成后直接显示本包刚解出的那幅画面，忽略 parser 的 display 回调。
    /// 仅适用于无重排（无 B 帧）的低延迟码流——本项目编码端即如此。
    DecodeOrder,
}

/// 运行期调参（默认值即生产默认；环境变量仅供真机 A/B 排障）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tuning {
    /// `RC_NVDEC_DISPLAY_MODE=parser|decode-order`（默认 decode-order）。
    pub display_mode: DisplayMode,
    /// `RC_NVDEC_EOP=0` 关闭每包 `CUVID_PKT_ENDOFPICTURE`（默认开）。
    pub end_of_picture: bool,
    /// `RC_NVDEC_CTX_SYNC=0` 关闭 map 前的 `cuCtxSynchronize`（默认开）。
    pub ctx_sync: bool,
    /// `RC_NVDEC_DISPLAY_DELAY=n` 覆盖 `ulMaxDisplayDelay`（默认 0）。
    pub max_display_delay: u32,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            display_mode: DisplayMode::DecodeOrder,
            end_of_picture: true,
            ctx_sync: true,
            max_display_delay: 0,
        }
    }
}

impl Tuning {
    /// 从环境变量读取。
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// 从任意键值查找函数读取（便于测试）。无法识别的值保持默认。
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let mut t = Self::default();
        if let Some(v) = get("RC_NVDEC_DISPLAY_MODE") {
            match v.trim().to_ascii_lowercase().as_str() {
                "parser" => t.display_mode = DisplayMode::Parser,
                "decode-order" | "decode_order" => t.display_mode = DisplayMode::DecodeOrder,
                _ => {}
            }
        }
        if let Some(v) = get("RC_NVDEC_EOP") {
            if let Some(b) = parse_bool(&v) {
                t.end_of_picture = b;
            }
        }
        if let Some(v) = get("RC_NVDEC_CTX_SYNC") {
            if let Some(b) = parse_bool(&v) {
                t.ctx_sync = b;
            }
        }
        if let Some(v) = get("RC_NVDEC_DISPLAY_DELAY") {
            if let Ok(n) = v.trim().parse::<u32>() {
                t.max_display_delay = n.min(16);
            }
        }
        t
    }
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// 单调递增的包时间戳（1 起；`CUVID_PKT_TIMESTAMP` 下透传给 parser，永不为 0）。
#[derive(Debug, Default)]
pub struct PacketClock(i64);

impl PacketClock {
    /// 取下一个时间戳。
    pub fn advance(&mut self) -> i64 {
        self.0 = self.0.wrapping_add(1);
        if self.0 <= 0 {
            self.0 = 1;
        }
        self.0
    }
}

/// 解码顺序模式下“本包刚解出的画面”。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pending {
    /// `CUVIDPICPARAMS::CurrPicIdx`。
    pub picture_index: i32,
    /// 帧编码（非场图）。
    pub progressive: bool,
    /// 场序（仅场图有意义）。
    pub top_field_first: bool,
}

/// 先校验包长上限（`<= u32::MAX`），再经 [`SyncGate::admit`] 准入。
///
/// 与 VPL / AMF 一致：若遇到超过 4 GiB 的非法包，在 `admit` 之前直接报错，
/// 绝不提前清除 `waiting_keyframe`。
pub fn admit_payload(gate: &mut SyncGate, is_idr: bool, data_len: usize) -> Result<(u32, Admit)> {
    let payload_size =
        u32::try_from(data_len).map_err(|_| Error::InvalidFrame("码流包超过 4 GiB".into()))?;
    let admit = gate.admit(is_idr, data_len == 0);
    Ok((payload_size, admit))
}

/// 记录 `PictureDecode` 回调刚解出的待显画面。
///
/// 在 [`DisplayMode::DecodeOrder`] 模式下，若同一包内多次触发 `PictureDecode` 导致覆写了
/// 本包先前尚未展示的画面，返回 `true`（调用方计入丢帧数）。
pub fn record_pending(slot: &mut Option<Pending>, mode: DisplayMode, next: Pending) -> bool {
    let overwritten = slot.replace(next).is_some();
    mode == DisplayMode::DecodeOrder && overwritten
}

/// 将回调阶段累计的丢弃数（输出队列溢出 / `DecodeOrder` 待显覆写）归零并合并进 [`SyncGate`]。
pub fn flush_cb_drops(gate: &mut SyncGate, dropped_in_cb: &mut u64) {
    let n = std::mem::take(dropped_in_cb);
    if n > 0 {
        gate.note_orphans(usize::try_from(n).unwrap_or(usize::MAX));
    }
}

/// `cuvidParseVideoData` 正常返回后的同步收口决策。
///
/// 1. 先把 `dropped_in_cb` 合并进 `gate` 并归零；
/// 2. 若 parser 尚未建出 `CUvideodecoder`（`!decoder_initialized`，例如收到不完整/损坏的首个 IDR），
///    强制维持不变量 **`!initialized => waiting_keyframe == true`** 与 `NeedKeyframe` 双置位契约：
///    调用 `gate.fail(out)` 清队列、置等待关键帧，返回 `(Verdict::NeedKeyframe, cleared)`，
///    彻底杜绝后续 P 帧被放行而永久黑屏；
/// 3. 否则交由 `gate.finish(out)` 产出唯一裁决。
pub fn finalize_parse_output<T>(
    gate: &mut SyncGate,
    out: &mut OutputQueue<T>,
    decoder_initialized: bool,
    dropped_in_cb: &mut u64,
) -> (Verdict<T>, usize) {
    flush_cb_drops(gate, dropped_in_cb);
    if !decoder_initialized {
        let cleared = gate.fail(out);
        debug_assert!(gate.waiting_keyframe());
        return (Verdict::NeedKeyframe, cleared);
    }
    gate.finish(out)
}

#[cfg(test)]
#[path = "diag_tests.rs"]
mod tests;
