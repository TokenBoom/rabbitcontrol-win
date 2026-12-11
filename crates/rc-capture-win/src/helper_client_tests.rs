use super::*;

#[test]
fn dirty_wires_to_change_preserves_three_state_semantics() {
    assert_eq!(dirty_wires_to_change(&[], false), Change::Known(Vec::new()));
    assert_eq!(dirty_wires_to_change(&[], true), Change::Unknown);
    assert_eq!(
        dirty_wires_to_change(
            &[DirtyRectWire {
                x: 4,
                y: 8,
                width: 100,
                height: 50
            }],
            true
        ),
        Change::Known(vec![Rect {
            x: 4,
            y: 8,
            width: 100,
            height: 50
        }])
    );
}

#[test]
fn default_arrow_cursor_image_is_valid_16x16_bgra() {
    let img = default_arrow_cursor_image();
    assert_eq!(img.width, 16);
    assert_eq!(img.height, 16);
    assert_eq!(img.bgra.len(), 16 * 16 * 4);
    // 左上角 (0, 0) 为不透明黑边，(15, 0) 为完全透明背景
    assert_eq!(&img.bgra[0..4], &[0, 0, 0, 255]);
    assert_eq!(&img.bgra[15 * 4..16 * 4], &[0, 0, 0, 0]);
}
