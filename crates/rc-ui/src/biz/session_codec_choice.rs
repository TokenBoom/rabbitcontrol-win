//! Windows 会话端 `codec_choice_v1` 菜单模型、诚实硬件加速标签与两阶段反馈文案（纯逻辑，GUI-free）。
//!
//! - 菜单固定展示 4 项：「自动选择」、AV1、HEVC (H.265)、H.264，使用稳定枚举 ID（`Option<StreamCodec>`）
//!   而非脆弱的列表下标，彻底消除旧版列表变化导致的索引错发；
//! - 严禁将裸 `"d3d11"` / `"mf"` / `"videotoolbox"` / `"metal"` 字符串伪报为 `"硬解"`；
//! - 仅当 `CodecChoiceSnapshot` 报告 `VerifiedHardware` 时显示 `"硬编"` / `"硬解"`，
//!   `DeclaredHardware` / `Unverified` 显示 `"编码未确认"` / `"解码未确认"`。

use rc_client_core::display_ctrl::{CodecChoiceMode, StreamCodec};
use rc_client_core::session_bridge::{CodecChoiceSnapshot, CodecChoiceUiState, CodecOptionStatus};
use rc_pipeline::{CodecAccelerationEvidence, CodecRestrictionReason, CodecSupportState};

use crate::biz::session::QualityState;

/// 固定 4 项视频编码菜单条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecMenuEntry {
    /// 稳定目标标识：`None` = 自动选择，`Some(codec)` = 手动指定格式。
    pub choice: Option<StreamCodec>,
    /// 主展示名称（如 `"自动选择"` / `"AV1"` / `"HEVC (H.265)"` / `"H.264"`）。
    pub label: String,
    /// 右侧或副标题状态（推荐 / 不可用原因 / 当前格式等）。
    pub subtitle: Option<String>,
    /// 当前是否勾选。
    pub checked: bool,
    /// 当前是否允许用户点击发起尝试。
    pub enabled: bool,
}

/// 规范化编码名称为展示文案。
pub fn format_codec_display_name(codec: StreamCodec) -> &'static str {
    match codec {
        StreamCodec::Av1 => "AV1",
        StreamCodec::Hevc => "HEVC (H.265)",
        StreamCodec::H264 => "H.264",
    }
}

/// 将受限原因格式化为中文短说明（结合双端支持状态区分「被控端缺少硬编 / 本机缺少硬解」）。
pub fn format_restriction_reason(
    reason: CodecRestrictionReason,
    opt: Option<&CodecOptionStatus>,
) -> Option<&'static str> {
    if reason == CodecRestrictionReason::NoImplementation {
        if let Some(o) = opt {
            if o.host_support == CodecSupportState::Unsupported
                && o.client_support != CodecSupportState::Unsupported
            {
                return Some("被控端缺少硬编");
            }
            if o.client_support == CodecSupportState::Unsupported
                && o.host_support != CodecSupportState::Unsupported
            {
                return Some("本机缺少硬解");
            }
        }
        return Some("缺少硬件实现");
    }
    match reason {
        CodecRestrictionReason::None => None,
        CodecRestrictionReason::NoImplementation => Some("缺少硬件实现"),
        CodecRestrictionReason::HardwareDisabled => Some("已关闭硬件加速"),
        CodecRestrictionReason::ProtocolUnsupported => Some("对端版本不支持"),
        CodecRestrictionReason::ResolutionExceeded => Some("超出硬件分辨率上限"),
        CodecRestrictionReason::Probing => Some("正在检测能力…"),
        CodecRestrictionReason::UnknownCapability => Some("可尝试"),
        CodecRestrictionReason::LowPerformance => Some("性能偏低 · 可尝试"),
        CodecRestrictionReason::RuntimeFailed => Some("上次失败 · 可重试"),
        CodecRestrictionReason::EncoderInitFailed => Some("被控端编码初始化失败"),
        CodecRestrictionReason::DecoderInitFailed => Some("本机解码初始化失败"),
        CodecRestrictionReason::DecodeFailed => Some("本机解码运行失败"),
        CodecRestrictionReason::EncodeFailed => Some("被控端编码运行失败"),
        CodecRestrictionReason::Busy => Some("设备硬件繁忙，请稍后重试"),
        CodecRestrictionReason::InvalidRequest => Some("请求参数无效"),
        CodecRestrictionReason::PeerLegacy => Some("对端为旧版本"),
        CodecRestrictionReason::Unknown => None,
    }
}

