use super::*;

#[test]
fn clamp_dirty_rect_normalizes_and_discards_empty_rects() {
    let r = clamp_dirty_rect(
        RECT {
            left: -10,
            top: 20,
            right: 2000,
            bottom: 500,
        },
        1920,
        1080,
    )
    .expect("valid rect");
    assert_eq!(
        r,
        DirtyRectWire {
            x: 0,
            y: 20,
            width: 1920,
            height: 480
        }
    );

    assert!(clamp_dirty_rect(
        RECT {
            left: 100,
            top: 100,
            right: 100,
            bottom: 200
        },
        1920,
        1080
    )
    .is_none());
    assert!(clamp_dirty_rect(
        RECT {
            left: 300,
            top: 300,
            right: 200,
            bottom: 400
        },
        1920,
        1080
    )
    .is_none());
}
