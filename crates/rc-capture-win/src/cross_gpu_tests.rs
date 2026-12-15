use super::copy_rows_2d;

#[test]
fn copy_rows_2d_handles_matching_and_padded_pitches() {
    // 1. 紧凑行跨距（pitch == row_bytes）
    let src = [1u8, 2, 3, 4, 5, 6, 7, 8];
    let mut dst = [0u8; 8];
    unsafe {
        copy_rows_2d(src.as_ptr(), 4, dst.as_mut_ptr(), 4, 4, 2);
    }
    assert_eq!(dst, src);

    // 2. 不同行对齐跨距（例如采集卡 8 字节对齐，编码卡 12 字节对齐，每行有效 4 字节）
    let padded_src = [
        10u8, 11, 12, 13, 0xAA, 0xAA, 0xAA, 0xAA, // row 0 + padding
        20, 21, 22, 23, 0xBB, 0xBB, 0xBB, 0xBB, // row 1 + padding
        30, 31, 32, 33, 0xCC, 0xCC, 0xCC, 0xCC, // row 2 + padding
    ];
    let mut padded_dst = [0xFFu8; 36];
    unsafe {
        copy_rows_2d(padded_src.as_ptr(), 8, padded_dst.as_mut_ptr(), 12, 4, 3);
    }
    assert_eq!(&padded_dst[0..4], &[10, 11, 12, 13]);
    assert_eq!(&padded_dst[4..12], &[0xFF; 8]);
    assert_eq!(&padded_dst[12..16], &[20, 21, 22, 23]);
    assert_eq!(&padded_dst[24..28], &[30, 31, 32, 33]);
}

#[test]
fn copy_rows_2d_ignores_zero_dimensions() {
    let src = [1u8, 2, 3, 4];
    let mut dst = [9u8; 4];
    unsafe {
        copy_rows_2d(src.as_ptr(), 4, dst.as_mut_ptr(), 4, 0, 1);
        copy_rows_2d(src.as_ptr(), 4, dst.as_mut_ptr(), 4, 4, 0);
    }
    assert_eq!(dst, [9u8; 4]);
}
