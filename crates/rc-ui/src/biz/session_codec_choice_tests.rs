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
fn codec_menu_always_exposes_four_stable_entries_with_honest_reasons() {
    let q = QualityState {
        codec: Some("hevc".into()),
        codec_choice: Some(sample_snapshot()),
        ..Default::default()
    };
    let entries = build_codec_menu_entries(&q);
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[0].choice, None);
    assert!(entries[0].checked);
    assert_eq!(entries[1].choice, Some(StreamCodec::Av1));
    assert!(!entries[1].enabled);
    assert_eq!(entries[1].subtitle.as_deref(), Some("被控端缺少硬编"));
    assert_eq!(entries[2].choice, Some(StreamCodec::Hevc));
    assert!(entries[2].enabled);
    assert_eq!(entries[2].subtitle.as_deref(), Some("硬件加速 · 推荐"));
    assert_eq!(entries[3].choice, Some(StreamCodec::H264));
    assert!(entries[3].enabled);
    assert_eq!(entries[3].subtitle.as_deref(), Some("硬件加速"));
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