fn format_option_subtitle(codec: StreamCodec, opt: Option<&CodecOptionStatus>) -> String {
    let default_badge = match codec {
        StreamCodec::Av1 => "高清省流",
        StreamCodec::Hevc => "高刷推荐",
        StreamCodec::H264 => "兼容优先",
    };
    let Some(o) = opt else {
        return default_badge.to_string();
    };
    if !o.selectable {
        return format_restriction_reason(o.reason, Some(o))
            .unwrap_or("当前不可用")
            .to_string();
    }
    match o.reason {
        CodecRestrictionReason::RuntimeFailed => return "上次失败 · 可重试".to_string(),
        CodecRestrictionReason::LowPerformance => return "性能偏低 · 可尝试".to_string(),
        CodecRestrictionReason::Probing => return "检测中 · 可尝试".to_string(),
        CodecRestrictionReason::UnknownCapability => return "可尝试".to_string(),
        _ => {}
    }
    let both_verified_hw = o.host_acceleration == CodecAccelerationEvidence::VerifiedHardware
        && o.client_acceleration == CodecAccelerationEvidence::VerifiedHardware;
    if both_verified_hw && o.recommended {
        "硬件加速 · 推荐".to_string()
    } else if both_verified_hw {
        "硬件加速".to_string()
    } else if matches!(
        o.host_acceleration,
        CodecAccelerationEvidence::DeclaredHardware | CodecAccelerationEvidence::Unverified
    ) || matches!(
        o.client_acceleration,
        CodecAccelerationEvidence::DeclaredHardware | CodecAccelerationEvidence::Unverified
    ) {
        "硬件未确认".to_string()
    } else {
        default_badge.to_string()
    }
}

/// 构造固定 4 项视频编码菜单：自动选择 / AV1 / HEVC (H.265) / H.264。
pub fn build_codec_menu_entries(quality: &QualityState) -> Vec<CodecMenuEntry> {
    let snap = quality.codec_choice.as_ref();
    let active_codec = snap
        .map(|s| s.client_rendered_codec.unwrap_or(s.host_actual_codec))
        .or_else(|| quality.codec.as_deref().and_then(StreamCodec::parse_lossy));
    let is_auto = snap.is_none_or(|s| s.desired_mode == CodecChoiceMode::Auto);
    let desired_manual = snap.and_then(|s| {
        (s.desired_mode == CodecChoiceMode::Manual)
            .then_some(s.desired_codec.or(active_codec))
            .flatten()
    });

    let mut out = Vec::with_capacity(4);
    out.push(CodecMenuEntry {
        choice: None,
        label: "自动选择".to_string(),
        subtitle: Some(match active_codec {
            Some(c) => format!("当前 {}", format_codec_display_name(c)),
            None => "按设备能力自动匹配".to_string(),
        }),
        checked: is_auto,
        enabled: true,
    });

    for codec in [StreamCodec::Av1, StreamCodec::Hevc, StreamCodec::H264] {
        let opt = snap.and_then(|s| s.options.iter().find(|o| o.codec == codec));
        let enabled = match opt {
            Some(o) => o.selectable,
            None => match codec {
                StreamCodec::H264 => true,
                StreamCodec::Hevc => {
                    quality.supported_codecs.is_empty()
                        || (quality.client_supports_hevc
                            && quality.supported_codecs.iter().any(|s| s == "hevc"))
                }
                StreamCodec::Av1 => {
                    active_codec == Some(StreamCodec::Av1)
                        || (quality.client_supports_av1
                            && quality.supported_codecs.iter().any(|s| s == "av1"))
                }
            },
        };
        let subtitle = match opt {
            Some(o) => format_option_subtitle(codec, Some(o)),
            None if enabled => format_option_subtitle(codec, None),
            None => "当前不可用".to_string(),
        };
        out.push(CodecMenuEntry {
            choice: Some(codec),
            label: format_codec_display_name(codec).to_string(),
            subtitle: Some(subtitle),
            checked: !is_auto && desired_manual == Some(codec),
            enabled,
        });
    }
    out
}

