use rc_client_core::display_ctrl::{CodecChoiceMode, StreamCodec};
use rc_client_core::session_bridge::{CodecChoiceSnapshot, CodecChoiceUiState, CodecOptionStatus};
use rc_pipeline::{CodecAccelerationEvidence, CodecRestrictionReason, CodecSupportState};

use super::*;

fn sample_snapshot() -> CodecChoiceSnapshot {
    CodecChoiceSnapshot {
        v1_active: true,
        probing: false,
        desired_mode: CodecChoiceMode::Auto,
        desired_codec: None,
        host_actual_codec: StreamCodec::Hevc,
        client_rendered_codec: Some(StreamCodec::Hevc),
        host_acceleration: CodecAccelerationEvidence::VerifiedHardware,
        host_backend: Some("nvenc".into()),
        client_acceleration: CodecAccelerationEvidence::Unverified,
        client_backend: Some("mediafoundation".into()),
        switch_state: CodecChoiceUiState::Idle,
        last_reason: CodecRestrictionReason::None,
        options: vec![
            CodecOptionStatus {
                codec: StreamCodec::Av1,
                selectable: false,
                recommended: false,
                can_retry: false,
                host_support: CodecSupportState::Unsupported,
                client_support: CodecSupportState::Supported,
                host_acceleration: CodecAccelerationEvidence::Unverified,
                client_acceleration: CodecAccelerationEvidence::VerifiedHardware,
                reason: CodecRestrictionReason::NoImplementation,
            },
            CodecOptionStatus {
                codec: StreamCodec::Hevc,
                selectable: true,
                recommended: true,
                can_retry: false,
                host_support: CodecSupportState::Supported,
                client_support: CodecSupportState::Supported,
                host_acceleration: CodecAccelerationEvidence::VerifiedHardware,
                client_acceleration: CodecAccelerationEvidence::VerifiedHardware,
                reason: CodecRestrictionReason::None,
            },
            CodecOptionStatus {
                codec: StreamCodec::H264,
                selectable: true,
                recommended: false,
                can_retry: false,
                host_support: CodecSupportState::Supported,
                client_support: CodecSupportState::Supported,
                host_acceleration: CodecAccelerationEvidence::VerifiedHardware,
                client_acceleration: CodecAccelerationEvidence::VerifiedHardware,
                reason: CodecRestrictionReason::None,
            },
        ],
    }
}

#[test]
fn codec_menu_omits_auto_checks_active_and_sinks_unsupported_to_bottom() {
    let q = QualityState {
        codec: Some("hevc".into()),
        codec_choice: Some(sample_snapshot()),
        ..Default::default()
    };
    let entries = build_codec_menu_entries(&q);
    // 无「自动选择」项，仅 3 个具体编码格式；不支持硬编的 AV1 禁止选中并沉底，剩余按 HEVC > H.264 展示。
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].choice, StreamCodec::Hevc);
    assert!(entries[0].enabled);
    assert!(entries[0].checked, "自动协商到 HEVC 时应直接勾选 HEVC");
    assert_eq!(entries[0].subtitle.as_deref(), Some("硬件加速"));

    assert_eq!(entries[1].choice, StreamCodec::H264);
    assert!(entries[1].enabled);
    assert!(!entries[1].checked);
    assert_eq!(entries[1].subtitle.as_deref(), Some("硬件加速"));

    assert_eq!(entries[2].choice, StreamCodec::Av1);
    assert!(!entries[2].enabled);
    assert!(!entries[2].checked);
    assert_eq!(entries[2].subtitle.as_deref(), Some("被控端不支持硬编"));
}

#[test]
fn codec_menu_all_disabled_software_fallback_shows_compat_hint() {
    let mut snap = sample_snapshot();
    snap.host_actual_codec = StreamCodec::H264;
    snap.client_rendered_codec = Some(StreamCodec::H264);
    snap.host_acceleration = CodecAccelerationEvidence::Software;
    snap.client_acceleration = CodecAccelerationEvidence::Software;
    for opt in &mut snap.options {
        opt.selectable = false;
        opt.recommended = false;
        opt.host_support = CodecSupportState::Unsupported;
        opt.client_support = CodecSupportState::Unsupported;
        opt.host_acceleration = CodecAccelerationEvidence::Software;
        opt.client_acceleration = CodecAccelerationEvidence::Software;
        opt.reason = CodecRestrictionReason::NoImplementation;
    }
    let q = QualityState {
        codec: Some("h264".into()),
        codec_choice: Some(snap.clone()),
        ..Default::default()
    };
    let entries = build_codec_menu_entries(&q);
    assert_eq!(
        entries.iter().map(|e| e.choice).collect::<Vec<_>>(),
        vec![StreamCodec::Av1, StreamCodec::Hevc, StreamCodec::H264]
    );
    assert!(entries.iter().all(|e| !e.enabled && !e.checked));
    assert_eq!(entries[0].subtitle.as_deref(), Some("双端不支持硬编/硬解"));
    assert_eq!(
        format_codec_choice_status_hint(&snap).as_deref(),
        Some("当前使用 H.264（软件兼容模式）")
    );
}

