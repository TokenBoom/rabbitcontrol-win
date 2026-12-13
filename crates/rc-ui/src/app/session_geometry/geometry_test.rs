//! S2 UI 几何换算外置单元测试：验证 `normalize_pointer_with_geometry` 与 `normalize_panel_pointer` 及渲染器视口比特一致。

use rc_render_win::panel::{
    normalize_panel_pointer, LetterboxViewport, PanelGeometry, PanelSample,
};

use super::normalize_pointer_with_geometry;

#[test]
fn ui_pointer_normalization_matches_renderer_viewport_and_core_bit_for_bit() {
    let cases = [
        (
            (1534.0 / 1.25, 904.0 / 1.25),
            (1.25f32, 1.25f32),
            (1648u32, 1072u32),
        ),
        ((800.0, 480.0), (1.25, 1.25), (1648, 1072)),
        ((1280.0, 720.0), (1.0, 1.0), (1920, 1080)),
        ((983.5, 617.75), (1.5, 1.5), (1648, 1072)),
        ((720.0, 1280.0), (1.75, 1.75), (1080, 1920)),
        ((641.0, 361.0), (2.0, 2.0), (3840, 2160)),
        ((1416.8, 896.8), (1.25, 1.5), (1648, 1072)),
    ];
    for &((lw, lh), (sx, sy), video) in &cases {
        let geom = PanelGeometry::from_sample(PanelSample {
            logical_w: lw,
            logical_h: lh,
            scale_x: sx,
            scale_y: sy,
        })
        .expect("valid panel geometry");
        let vp = LetterboxViewport::compute(geom.physical_size, video);
        for &i in &[0.0f64, 0.1, 0.3, 0.5, 0.7, 1.0] {
            for &j in &[0.0f64, 0.1, 0.3, 0.5, 0.7, 1.0] {
                let dip_x = (f64::from(vp.top_left_x) + f64::from(vp.width) * i)
                    * f64::from(geom.matrix.m11);
                let dip_y = (f64::from(vp.top_left_y) + f64::from(vp.height) * j)
                    * f64::from(geom.matrix.m22);
                let ui_norm =
                    normalize_pointer_with_geometry(dip_x, dip_y, geom, Some(video)).unwrap();
                let render_norm = normalize_panel_pointer(dip_x, dip_y, geom, Some(video)).unwrap();
                assert_eq!(ui_norm, render_norm);
                let err_x = ((f64::from(ui_norm.0) / 65535.0) - i).abs() * f64::from(video.0);
                let err_y = ((f64::from(ui_norm.1) / 65535.0) - j).abs() * f64::from(video.1);
                assert!(err_x <= 1.0 && err_y <= 1.0, "err=({err_x}, {err_y})");
            }
        }
    }
}

#[test]
fn non_finite_pointer_coordinates_return_none() {
    let geom = PanelGeometry::from_sample(PanelSample {
        logical_w: 1280.0,
        logical_h: 720.0,
        scale_x: 1.25,
        scale_y: 1.25,
    })
    .unwrap();
    assert_eq!(
        normalize_pointer_with_geometry(f64::NAN, 100.0, geom, Some((1920, 1080))),
        None
    );
    assert_eq!(
        normalize_pointer_with_geometry(100.0, f64::INFINITY, geom, Some((1920, 1080))),
        None
    );
}