/// 生成编码菜单底部的实时切换/回退/检测状态提示（先判切换/错误态，避免 probing 遮蔽真实报错）。
pub fn format_codec_choice_status_hint(snap: &CodecChoiceSnapshot) -> Option<String> {
    let actual =
        format_codec_display_name(snap.client_rendered_codec.unwrap_or(snap.host_actual_codec));
    let desired = match (snap.desired_mode, snap.desired_codec) {
        (CodecChoiceMode::Manual, Some(c)) => format_codec_display_name(c),
        _ => "自动选择",
    };
    match snap.switch_state {
        CodecChoiceUiState::PendingHost => Some(format!("正在请求被控端切换至 {desired}…")),
        CodecChoiceUiState::PendingFrame => Some(format!(
            "被控端已切换至 {}，等待本机出画确认…",
            format_codec_display_name(snap.host_actual_codec)
        )),
        CodecChoiceUiState::Fallback => {
            let reason = format_restriction_reason(snap.last_reason, None);
            Some(match reason {
                Some(r) => format!("已自动回退至 {actual}（{r}）"),
                None => format!("已自动回退至 {actual}"),
            })
        }
        CodecChoiceUiState::Rejected => {
            let reason = format_restriction_reason(snap.last_reason, None);
            Some(match reason {
                Some(r) => format!("切换未生效：{r}，保持 {actual}"),
                None => format!("切换未生效，保持 {actual}"),
            })
        }
        CodecChoiceUiState::Unavailable => {
            let reason = format_restriction_reason(snap.last_reason, None);
            Some(match reason {
                Some(r) => format!("视频编码通道暂不可用（{r}）"),
                None => "视频编码通道暂不可用".to_string(),
            })
        }
        CodecChoiceUiState::Idle | CodecChoiceUiState::Confirmed => {
            if snap.probing {
                Some(format!("正在后台检测硬件编解码能力…（当前 {actual}）"))
            } else {
                None
            }
        }
    }
}

/// 为两阶段终态切换生成去重键与 Toast 文本（非终态返回 `None`）。
pub fn format_codec_choice_toast(snap: &CodecChoiceSnapshot) -> Option<(String, String)> {
    let key = format!(
        "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
        snap.switch_state,
        snap.desired_mode,
        snap.desired_codec,
        snap.host_actual_codec,
        snap.client_rendered_codec,
        snap.last_reason
    );
    let actual =
        format_codec_display_name(snap.client_rendered_codec.unwrap_or(snap.host_actual_codec));
    let msg = match snap.switch_state {
        CodecChoiceUiState::Confirmed => match snap.desired_mode {
            CodecChoiceMode::Auto => format!("已切回自动选择（当前 {actual}）"),
            CodecChoiceMode::Manual => format!("已确认切换至 {actual}"),
        },
        CodecChoiceUiState::Fallback
        | CodecChoiceUiState::Rejected
        | CodecChoiceUiState::Unavailable => format_codec_choice_status_hint(snap)?,
        CodecChoiceUiState::Idle
        | CodecChoiceUiState::PendingHost
        | CodecChoiceUiState::PendingFrame => return None,
    };
    Some((key, msg))
}

