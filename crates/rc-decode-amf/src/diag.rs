//! AMD AMF 解码诊断计数器与调参开关（纯逻辑，无平台依赖，可在任意平台单测）。
//!
//! 计数器只在 `decode()` 线程上改写，使用普通无锁整型即可。

pub use rc_decode_sync::diag::{log_due, LogDue};

use crate::abi_dec::{AMF_VIDEO_DECODER_MODE_LOW_LATENCY, AMF_VIDEO_DECODER_MODE_REGULAR};

/// AMD AMF 解码诊断计数。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AmfCounters {
    /// 准入后送入 AMF 解码路径的包数。
    pub packets: u64,
    /// `AMFComponent::SubmitInput` 调用总次数（含重试与 `AMF_REPEAT` 的 `NULL` 续交）。
    pub submit_calls: u64,
    /// `AMF_INPUT_FULL` / `AMF_DECODER_NO_FREE_SURFACES` 抽帧重试次数。
    pub input_full_retries: u64,
    /// `AMFComponent::QueryOutput` 返回 `AMF_REPEAT`（或空输出）yield 重试次数。
    pub query_repeats: u64,
    /// 同步等待超限（触发 `Flush` + `NeedKeyframe`）次数。
    pub sync_timeouts: u64,
    /// 分辨率变化次数（`AMF_RESOLUTION_CHANGED` / `AMF_RESOLUTION_UPDATED`）。
    pub res_changes: u64,
    /// `AMFSurface` 提取并拷入纹理环成功次数。
    pub copy_ok: u64,
    /// `AMFSurface` 提取或拷入纹理环失败次数。
    pub copy_err: u64,
}

impl AmfCounters {
    /// 汇总行（固定前缀便于真机/日志检索：`AMF诊断 packets=`）。
    pub fn summary(&self) -> String {
        format!(
            "AMF诊断 packets={} submit_calls={} input_full_retries={} query_repeats={} \
             sync_timeouts={} res_changes={} copy_ok={} copy_err={}",
            self.packets,
            self.submit_calls,
            self.input_full_retries,
            self.query_repeats,
            self.sync_timeouts,
            self.res_changes,
            self.copy_ok,
            self.copy_err,
        )
    }
}

/// 运行期调参（默认值即生产默认；环境变量仅供 A/B 排障）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmfTuning {
    /// `RC_AMF_LOW_LATENCY=0` 关闭低延迟重排模式（默认开：`LOW_LATENCY`；关：`REGULAR`）。
    pub low_latency: bool,
}

impl Default for AmfTuning {
    fn default() -> Self {
        Self { low_latency: true }
    }
}

impl AmfTuning {
    /// 从进程环境变量读取（`RC_AMF_LOW_LATENCY`）。
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// 从任意键值查找函数读取（便于单测）；无法识别的值保持默认。
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let mut t = Self::default();
        if let Some(v) = get("RC_AMF_LOW_LATENCY") {
            if let Some(b) = parse_bool(&v) {
                t.low_latency = b;
            }
        }
        t
    }

    /// 对应的 `AMF_VIDEO_DECODER_REORDER_MODE` 属性值。
    pub const fn reorder_mode(self) -> i64 {
        if self.low_latency {
            AMF_VIDEO_DECODER_MODE_LOW_LATENCY
        } else {
            AMF_VIDEO_DECODER_MODE_REGULAR
        }
    }
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
#[path = "diag_tests.rs"]
mod tests;
