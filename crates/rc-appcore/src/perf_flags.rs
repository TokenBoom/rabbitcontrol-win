//! 性能优化功能开关与环境变量覆盖解析。

use serde::{Deserialize, Serialize};

/// 呈现模式偏好。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PresentModePref {
    /// 自动探测：硬件支持时启用 tearing，否则使用垂直同步。
    #[default]
    Auto,
    /// 强制垂直同步。
    Vsync,
    /// 优先允许 tearing。
    Tearing,
}

/// 采集色彩转换后端偏好。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CscBackendPref {
    /// 使用 D3D11 视频处理器。
    #[default]
    Vp,
    /// 使用 HLSL 着色器转换并叠加光标。
    Shader,
}

/// 视频编码后端偏好（环境变量 `RC_ENCODER`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EncoderBackendPref {
    /// 按当前 GPU 适配器厂商自动路由（NVENC / Intel oneVPL / AMD AMF，兜底 MF）。
    #[default]
    Auto,
    /// 强制 NVIDIA NVENC 原生编码后端。
    Nvenc,
    /// 强制 Intel oneVPL 原生编码后端。
    Vpl,
    /// 强制 AMD AMF 原生编码后端。
    Amf,
    /// 强制回退 Media Foundation 编码后端（灰度 A/B 对照用）。
    Mf,
}

/// 运行期性能功能开关集合（支持本地偏好与环境变量覆盖）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PerfFlags {
    /// 呈现模式偏好（环境变量 `RC_PRESENT_MODE`）。
    pub present_mode: PresentModePref,
    /// 全屏时启用独立顶层 HWND 沉浸窗口（环境变量 `RC_IMMERSIVE_HWND`）。
    pub immersive_hwnd: bool,
    /// 沉浸模式下使用 Raw Input 采集鼠键（环境变量 `RC_RAW_INPUT`）。
    pub raw_input: bool,
    /// 采集色彩转换后端（环境变量 `RC_CSC`）。
    pub csc_backend: CscBackendPref,
    /// 播放端启用 WASAPI 低延迟共享流（环境变量 `RC_AUDIO_LOW_LATENCY`）。
    pub audio_low_latency: bool,
    /// 视频编码后端偏好（环境变量 `RC_ENCODER`）。
    pub encoder_backend: EncoderBackendPref,
}

impl Default for PerfFlags {
    fn default() -> Self {
        Self {
            present_mode: PresentModePref::Auto,
            immersive_hwnd: true,
            raw_input: true,
            csc_backend: CscBackendPref::Vp,
            audio_low_latency: true,
            encoder_backend: EncoderBackendPref::Auto,
        }
    }
}

impl PerfFlags {
    /// 从环境变量读取性能开关配置（未设置或非法值保持默认）。
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// 以基础配置为底，叠加环境变量覆盖。
    pub fn with_env_overrides(self) -> Self {
        self.apply_lookup(|key| std::env::var(key).ok())
    }

    /// 导出当前开关状态摘要，供诊断日志记录。
    pub fn diagnostic_summary(&self) -> String {
        format!(
            "present={:?} immersive_hwnd={} raw_input={} csc={:?} audio_low_latency={} encoder={:?}",
            self.present_mode,
            self.immersive_hwnd,
            self.raw_input,
            self.csc_backend,
            self.audio_low_latency,
            self.encoder_backend
        )
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        Self::default().apply_lookup(lookup)
    }

    fn apply_lookup(mut self, lookup: impl Fn(&str) -> Option<String>) -> Self {
        if let Some(val) = lookup("RC_PRESENT_MODE") {
            match val.trim().to_ascii_lowercase().as_str() {
                "auto" => self.present_mode = PresentModePref::Auto,
                "vsync" => self.present_mode = PresentModePref::Vsync,
                "tearing" => self.present_mode = PresentModePref::Tearing,
                _ => {}
            }
        }
        if let Some(val) = lookup("RC_IMMERSIVE_HWND").and_then(|s| parse_bool(&s)) {
            self.immersive_hwnd = val;
        }
        if let Some(val) = lookup("RC_RAW_INPUT").and_then(|s| parse_bool(&s)) {
            self.raw_input = val;
        }
        if let Some(val) = lookup("RC_CSC") {
            match val.trim().to_ascii_lowercase().as_str() {
                "vp" => self.csc_backend = CscBackendPref::Vp,
                "shader" => self.csc_backend = CscBackendPref::Shader,
                _ => {}
            }
        }
        if let Some(val) = lookup("RC_AUDIO_LOW_LATENCY").and_then(|s| parse_bool(&s)) {
            self.audio_low_latency = val;
        }
        if let Some(val) = lookup("RC_ENCODER") {
            match val.trim().to_ascii_lowercase().as_str() {
                "auto" => self.encoder_backend = EncoderBackendPref::Auto,
                "nvenc" => self.encoder_backend = EncoderBackendPref::Nvenc,
                "vpl" | "onevpl" | "qsv" | "intel" => {
                    self.encoder_backend = EncoderBackendPref::Vpl
                }
                "amf" | "amd" => self.encoder_backend = EncoderBackendPref::Amf,
                "mf" | "mediafoundation" => self.encoder_backend = EncoderBackendPref::Mf,
                _ => {}
            }
        }
        self
    }
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_expected_baseline() {
        let flags = PerfFlags::from_lookup(|_| None);
        assert_eq!(flags.present_mode, PresentModePref::Auto);
        assert!(flags.immersive_hwnd);
        assert!(flags.raw_input);
        assert_eq!(flags.csc_backend, CscBackendPref::Vp);
        assert!(flags.audio_low_latency);
        assert_eq!(flags.encoder_backend, EncoderBackendPref::Auto);
    }

    #[test]
    fn env_overrides_parse_valid_and_ignore_invalid_values() {
        let flags = PerfFlags::from_lookup(|key| match key {
            "RC_PRESENT_MODE" => Some(" VSYNC ".into()),
            "RC_IMMERSIVE_HWND" => Some("off".into()),
            "RC_RAW_INPUT" => Some("0".into()),
            "RC_CSC" => Some("shader".into()),
            "RC_AUDIO_LOW_LATENCY" => Some("false".into()),
            "RC_ENCODER" => Some(" nvenc ".into()),
            _ => None,
        });
        assert_eq!(flags.present_mode, PresentModePref::Vsync);
        assert!(!flags.immersive_hwnd);
        assert!(!flags.raw_input);
        assert_eq!(flags.csc_backend, CscBackendPref::Shader);
        assert!(!flags.audio_low_latency);
        assert_eq!(flags.encoder_backend, EncoderBackendPref::Nvenc);

        let fallback = PerfFlags::from_lookup(|key| match key {
            "RC_PRESENT_MODE" => Some("unknown".into()),
            "RC_IMMERSIVE_HWND" => Some("maybe".into()),
            "RC_CSC" => Some("cuda".into()),
            "RC_ENCODER" => Some("bogus".into()),
            _ => None,
        });
        assert_eq!(fallback, PerfFlags::default());
        assert!(fallback.diagnostic_summary().contains("present=Auto"));
        assert!(fallback.diagnostic_summary().contains("encoder=Auto"));
    }
}
