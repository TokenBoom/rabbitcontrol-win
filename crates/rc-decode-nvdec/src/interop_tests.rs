use super::*;

fn d(width: usize, height: usize, channels: u32) -> ArrayDesc {
    ArrayDesc {
        width,
        height,
        format: 1,
        channels,
    }
}

fn layout(w: u32, h: u32, coded_h: u32, l: u32, t: u32) -> SourceLayout {
    SourceLayout {
        pitch: 2048,
        surface_height: ceil_even(coded_h),
        crop_left: l,
        crop_top: t,
        width: w,
        height: h,
    }
}

#[test]
fn expected_descriptors_for_y_and_uv() {
    assert_eq!(expected_desc(Plane::Y, 1920, 1080), d(1920, 1080, 1));
    assert_eq!(expected_desc(Plane::Uv, 1920, 1080), d(960, 540, 2));
}

#[test]
fn check_plane_desc_accepts_match_and_rejects_garbage() {
    assert!(check_plane_desc(Plane::Y, &d(1920, 1080, 1), 1920, 1080).is_ok());
    assert!(check_plane_desc(Plane::Uv, &d(960, 540, 2), 1920, 1080).is_ok());
    // UV 数组给成 1 通道 / 把 Y 当 UV / 旧 NV12 高数组都应拒绝。
    assert!(check_plane_desc(Plane::Uv, &d(960, 540, 1), 1920, 1080).is_err());
    assert!(check_plane_desc(Plane::Uv, &d(1920, 1080, 1), 1920, 1080).is_err());
    assert!(check_plane_desc(Plane::Y, &d(1920, 1620, 1), 1920, 1080).is_err());
    let mut bad = d(1920, 1080, 1);
    bad.format = 0x02;
    let msg = check_plane_desc(Plane::Y, &bad, 1920, 1080).unwrap_err();
    assert!(msg.contains("format") && msg.contains("不支持"), "{msg}");
}

#[test]
fn uv_plane_starts_after_even_coded_height_not_visible_height() {
    // 1080p：coded 1088，可见 1080。UV 起点必须是 pitch*1088。
    let ops = plan_copies(&layout(1920, 1080, 1088, 0, 0)).unwrap();
    assert_eq!(
        ops[0],
        CopyOp {
            plane: Plane::Y,
            src_offset: 0,
            width_bytes: 1920,
            rows: 1080
        }
    );
    assert_eq!(
        ops[1],
        CopyOp {
            plane: Plane::Uv,
            src_offset: 2048 * 1088,
            width_bytes: 1920,
            rows: 540
        }
    );
}

#[test]
fn one_y_copy_and_one_uv_copy_even_when_contiguous() {
    let ops = plan_copies(&layout(1280, 720, 720, 0, 0)).unwrap();
    assert_eq!((ops[0].plane, ops[0].rows), (Plane::Y, 720));
    assert_eq!((ops[1].plane, ops[1].rows), (Plane::Uv, 360));
    assert_eq!(ops[1].src_offset, 2048 * 720);
}

#[test]
fn crop_offsets_luma_and_chroma_consistently() {
    let ops = plan_copies(&layout(1000, 600, 800, 8, 4)).unwrap();
    assert_eq!(ops[0].src_offset, 4 * 2048 + 8);
    // 色度：表面 800 行之后，再下移 top/2 = 2 行，左移 8 字节（每 UV 对 2 字节 = 2 像素）。
    assert_eq!(ops[1].src_offset, 800 * 2048 + 2 * 2048 + 8);
}

#[test]
fn rejects_odd_and_out_of_range() {
    assert!(plan_copies(&layout(1919, 1080, 1088, 0, 0)).is_err());
    assert!(plan_copies(&layout(1920, 1080, 1088, 1, 0)).is_err());
    assert!(plan_copies(&layout(2048, 1080, 1088, 8, 0)).is_err());
    assert!(plan_copies(&layout(1920, 1080, 1088, 0, 12)).is_err());
}

#[test]
fn visible_rect_rounds_to_even_and_validates() {
    assert_eq!(
        visible_rect(0, 0, 1920, 1080, 1920, 1088),
        Ok((0, 0, 1920, 1080))
    );
    assert_eq!(
        visible_rect(1, 1, 1921, 1081, 1928, 1088),
        Ok((0, 0, 1920, 1080))
    );
    assert_eq!(
        visible_rect(0, 0, 1919, 1079, 1920, 1080),
        Ok((0, 0, 1918, 1078))
    );
    assert!(visible_rect(0, 0, 0, 10, 1920, 1080).is_err());
    assert!(visible_rect(0, 0, 2000, 1080, 1920, 1088).is_err());
    assert!(visible_rect(-1, 0, 10, 10, 1920, 1088).is_err());
}

#[test]
fn ceil_even_works() {
    assert_eq!(ceil_even(1080), 1080);
    assert_eq!(ceil_even(1081), 1082);
    assert_eq!(ceil_even(1), 2);
}
