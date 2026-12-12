//! 诊断计数器与调参开关（纯逻辑，无 CUDA 依赖，可在任意平台单测）。
//!
//! 计数器只在 decode 线程上被改写（回调与 `decode()` 同线程），故用普通整数即可。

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

/// 日志频率：前 10 个包逐包 info；之后每 100 个包一条 debug。
#[derive(Debug, PartialEq, Eq)]
pub enum LogDue {
    /// `tracing::info!`
    Info,
    /// `tracing::debug!`
    Debug,
    /// 不打印。
    No,
}

/// 第 `packets` 个包（从 1 起）是否需要汇总日志。
pub fn log_due(packets: u64) -> LogDue {
    if packets == 0 {
        LogDue::No
    } else if packets <= 10 {
        LogDue::Info
    } else if packets.is_multiple_of(100) {
        LogDue::Debug
    } else {
        LogDue::No
    }
}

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

#[cfg(test)]
#[path = "diag_tests.rs"]
mod tests;
