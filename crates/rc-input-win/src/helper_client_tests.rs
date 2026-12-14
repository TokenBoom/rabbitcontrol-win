use super::*;

#[test]
fn to_helper_event_maps_all_variants_and_skips_sync() {
    assert_eq!(
        to_helper_event(&InputEvent::MouseMove { x: 10, y: 20 }),
        Some(HelperInputEvent::MouseMove { x: 10, y: 20 })
    );
    assert_eq!(
        to_helper_event(&InputEvent::MouseButton {
            button: MouseButton::X2,
            pressed: true,
        }),
        Some(HelperInputEvent::MouseButton {
            button: 4,
            pressed: true,
        })
    );
    assert_eq!(
        to_helper_event(&InputEvent::MouseWheel {
            delta: -2,
            horizontal: true,
        }),
        Some(HelperInputEvent::MouseWheel {
            delta: -2,
            horizontal: true,
        })
    );
    assert_eq!(
        to_helper_event(&InputEvent::MouseWheelPixel { dx: 12, dy: -24 }),
        Some(HelperInputEvent::MouseWheelPixel { dx: 12, dy: -24 })
    );
    assert_eq!(
        to_helper_event(&InputEvent::Key {
            scancode: 0xE053,
            pressed: true,
            modifiers: 0,
        }),
        Some(HelperInputEvent::Key {
            scancode: 0xE053,
            pressed: true,
        })
    );
    assert_eq!(to_helper_event(&InputEvent::Sync), None);
}

#[test]
fn mouse_button_masks_are_distinct_bits() {
    let all = [
        MouseButton::Left,
        MouseButton::Right,
        MouseButton::Middle,
        MouseButton::X1,
        MouseButton::X2,
    ];
    let mut combined = 0u8;
    for btn in all {
        let bit = mouse_button_mask(btn);
        assert_eq!(bit.count_ones(), 1);
        assert_eq!(combined & bit, 0);
        combined |= bit;
    }
    assert_eq!(combined, 0b1_1111);
}

#[test]
fn validate_bounds_response_rejects_error_and_unexpected_variants() {
    assert!(HelperInputClient::validate_bounds_response(DesktopResponse::Ok).is_ok());
    assert!(
        HelperInputClient::validate_bounds_response(DesktopResponse::Error {
            message: "invalid bounds".into(),
        })
        .is_err()
    );
    assert!(
        HelperInputClient::validate_bounds_response(DesktopResponse::LockState {
            caps: false,
            num: false,
            scroll: false,
        })
        .is_err()
    );
}

#[test]
fn filtered_pixel_wheel_roundtrips_through_helper_ipc_without_cross_axis_revival() {
    let cases = [
        InputEvent::MouseWheelPixel { dx: 0, dy: -40 },
        InputEvent::MouseWheelPixel { dx: 24, dy: 0 },
        InputEvent::MouseWheelPixel { dx: 8, dy: -8 },
        InputEvent::MouseWheelPixel {
            dx: i16::MIN,
            dy: i16::MAX,
        },
    ];
    let helper_events: Vec<HelperInputEvent> = cases
        .iter()
        .map(|ev| to_helper_event(ev).expect("pixel wheel maps to helper event"))
        .collect();
    let encoded = encode_input_events(&helper_events);
    let decoded =
        rc_appcore::desktop_ipc::decode_input_events(&encoded).expect("decode helper events");
    assert_eq!(decoded, helper_events);
}
