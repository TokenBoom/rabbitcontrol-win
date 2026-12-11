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
