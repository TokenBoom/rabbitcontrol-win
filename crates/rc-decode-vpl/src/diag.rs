//! oneVPL 解码诊断计数器与调参开关（纯逻辑，无平台依赖，可在任意平台单测）。
//!
//! 计数器只在 `decode()` 线程上改写，使用普通无锁整型即可。

pub use rc_decode_sync::diag::{log_due, LogDue};

/// oneVPL 解码诊断计数。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VplCounters {
    /// 准入后送入 oneVPL 解码路径的包数。
    pub packets: u64,
    /// `MFXVideoDECODE_DecodeHeader` 返回 `MFX_ERR_MORE_DATA` 的次数。
    pub header_more_data: u64,
    /// `MFXVideoDECODE_DecodeFrameAsync` 调用次数。
    pub decode_calls: u64,
    /// `MFX_ERR_MORE_SURFACE` / `MFX_ERR_REALLOC_SURFACE` 次数。
    pub more_surface: u64,
    /// `MFX_WRN_DEVICE_BUSY`（含 `MFX_WRN_ALLOC_TIMEOUT_EXPIRED`）yield 重试次数。
    pub device_busy_retries: u64,
    /// `MFXVideoCORE_SyncOperation` 100 ms 超时（`MFX_WRN_IN_EXECUTION`）次数。
    pub sync_timeouts: u64,
    /// `GetNativeHandle` + 纹理环拷贝成功次数。
    pub copy_ok: u64,
    /// `GetNativeHandle` / 纹理环拷贝失败次数。
    pub copy_err: u64,
    /// 码流参数变化次数（`MFX_WRN_VIDEO_PARAM_CHANGED` / `MFX_ERR_INCOMPATIBLE_VIDEO_PARAM`）。
    pub params_changed: u64,
}

impl VplCounters {
    /// 汇总行（固定格式，便于真机复测 grep：`VPL诊断 packets=`）。
    pub fn summary(&self) -> String {
        format!(
            "VPL诊断 packets={} header_more_data={} decode_calls={} more_surface={} \
             device_busy_retries={} sync_timeouts={} copy_ok={} copy_err={} params_changed={}",
            self.packets,
            self.header_more_data,
            self.decode_calls,
            self.more_surface,
            self.device_busy_retries,
            self.sync_timeouts,
            self.copy_ok,
            self.copy_err,
            self.params_changed,
        )
    }
}

/// 运行期调参（默认值即生产默认；环境变量仅供真机 A/B 排障）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VplTuning {
    /// `RC_VPL_DECODED_ORDER=0` 关闭 `mfx.DecodedOrder=1`（默认开；仅对 AVC/HEVC 生效）。
    pub decoded_order: bool,
}

impl Default for VplTuning {
    fn default() -> Self {
        Self {
            decoded_order: true,
        }
    }
}

impl VplTuning {
    /// 从进程环境变量读取。
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// 从任意键值查找函数读取（便于单测）；无法识别的值保持默认。
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let mut t = Self::default();
        if let Some(v) = get("RC_VPL_DECODED_ORDER") {
            if let Some(b) = parse_bool(&v) {
                t.decoded_order = b;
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

#[cfg(test)]
#[path = "diag_tests.rs"]
mod tests;
