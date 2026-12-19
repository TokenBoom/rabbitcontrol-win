use super::*;
use rc_render::cursor::cursor_rect;

#[test]
fn cursor_params_maps_top_left_and_bottom_right_to_d3d11_ndc() {
    let rect = cursor_rect((16, 16), (0, 0), (0, 0), (160, 80)).expect("visible rect");
    let params = cursor_params_for_rect(&rect, (160, 80));
    assert!((params.ndc_rect[0] - (-1.0)).abs() < 1e-5);
    assert!((params.ndc_rect[1] - 1.0).abs() < 1e-5);
    assert!((params.ndc_rect[2] - (-0.8)).abs() < 1e-5);
    assert!((params.ndc_rect[3] - 0.6).abs() < 1e-5);
    assert_eq!(params.uv_rect, [0.0, 0.0, 1.0, 1.0]);
}

#[test]
fn cursor_params_preserves_clipped_uv_subrect() {
    // 光标左半边越出左边界：x=[-8, 8) 裁剪为 [0, 8)，u0 必须从 0.5 起算
    let rect = cursor_rect((16, 16), (8, 8), (0, 8), (100, 100)).expect("clipped rect");
    let params = cursor_params_for_rect(&rect, (100, 100));
    assert!((params.ndc_rect[0] - (-1.0)).abs() < 1e-5);
    assert!((params.uv_rect[0] - 0.5).abs() < 1e-5);
    assert!((params.uv_rect[2] - 1.0).abs() < 1e-5);
    assert_eq!(std::mem::size_of::<CursorParams>(), 32);
}