fn format_accel_part(accel: CodecAccelerationEvidence, is_encode: bool) -> &'static str {
    match accel {
        CodecAccelerationEvidence::VerifiedHardware => {
            if is_encode {
                "硬编"
            } else {
                "硬解"
            }
        }
        CodecAccelerationEvidence::Software => {
            if is_encode {
                "软编"
            } else {
                "软解"
            }
        }
        CodecAccelerationEvidence::DeclaredHardware | CodecAccelerationEvidence::Unverified => {
            if is_encode {
                "编码未确认"
            } else {
                "解码未确认"
            }
        }
    }
}

/// 推算诚实的硬编/硬解标签：优先使用结构化 `CodecChoiceSnapshot` 证据；
/// 退回旧字符串时，严禁把裸 `d3d11` / `mf` / `videotoolbox` / `metal` / `hw` 误判为「硬解」。
pub fn format_hw_codec_label_with_choice(
    encoder_hardware: Option<bool>,
    backend: &str,
    snapshot: Option<&CodecChoiceSnapshot>,
) -> String {
    if let Some(snap) = snapshot {
        let enc = format_accel_part(snap.host_acceleration, true);
        let dec = format_accel_part(snap.client_acceleration, false);
        return format!("{enc}/{dec}");
    }
    let enc = match encoder_hardware {
        Some(true) => Some("硬编"),
        Some(false) => Some("软编"),
        None => None,
    };
    let lower = backend.trim().to_ascii_lowercase();
    let dec_hw = if lower.is_empty() || lower == "tools-only" {
        None
    } else if lower.contains("fake")
        || lower.contains("降级")
        || lower.contains("openh264")
        || lower.contains("software")
        || lower.contains("-sw")
        || lower.contains("_sw")
        || lower == "sw"
        || lower.contains("cpu")
    {
        Some(false)
    } else if lower.contains("nvdec")
        || lower.contains("onevpl")
        || lower.contains("amf")
        || lower.contains("vaapi")
        || lower.contains("-hw")
    {
        Some(true)
    } else {
        None
    };
    let dec = match dec_hw {
        Some(true) => Some("硬解"),
        Some(false) => Some("软解"),
        None => None,
    };
    match (enc, dec) {
        (Some(e), Some(d)) => format!("{e}/{d}"),
        (Some(e), None) => format!("{e}/--"),
        (None, Some(d)) => format!("--/{d}"),
        (None, None) => "--".to_string(),
    }
}

/// 单飞异步通知本机后台 `rc-host-agent` 在前台重检落盘后重载硬件编解码能力缓存（防并发风暴、绝不阻塞 UI 线程）。
pub fn notify_host_agent_reload_media_caps_async(rev_before: u64) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    if IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("rc-win-reprobe-ipc".to_string())
        .spawn(move || {
            struct ResetGuard;
            impl Drop for ResetGuard {
                fn drop(&mut self) {
                    IN_FLIGHT.store(false, Ordering::Release);
                }
            }
            let _guard = ResetGuard;
            // 阶段 1：等待异步 session_loop 消费 TriggerCodecReprobe 进入探测或推进 revision。
            let start_deadline = Instant::now() + Duration::from_millis(600);
            while !rc_client_core::codec_selector::is_default_hardware_caps_probe_in_flight()
                && rc_client_core::codec_selector::default_hardware_caps_revision() == rev_before
                && Instant::now() < start_deadline
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            // 阶段 2：等待前台探测写盘完成（与 Core 20s 租约上限对齐）。
            let probe_deadline = Instant::now() + Duration::from_secs(20);
            while rc_client_core::codec_selector::is_default_hardware_caps_probe_in_flight()
                && Instant::now() < probe_deadline
            {
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ =
                rc_appcore::agent_ipc::call(&rc_appcore::agent_ipc::Request::ReloadMediaCaps, 500);
        });
    if spawned.is_err() {
        IN_FLIGHT.store(false, Ordering::Release);
    }
}

#[cfg(test)]
#[path = "session_codec_choice_tests.rs"]
mod tests;