#[test]
fn hw_codec_label_never_fabricates_hardware_from_generic_strings_or_unverified_evidence() {
    assert_eq!(
        format_hw_codec_label_with_choice(Some(true), "mf+d3d11", None),
        "硬编/--"
    );
    assert_eq!(
        format_hw_codec_label_with_choice(Some(true), "nvdec+d3d11", None),
        "硬编/硬解"
    );
    assert_eq!(
        format_hw_codec_label_with_choice(Some(true), "onevpl+d3d11", None),
        "硬编/硬解"
    );
    assert_eq!(
        format_hw_codec_label_with_choice(Some(false), "fake(降级)", None),
        "软编/软解"
    );
    let mut snap = sample_snapshot();
    assert_eq!(
        format_hw_codec_label_with_choice(Some(true), "mf+d3d11", Some(&snap)),
        "硬编/解码未确认"
    );
    snap.client_acceleration = CodecAccelerationEvidence::VerifiedHardware;
    assert_eq!(
        format_hw_codec_label_with_choice(Some(true), "mf+d3d11", Some(&snap)),
        "硬编/硬解"
    );
    snap.client_acceleration = CodecAccelerationEvidence::Software;
    assert_eq!(
        format_hw_codec_label_with_choice(Some(true), "mf+d3d11", Some(&snap)),
        "硬编/软解"
    );
}

#[test]
fn status_hint_prioritizes_failure_states_over_probing() {
    let mut snap = sample_snapshot();
    snap.probing = true;
    snap.switch_state = CodecChoiceUiState::Fallback;
    snap.last_reason = CodecRestrictionReason::DecoderInitFailed;
    let hint = format_codec_choice_status_hint(&snap).expect("fallback hint");
    assert!(hint.contains("本机解码初始化失败"), "{hint}");
    assert!(!hint.contains("正在后台检测"), "{hint}");
}

#[test]
fn pending_frame_and_unavailable_never_precheck_unconfirmed_codec() {
    // 1) PendingFrame 且已有已出画旧格式 HEVC，目标切 AV1：勾选保持在 HEVC 不提前跳 AV1
    let mut snap = sample_snapshot();
    snap.options[0].selectable = true;
    snap.options[0].host_support = CodecSupportState::Supported;
    snap.options[0].host_acceleration = CodecAccelerationEvidence::VerifiedHardware;
    snap.options[0].reason = CodecRestrictionReason::None;
    snap.desired_mode = CodecChoiceMode::Manual;
    snap.desired_codec = Some(StreamCodec::Av1);
    snap.host_actual_codec = StreamCodec::Av1;
    snap.client_rendered_codec = Some(StreamCodec::Hevc);
    snap.switch_state = CodecChoiceUiState::PendingFrame;
    let q = QualityState {
        codec: Some("hevc".into()),
        codec_choice: Some(snap.clone()),
        ..Default::default()
    };
    let entries = build_codec_menu_entries(&q);
    assert_eq!(
        entries.iter().find(|e| e.checked).map(|e| e.choice),
        Some(StreamCodec::Hevc)
    );

    // 2) PendingFrame 且 client_rendered_codec == None（首帧/恢复空窗）：保持 quality.codec 而非 host_actual_codec
    let mut snap_none = snap.clone();
    snap_none.client_rendered_codec = None;
    let q_none = QualityState {
        codec: Some("hevc".into()),
        codec_choice: Some(snap_none),
        ..Default::default()
    };
    let entries_none = build_codec_menu_entries(&q_none);
    assert_eq!(
        entries_none.iter().find(|e| e.checked).map(|e| e.choice),
        Some(StreamCodec::Hevc)
    );

    // 3) Unavailable：不勾选任何项
    let mut snap_unav = snap;
    snap_unav.switch_state = CodecChoiceUiState::Unavailable;
    snap_unav.client_rendered_codec = None;
    let q_unav = QualityState {
        codec: Some("hevc".into()),
        codec_choice: Some(snap_unav),
        ..Default::default()
    };
    let entries_unav = build_codec_menu_entries(&q_unav);
    assert!(entries_unav.iter().all(|e| !e.checked));
}

