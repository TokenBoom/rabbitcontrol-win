//! Windows 会话端 `codec_choice_v1` 菜单模型、诚实硬件加速标签与两阶段反馈文案（纯逻辑，GUI-free）。
//!
//! - 菜单只展示 3 项具体视频编码格式（AV1 / HEVC (H.265) / H.264），**无「自动选择」条目**；
//! - 自动协商命中哪项就直接勾选并展示哪项；不支持双端硬编/硬解的格式禁止选中并移到列表末尾，
//!   可用组与禁用组内均严格按 `AV1 > HEVC > H.264` 展示；
//! - 严禁将裸 `"d3d11"` / `"mf"` / `"videotoolbox"` / `"metal"` 字符串伪报为 `"硬解"`；
//! - 仅当 `CodecChoiceSnapshot` 报告 `VerifiedHardware` 时显示 `"硬编"` / `"硬解"`，
//!   `DeclaredHardware` / `Unverified` 显示 `"编码未确认"` / `"解码未确认"`。

use rc_client_core::display_ctrl::{CodecChoiceMode, StreamCodec};
use rc_client_core::session_bridge::{CodecChoiceSnapshot, CodecChoiceUiState, CodecOptionStatus};
use rc_pipeline::{CodecAccelerationEvidence, CodecRestrictionReason, CodecSupportState};

use crate::biz::session::QualityState;

/// 视频编码菜单条目（共 3 项，不含「自动选择」）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecMenuEntry {
    /// 稳定目标编码格式标识（不依赖动态列表下标）。
    pub choice: StreamCodec,
    /// 主展示名称（`"AV1"` / `"HEVC (H.265)"` / `"H.264"`）。
    pub label: String,
    /// 右侧或副标题状态（硬件加速 / 不可用原因等）。
    pub subtitle: Option<String>,
    /// 当前是否勾选（自动到哪项就勾选哪项；不可用禁用项不勾选）。
    pub checked: bool,
    /// 当前是否允许用户点击选中（仅双端支持硬编+硬解时为 `true`）。
    pub enabled: bool,
}

fn is_hw_side_ready(support: CodecSupportState, accel: CodecAccelerationEvidence) -> bool {
    support == CodecSupportState::Supported
        && matches!(
            accel,
            CodecAccelerationEvidence::VerifiedHardware
                | CodecAccelerationEvidence::DeclaredHardware
        )
}

/// 规范化编码名称为展示文案。
pub fn format_codec_display_name(codec: StreamCodec) -> &'static str {
    match codec {
        StreamCodec::Av1 => "AV1",
        StreamCodec::Hevc => "HEVC (H.265)",
        StreamCodec::H264 => "H.264",
    }
}

/// 将受限原因格式化为中文短说明（结合双端硬编/硬解证据精确区分「被控端不支持硬编 / 本机不支持硬解 / 双端不支持硬编/硬解」）。
pub fn format_restriction_reason(
    reason: CodecRestrictionReason,
    opt: Option<&CodecOptionStatus>,
) -> Option<&'static str> {
    if reason == CodecRestrictionReason::NoImplementation {
        if let Some(o) = opt {
            let host_hw = is_hw_side_ready(o.host_support, o.host_acceleration);
            let client_hw = is_hw_side_ready(o.client_support, o.client_acceleration);
            return Some(match (host_hw, client_hw) {
                (false, true) => "被控端不支持硬编",
                (true, false) => "本机不支持硬解",
                (false, false) => "双端不支持硬编/硬解",
                (true, true) => "不支持硬编/硬解",
            });
        }
        return Some("不支持硬编/硬解");
    }
    match reason {
        CodecRestrictionReason::None | CodecRestrictionReason::LowPerformance => None,
        CodecRestrictionReason::NoImplementation => Some("不支持硬编/硬解"),
        CodecRestrictionReason::HardwareDisabled => Some("已关闭硬件加速"),
        CodecRestrictionReason::ProtocolUnsupported => Some("对端版本不支持"),
        CodecRestrictionReason::ResolutionExceeded => Some("超出硬件分辨率上限"),
        CodecRestrictionReason::Probing => Some("正在检测硬件能力…"),
        CodecRestrictionReason::UnknownCapability => Some("硬件能力未确认"),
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
        StreamCodec::Av1 => "优先推荐",
        StreamCodec::Hevc => "高效编码",
        StreamCodec::H264 => "通用兼容",
    };
    let Some(o) = opt else {
        return default_badge.to_string();
    };
    if !o.selectable {
        return format_restriction_reason(o.reason, Some(o))
            .unwrap_or("不支持硬编/硬解")
            .to_string();
    }
    if o.reason == CodecRestrictionReason::RuntimeFailed {
        return "上次失败 · 可重试".to_string();
    }
    let both_hw = is_hw_side_ready(o.host_support, o.host_acceleration)
        && is_hw_side_ready(o.client_support, o.client_acceleration);
    if both_hw {
        "硬件加速".to_string()
    } else {
        default_badge.to_string()
    }
}

