use super::*;

fn frame_with(tag: u8) -> CpuFrame {
    CpuFrame {
        width: 1,
        height: 1,
        format: PixelFormat::Bgra8,
        stride: 4,
        data: vec![tag; 4],
    }
}

#[test]
fn still_snapshot_is_requested_then_served_then_taken_once() {
    let still = StillSnapshot::default();
    // 会话线程第一次来要：留下请求，这一拍空手回去
    assert!(still.snapshot_still_frame().is_none());
    assert!(still.requested.load(Ordering::Acquire));
    // 采集线程看到请求、取走，抓好放进盒子
    assert!(still.requested.swap(false, Ordering::AcqRel));
    *still.frame.lock().unwrap() = Some(frame_with(7));
    // 会话线程来取：拿到抓好的那张，不重复下请求
    let served = still.snapshot_still_frame().expect("抓好的一张");
    assert_eq!(served.data, vec![7; 4]);
    assert!(!still.requested.load(Ordering::Acquire));
    // 只发一次：再来就是下新请求
    assert!(still.snapshot_still_frame().is_none());
    assert!(still.requested.load(Ordering::Acquire));
}

#[test]
fn a_still_snapshot_goes_stale_when_the_desktop_moves() {
    let still = StillSnapshot::default();
    *still.frame.lock().unwrap() = Some(frame_with(1));
    // 桌面动了：抓好的旧画面作废，不能贴到新画面上
    still.discard();
    assert!(still.snapshot_still_frame().is_none());
}

/// 实机：静止快照的读回（桌面经视频处理器缩到一半、输出 BGRA）。
/// `cargo test -p rc-capture-win still_snapshot -- --ignored --nocapture`
#[test]
#[ignore]
fn still_snapshot_scales_and_reads_back() {
    let [corner, center] = still_snapshot_self_check().expect("自检跑完");
    eprintln!("静止快照自检：四角 {corner:?} / 正中 {center:?}（期望 128 / 255）");
    for (name, pixel, want) in [("四角", corner, 128), ("正中", center, 255)] {
        for channel in pixel {
            assert!(
                (i16::from(channel) - want).abs() <= 2,
                "{name}处 {pixel:?}，期望 {want}"
            );
        }
    }
}

/// 实机：指针叠加的合成（视频处理器第二路输入按 alpha 混）。
/// `cargo test -p rc-capture-win pointer_overlay -- --ignored --nocapture`
#[test]
#[ignore]
fn pointer_overlay_blends_by_alpha() {
    let samples = pointer_overlay_self_check().expect("自检跑完");
    eprintln!(
        "指针叠加自检：桌面 {} / 不透明 {} / 半透明 {} / 全透明 {}（期望 126 / 235 / 181 / 126）",
        samples[0], samples[1], samples[2], samples[3]
    );
    let near = |got: u8, want: i32| (i32::from(got) - want).abs() <= 12;
    assert!(near(samples[0], 126), "桌面处 {}/126", samples[0]);
    assert!(near(samples[1], 235), "不透明处 {}/235", samples[1]);
    assert!(near(samples[2], 181), "半透明处 {}/181", samples[2]);
    assert!(near(samples[3], 126), "全透明处 {}/126", samples[3]);
}

#[test]
fn pointer_placement_scales_and_clips() {
    let full = pointer_placement((32, 32), (4, 4), (100, 60), (320, 180), (320, 180)).unwrap();
    assert_eq!(
        full.dest,
        RECT {
            left: 96,
            top: 56,
            right: 128,
            bottom: 88
        }
    );
    assert_eq!(
        full.source,
        RECT {
            left: 0,
            top: 0,
            right: 32,
            bottom: 32
        }
    );
    // 流缩到一半：指针跟着缩，位置按比例
    let scaled = pointer_placement((32, 32), (4, 4), (100, 60), (320, 180), (160, 90)).unwrap();
    assert_eq!(
        scaled.dest,
        RECT {
            left: 48,
            top: 28,
            right: 64,
            bottom: 44
        }
    );
    assert_eq!(
        scaled.source,
        RECT {
            left: 0,
            top: 0,
            right: 32,
            bottom: 32
        }
    );
    // 伸出左上角：露出来的 30×31 画在 (0,0)，取图区域扣掉画面外的 2 列 1 行
    let corner = pointer_placement((32, 32), (4, 4), (2, 3), (320, 180), (320, 180)).unwrap();
    assert_eq!(
        corner.dest,
        RECT {
            left: 0,
            top: 0,
            right: 30,
            bottom: 31
        }
    );
    assert_eq!(
        corner.source,
        RECT {
            left: 2,
            top: 1,
            right: 32,
            bottom: 32
        }
    );
    // 伸出右下角同理
    let far = pointer_placement((32, 32), (0, 0), (310, 170), (320, 180), (320, 180)).unwrap();
    assert_eq!(
        far.dest,
        RECT {
            left: 310,
            top: 170,
            right: 320,
            bottom: 180
        }
    );
    assert_eq!(
        far.source,
        RECT {
            left: 0,
            top: 0,
            right: 10,
            bottom: 10
        }
    );
    // 整张在画面外
    assert!(pointer_placement((32, 32), (0, 0), (400, 60), (320, 180), (320, 180)).is_none());
    assert!(pointer_placement((32, 32), (0, 0), (-40, 60), (320, 180), (320, 180)).is_none());
}

#[test]
fn negotiated_resolution_is_clamped_to_the_desktop_and_even() {
    let desktop = (3840, 2160);
    assert_eq!(output_size(None, 3840, 2160), desktop);
    assert_eq!(
        output_size(Some(Resolution::new(1920, 1080)), 3840, 2160),
        (1920, 1080)
    );
    // 协商分辨率比桌面还大：不放大，输出桌面原尺寸
    assert_eq!(
        output_size(Some(Resolution::new(4096, 2160)), 3840, 2160),
        desktop
    );
    // 奇数尺寸取偶
    assert_eq!(
        output_size(Some(Resolution::new(1919, 1079)), 3840, 2160),
        (1918, 1078)
    );
}