#[test]
fn fallback_reports_host_target_and_deduplicates_toast_across_idr_catchup() {
    let mut snap = sample_snapshot();
    snap.switch_state = CodecChoiceUiState::Fallback;
    snap.host_actual_codec = StreamCodec::Hevc;
    snap.client_rendered_codec = Some(StreamCodec::Av1);
    snap.last_reason = CodecRestrictionReason::DecodeFailed;

    let hint1 = format_codec_choice_status_hint(&snap).expect("fallback hint");
    assert!(
        hint1.contains("HEVC (H.265)"),
        "应报告回退目标 HEVC: {hint1}"
    );
    assert!(!hint1.contains("AV1"), "不得误报回退到失败的 AV1: {hint1}");
    let (key1, msg1) = format_codec_choice_toast(&snap).expect("fallback toast");
    assert!(msg1.contains("HEVC (H.265)"));

    // 随后 HEVC IDR 出画追平，去重键必须完全一致，绝不连弹第二次 Toast
    snap.client_rendered_codec = Some(StreamCodec::Hevc);
    let (key2, _) = format_codec_choice_toast(&snap).expect("fallback toast 2");
    assert_eq!(key1, key2);
}

#[test]
fn confirmed_toast_suppresses_auto_and_mixed_order_preserves_av1_hevc_h264() {
    let mut snap = sample_snapshot();
    snap.switch_state = CodecChoiceUiState::Confirmed;
    snap.desired_mode = CodecChoiceMode::Auto;
    assert!(
        format_codec_choice_toast(&snap).is_none(),
        "自动选型确认不得弹「已切回自动选择」Toast"
    );

    snap.desired_mode = CodecChoiceMode::Manual;
    snap.desired_codec = Some(StreamCodec::Hevc);
    snap.client_rendered_codec = None;
    let (key_paused, msg) = format_codec_choice_toast(&snap).expect("manual confirmed toast");
    assert_eq!(msg, "已确认切换至 HEVC (H.265)");
    // 暂停态确认（client_rendered_codec=None）后切回桌面出画（Some(Hevc)）不得连弹两次 Toast
    snap.client_rendered_codec = Some(StreamCodec::Hevc);
    let (key_resumed, _) = format_codec_choice_toast(&snap).expect("manual confirmed toast 2");
    assert_eq!(key_paused, key_resumed);

    // 混合支持：AV1 可用、HEVC 禁用、H.264 可用 -> [AV1, H.264, HEVC(沉底禁用)]
    snap.options[0].selectable = true;
    snap.options[0].host_support = CodecSupportState::Supported;
    snap.options[0].host_acceleration = CodecAccelerationEvidence::VerifiedHardware;
    snap.options[0].reason = CodecRestrictionReason::None;
    snap.options[1].selectable = false;
    snap.options[1].client_support = CodecSupportState::Unsupported;
    snap.options[1].client_acceleration = CodecAccelerationEvidence::Software;
    snap.options[1].reason = CodecRestrictionReason::NoImplementation;

    let q = QualityState {
        codec: Some("av1".into()),
        codec_choice: Some(snap.clone()),
        ..Default::default()
    };
    let entries = build_codec_menu_entries(&q);
    assert_eq!(
        entries
            .iter()
            .map(|e| (e.choice, e.enabled))
            .collect::<Vec<_>>(),
        vec![
            (StreamCodec::Av1, true),
            (StreamCodec::H264, true),
            (StreamCodec::Hevc, false),
        ]
    );
    assert_eq!(entries[2].subtitle.as_deref(), Some("本机不支持硬解"));

    // 空 options 不得误报软件兼容模式
    snap.options.clear();
    snap.switch_state = CodecChoiceUiState::Idle;
    snap.host_acceleration = CodecAccelerationEvidence::VerifiedHardware;
    snap.client_acceleration = CodecAccelerationEvidence::VerifiedHardware;
    assert!(format_codec_choice_status_hint(&snap).is_none());
}