/// 构造视频编码菜单（无「自动选择」项）：
/// - 自动协商或手动切换生效到哪项就直接勾选哪项；
/// - 不支持硬编或硬解的格式禁止选中并移到列表最后；
/// - 剩余可用项（以及末尾禁用项组内）严格按 `AV1 > HEVC > H.264` 排序展示。
pub fn build_codec_menu_entries(quality: &QualityState) -> Vec<CodecMenuEntry> {
    let snap = quality.codec_choice.as_ref();
    // 两阶段出画保护：PendingFrame 且尚未确认出画时保持旧已确认格式，绝不提前勾选 host_actual_codec；
    // Unavailable 态下不勾选任何项。
    let active_codec = match snap {
        Some(s) if s.switch_state == CodecChoiceUiState::Unavailable => None,
        Some(s) if s.switch_state == CodecChoiceUiState::PendingFrame => s
            .client_rendered_codec
            .or_else(|| quality.codec.as_deref().and_then(StreamCodec::parse_lossy)),
        Some(s) if s.switch_state == CodecChoiceUiState::Fallback => Some(s.host_actual_codec),
        Some(s) => Some(s.client_rendered_codec.unwrap_or(s.host_actual_codec)),
        None => quality.codec.as_deref().and_then(StreamCodec::parse_lossy),
    };

    let mut out = Vec::with_capacity(3);
    for codec in [StreamCodec::Av1, StreamCodec::Hevc, StreamCodec::H264] {
        let opt = snap.and_then(|s| s.options.iter().find(|o| o.codec == codec));
        let enabled = match opt {
            Some(o) => o.selectable,
            None => match codec {
                StreamCodec::H264 => true,
                StreamCodec::Hevc => {
                    quality.client_supports_hevc
                        && quality.supported_codecs.iter().any(|s| s == "hevc")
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
            None => "不支持硬编/硬解".to_string(),
        };
        out.push(CodecMenuEntry {
            choice: codec,
            label: format_codec_display_name(codec).to_string(),
            subtitle: Some(subtitle),
            checked: enabled && active_codec == Some(codec),
            enabled,
        });
    }
    // 稳定分区：可用项排前（AV1 > HEVC > H.264），不支持硬编/硬解的禁用项移到列表最后。
    out.sort_by_key(|e| !e.enabled);
    out
}

/// 生成编码菜单底部的实时切换/回退/检测/软兜底状态提示（先判切换/错误态，避免 probing 遮蔽真实报错）。
pub fn format_codec_choice_status_hint(snap: &CodecChoiceSnapshot) -> Option<String> {
    let actual =
        format_codec_display_name(snap.client_rendered_codec.unwrap_or(snap.host_actual_codec));
    let desired = snap
        .desired_codec
        .map(format_codec_display_name)
        .unwrap_or(actual);
    match snap.switch_state {
        CodecChoiceUiState::PendingHost => Some(format!("正在请求被控端切换至 {desired}…")),
        CodecChoiceUiState::PendingFrame => Some(format!(
            "被控端已切换至 {}，等待本机出画确认…",
            format_codec_display_name(snap.host_actual_codec)
        )),
        CodecChoiceUiState::Fallback => {
            // 运行中自动回退：回退 IDR 尚未出画前 client_rendered_codec 仍指旧失败格式，
            // 目标格式必须取权威的 host_actual_codec，避免误报「已回退至旧失败格式」。
            let fallback_target = format_codec_display_name(snap.host_actual_codec);
            let reason = format_restriction_reason(snap.last_reason, None);
            Some(match reason {
                Some(r) => format!("已回退至 {fallback_target}（{r}）"),
                None => format!("已回退至 {fallback_target}"),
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
            } else if (!snap.options.is_empty() && snap.options.iter().all(|o| !o.selectable))
                || snap.host_acceleration == CodecAccelerationEvidence::Software
                || snap.client_acceleration == CodecAccelerationEvidence::Software
            {
                Some(format!("当前使用 {actual}（软件兼容模式）"))
            } else {
                None
            }
        }
    }
}

/// 为两阶段终态切换生成去重键与 Toast 文本（非终态返回 `None`）。
pub fn format_codec_choice_toast(snap: &CodecChoiceSnapshot) -> Option<(String, String)> {
    // Fallback / Confirmed 的去重键不绑定 client_rendered_codec（暂停/恢复瞬态 null <-> codec 不连弹两次 Toast）。
    let key = match snap.switch_state {
        CodecChoiceUiState::Fallback => {
            format!(
                "Fallback|{:?}|{:?}",
                snap.host_actual_codec, snap.last_reason
            )
        }
        CodecChoiceUiState::Confirmed => format!(
            "Confirmed|{:?}|{:?}|{:?}",
            snap.desired_mode, snap.desired_codec, snap.host_actual_codec
        ),
        _ => format!(
            "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
            snap.switch_state,
            snap.desired_mode,
            snap.desired_codec,
            snap.host_actual_codec,
            snap.client_rendered_codec,
            snap.last_reason
        ),
    };
    let actual =
        format_codec_display_name(snap.client_rendered_codec.unwrap_or(snap.host_actual_codec));
    let msg = match snap.switch_state {
        CodecChoiceUiState::Confirmed => match snap.desired_mode {
            CodecChoiceMode::Manual => format!("已确认切换至 {actual}"),
            CodecChoiceMode::Auto => return None,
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
///
/// 若在途线程正在等待或执行 IPC 时又收到新的切卡/重检通知，在短临界区内以最新 `rev_before` 合并排队，
/// 线程完成本轮 IPC 后在同一临界区内原子消费或释放 `in_flight`，杜绝丢通知与过期 `target_rev` 竞态。
pub fn notify_host_agent_reload_media_caps_async(rev_before: u64) {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    // 诊断覆盖模式（如 RC_DECODER=mf / RC_ENCODER=mf）绝不触发后台正常代理重载缓存，避免跨进程状态扰动。
    if !rc_platform_win::media_caps::is_default_production_routing() {
        return;
    }

    struct ReloadCoalesceState {
        in_flight: bool,
        pending_rev: Option<u64>,
    }

    static STATE: Mutex<ReloadCoalesceState> = Mutex::new(ReloadCoalesceState {
        in_flight: false,
        pending_rev: None,
    });

    {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if guard.in_flight {
            guard.pending_rev = Some(match guard.pending_rev {
                Some(prev) => prev.max(rev_before),
                None => rev_before,
            });
            return;
        }
        guard.in_flight = true;
        guard.pending_rev = None;
    }

    let spawned = std::thread::Builder::new()
        .name("rc-win-reprobe-ipc".to_string())
        .spawn(move || {
            struct PanicResetGuard {
                armed: bool,
            }
            impl Drop for PanicResetGuard {
                fn drop(&mut self) {
                    if self.armed {
                        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
                        guard.in_flight = false;
                        guard.pending_rev = None;
                    }
                }
            }
            let mut panic_guard = PanicResetGuard { armed: true };
            let mut target_rev = rev_before;
            loop {
                // 阶段 1：等待异步 session_loop 消费 TriggerCodecReprobe 进入探测或推进 revision。
                let start_deadline = Instant::now() + Duration::from_millis(600);
                while !rc_client_core::codec_selector::is_default_hardware_caps_probe_in_flight()
                    && rc_client_core::codec_selector::default_hardware_caps_revision()
                        == target_rev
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
                let _ = rc_appcore::agent_ipc::call(
                    &rc_appcore::agent_ipc::Request::ReloadMediaCaps,
                    500,
                );
                let next_rev = {
                    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(rev) = guard.pending_rev.take() {
                        Some(rev)
                    } else {
                        guard.in_flight = false;
                        panic_guard.armed = false;
                        None
                    }
                };
                match next_rev {
                    Some(rev) => target_rev = rev,
                    None => break,
                }
            }
        });
    if spawned.is_err() {
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        guard.in_flight = false;
        guard.pending_rev = None;
    }
}

#[cfg(test)]
#[path = "session_codec_choice_tests.rs"]
mod tests;
