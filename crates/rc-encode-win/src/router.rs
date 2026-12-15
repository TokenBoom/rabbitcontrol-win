//! Windows 编码后端路由决策与能力缓存隔离代次。

/// Windows 编解码能力探测缓存代次指纹。
///
/// 当编码/解码默认路由策略、双方向独立选卡指纹或硬件能力探测口径发生重大变更时递增此标签，
/// 防止老版本 `hardware-caps-cache.json` / `hardware-caps-win-v5.json` 残留旧能力表污染协商。
pub const WIN_ENCODER_CACHE_EPOCH: &str = "win-caps-v6";

/// NVIDIA PCI Vendor ID。
pub const VENDOR_NVIDIA: u32 = 0x10DE;
/// Intel PCI Vendor ID。
pub const VENDOR_INTEL: u32 = 0x8086;
/// AMD PCI Vendor ID。
pub const VENDOR_AMD: u32 = 0x1002;

/// 用户或环境变量指定的编码后端偏好（与 `rc_appcore::perf_flags::EncoderBackendPref` 一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EncoderBackendChoice {
    /// 按当前 GPU 适配器厂商自动路由（原厂优先，MF 兜底）。
    #[default]
    Auto,
    /// 强制 NVIDIA NVENC。
    Nvenc,
    /// 强制 Intel oneVPL。
    Vpl,
    /// 强制 AMD AMF。
    Amf,
    /// 强制回退 Media Foundation（灰度 A/B 对照用）。
    Mf,
}

impl EncoderBackendChoice {
    /// 解析字符串偏好（大小写不敏感，与 `rc-appcore::perf_flags` 保持一致）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "nvenc" => Some(Self::Nvenc),
            "vpl" | "onevpl" | "qsv" | "intel" => Some(Self::Vpl),
            "amf" | "amd" => Some(Self::Amf),
            "mf" | "mediafoundation" => Some(Self::Mf),
            _ => None,
        }
    }

    /// 从 `RC_ENCODER` 环境变量读取编码后端偏好（未设置或非法值返回 `Auto`）。
    pub fn from_env() -> Self {
        std::env::var("RC_ENCODER")
            .ok()
            .and_then(|v| Self::parse(&v))
            .unwrap_or(Self::Auto)
    }
}

/// 实际可执行的编码后端类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    /// NVIDIA NVENC 原生编码后端。
    Nvenc,
    /// Intel oneVPL 原生编码后端。
    Vpl,
    /// AMD AMF 原生编码后端。
    Amf,
    /// Media Foundation（硬件/软件兜底与灰度对照）。
    MediaFoundation,
}

impl BackendKind {
    /// 规范短名（供 `PlatformMediaProvider::create_encoder` 诊断与 HUD 展示）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nvenc => "nvenc",
            Self::Vpl => "onevpl",
            Self::Amf => "amf",
            Self::MediaFoundation => "mediafoundation",
        }
    }
}

/// 根据共享 D3D11 设备的 `vendor_id` 与运行期偏好，返回确定性的候选后端尝试顺序。
///
/// - 显式指定某后端时**只返回该后端**（用于 A/B 基准与故障隔离，不静默偷换）；
/// - `Auto` 模式下优先当前主显示 GPU 对应的原厂 SDK，最后以 Media Foundation 兜底。
pub fn select_backend_order(vendor_id: u32, pref: EncoderBackendChoice) -> Vec<BackendKind> {
    match pref {
        EncoderBackendChoice::Nvenc => vec![BackendKind::Nvenc],
        EncoderBackendChoice::Vpl => vec![BackendKind::Vpl],
        EncoderBackendChoice::Amf => vec![BackendKind::Amf],
        EncoderBackendChoice::Mf => vec![BackendKind::MediaFoundation],
        EncoderBackendChoice::Auto => match vendor_id {
            VENDOR_NVIDIA => vec![BackendKind::Nvenc, BackendKind::MediaFoundation],
            VENDOR_INTEL => vec![BackendKind::Vpl, BackendKind::MediaFoundation],
            VENDOR_AMD => vec![BackendKind::Amf, BackendKind::MediaFoundation],
            _ => vec![BackendKind::MediaFoundation],
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_routes_by_adapter_vendor_with_mf_fallback() {
        assert_eq!(
            select_backend_order(VENDOR_NVIDIA, EncoderBackendChoice::Auto),
            vec![BackendKind::Nvenc, BackendKind::MediaFoundation]
        );
        assert_eq!(
            select_backend_order(VENDOR_INTEL, EncoderBackendChoice::Auto),
            vec![BackendKind::Vpl, BackendKind::MediaFoundation]
        );
        assert_eq!(
            select_backend_order(VENDOR_AMD, EncoderBackendChoice::Auto),
            vec![BackendKind::Amf, BackendKind::MediaFoundation]
        );
        assert_eq!(
            select_backend_order(0x1414, EncoderBackendChoice::Auto),
            vec![BackendKind::MediaFoundation]
        );
    }

    #[test]
    fn explicit_choice_never_silently_switches_backend() {
        assert_eq!(
            select_backend_order(VENDOR_INTEL, EncoderBackendChoice::Nvenc),
            vec![BackendKind::Nvenc]
        );
        assert_eq!(
            select_backend_order(VENDOR_NVIDIA, EncoderBackendChoice::Mf),
            vec![BackendKind::MediaFoundation]
        );
    }

    #[test]
    fn parse_handles_aliases_and_rejects_unknown() {
        assert_eq!(
            EncoderBackendChoice::parse(" auto "),
            Some(EncoderBackendChoice::Auto)
        );
        assert_eq!(
            EncoderBackendChoice::parse("NVENC"),
            Some(EncoderBackendChoice::Nvenc)
        );
        assert_eq!(
            EncoderBackendChoice::parse("qsv"),
            Some(EncoderBackendChoice::Vpl)
        );
        assert_eq!(
            EncoderBackendChoice::parse("onevpl"),
            Some(EncoderBackendChoice::Vpl)
        );
        assert_eq!(
            EncoderBackendChoice::parse("amd"),
            Some(EncoderBackendChoice::Amf)
        );
        assert_eq!(
            EncoderBackendChoice::parse("MediaFoundation"),
            Some(EncoderBackendChoice::Mf)
        );
        assert_eq!(EncoderBackendChoice::parse("ffmpeg"), None);
    }
}
