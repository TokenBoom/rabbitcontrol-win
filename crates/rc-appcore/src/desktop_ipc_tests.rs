use super::*;

#[test]
fn desktop_pipe_name_embeds_session_id() {
    assert_eq!(desktop_pipe_name(1), r"\\.\pipe\rabbitcontrol-desktop-s1");
    assert_eq!(desktop_pipe_name(2), r"\\.\pipe\rabbitcontrol-desktop-s2");
}

#[test]
fn request_and_response_round_trip_all_variants() {
    let reqs = [
        DesktopRequest::CaptureStart {
            display_id: 0,
            client_adapter_luid: 0x0000_0001_0000_ABCD,
            shows_cursor: true,
            force_shm: false,
        },
        DesktopRequest::AcquireFrame { timeout_ms: 16 },
        DesktopRequest::CaptureStop,
        DesktopRequest::SetScreenBounds {
            origin_x: -1920,
            origin_y: 0,
            width: 2560,
            height: 1440,
        },
        DesktopRequest::InjectEvents {
            wire_bytes: encode_input_events(&[
                HelperInputEvent::MouseMove { x: 1000, y: 2000 },
                HelperInputEvent::MouseButton {
                    button: 0,
                    pressed: true,
                },
            ]),
            lock_gate: LockScreenGate::WinlogonLocked,
        },
        DesktopRequest::InjectUnicode {
            text: "密码123!".to_string(),
            lock_gate: LockScreenGate::WinlogonLocked,
        },
        DesktopRequest::SyncLockState {
            caps: Some(true),
            num: None,
            scroll: Some(false),
        },
        DesktopRequest::WakeDisplayNudge,
    ];
    for req in &reqs {
        let raw = encode_request(req).expect("encode request");
        let parsed = decode_request(&raw).expect("decode request");
        assert_eq!(&parsed, req);
    }

    let resps = [
        DesktopResponse::SurfaceReady {
            generation: 7,
            width: 2560,
            height: 1440,
            mode: SurfaceMode::NtHandles {
                handles: [0x100, 0x104, 0x108],
            },
        },
        DesktopResponse::SurfaceReady {
            generation: 8,
            width: 1920,
            height: 1080,
            mode: SurfaceMode::CrossGpuShm {
                mapping_handle: 0x200,
                size_bytes: 1920 * 1080 * 4,
            },
        },
        DesktopResponse::Frame {
            generation: 7,
            slot_idx: 2,
            width: 2560,
            height: 1440,
            desktop_updated: true,
            pointer_visible: true,
            pointer_x: 512,
            pointer_y: 384,
            cursor_shape: Some(CursorShapeWire {
                shape_id: 42,
                width: 2,
                height: 2,
                hotspot_x: 0,
                hotspot_y: 0,
                bgra: vec![255; 16],
            }),
            desktop_is_default: false,
            dirty_rects: vec![DirtyRectWire {
                x: 10,
                y: 20,
                width: 300,
                height: 200,
            }],
        },
        DesktopResponse::Timeout {
            desktop_is_default: false,
        },
        DesktopResponse::AccessLost,
        DesktopResponse::Ok,
        DesktopResponse::LockScreenCleared,
        DesktopResponse::WinlogonNotReady,
        DesktopResponse::LockState {
            caps: true,
            num: true,
            scroll: false,
        },
        DesktopResponse::Error {
            message: "access denied".to_string(),
        },
    ];
    for resp in &resps {
        let raw = encode_response(resp).expect("encode response");
        let parsed = decode_response(&raw).expect("decode response");
        assert_eq!(&parsed, resp);
    }
}

#[test]
fn input_events_wire_codec_round_trips_and_rejects_malformed() {
    let batch = vec![
        HelperInputEvent::MouseMove { x: 0, y: 65535 },
        HelperInputEvent::MouseButton {
            button: 4,
            pressed: false,
        },
        HelperInputEvent::MouseWheel {
            delta: -3,
            horizontal: true,
        },
        HelperInputEvent::MouseWheelPixel { dx: -120, dy: 240 },
        HelperInputEvent::Key {
            scancode: 0xE053,
            pressed: true,
        },
    ];
    let bytes = encode_input_events(&batch);
    let decoded = decode_input_events(&bytes).expect("decode valid batch");
    assert_eq!(decoded, batch);

    // 截断、未知标签、非法按钮、非法布尔均必须拒绝
    assert!(decode_input_events(&[1, 0, 1]).is_err());
    assert!(decode_input_events(&[0xFF]).is_err());
    assert!(decode_input_events(&[2, 5, 1]).is_err());
    assert!(decode_input_events(&[2, 0, 2]).is_err());
}

#[test]
fn shm_and_cursor_validation_enforces_strict_bounds() {
    assert_eq!(
        validate_shm_dimensions(2560, 1440, 2560 * 1440 * 4).expect("valid 1440p"),
        2560 * 1440 * 4
    );
    assert!(validate_shm_dimensions(0, 1080, 0).is_err());
    assert!(validate_shm_dimensions(8193, 1080, 8193 * 1080 * 4).is_err());
    assert!(validate_shm_dimensions(1920, 1080, 100).is_err());

    let valid_cursor = CursorShapeWire {
        shape_id: 1,
        width: 32,
        height: 32,
        hotspot_x: 1,
        hotspot_y: 1,
        bgra: vec![0; 32 * 32 * 4],
    };
    assert!(valid_cursor.validate().is_ok());

    let mut bad_len = valid_cursor.clone();
    bad_len.bgra.pop();
    assert!(bad_len.validate().is_err());

    let bad_dim = CursorShapeWire {
        shape_id: 2,
        width: 257,
        height: 32,
        hotspot_x: 0,
        hotspot_y: 0,
        bgra: vec![0; 257 * 32 * 4],
    };
    assert!(bad_dim.validate().is_err());
}

#[test]
fn legacy_inject_json_without_lock_gate_defaults_to_none() {
    let legacy_events = br#"{"op":"inject_events","wire_bytes":[1,2,3]}"#;
    let parsed_events = decode_request(legacy_events).expect("decode legacy inject_events");
    assert_eq!(
        parsed_events,
        DesktopRequest::InjectEvents {
            wire_bytes: vec![1, 2, 3],
            lock_gate: LockScreenGate::None,
        }
    );

    let legacy_unicode = br#"{"op":"inject_unicode","text":"hi"}"#;
    let parsed_unicode = decode_request(legacy_unicode).expect("decode legacy inject_unicode");
    assert_eq!(
        parsed_unicode,
        DesktopRequest::InjectUnicode {
            text: "hi".to_string(),
            lock_gate: LockScreenGate::None,
        }
    );
}
