use super::*;

#[test]
fn parse_size_ok_and_errors() {
    assert_eq!(parse_size("1920x1080"), Ok((1920, 1080)));
    assert_eq!(parse_size("1280X720"), Ok((1280, 720)));
    assert!(parse_size("1920").is_err());
    assert!(parse_size("axb").is_err());
    assert!(parse_size("0x720").is_err());
    assert!(parse_size("1281x720").is_err());
    assert!(parse_size("9000x720").is_err());
}

#[test]
fn synth_shapes_and_ranges() {
    let f = synth_nv12(64, 48, 3);
    assert_eq!(f.len(), 64 * 48 * 3 / 2);
    let y = synth_y(64, 48, 3);
    assert!(y.iter().all(|&v| (16..=235).contains(&v)));
    assert_eq!(&f[..64 * 48], &y[..]);
    assert_eq!(synth_uv(64, 48, 3).len(), 64 * 24);
}

#[test]
fn synth_deterministic_and_frames_differ() {
    assert_eq!(synth_y(128, 96, 5), synth_y(128, 96, 5));
    assert_ne!(synth_y(128, 96, 5), synth_y(128, 96, 6));
    // 相邻帧的 PSNR 要明显低于「同帧」，否则序号匹配没有区分度。
    let p = psnr(&synth_y(256, 144, 10), &synth_y(256, 144, 11));
    assert!(p < 30.0, "相邻帧过于相似：{p}");
}

#[test]
fn psnr_identical_and_known_value() {
    assert_eq!(psnr(&[1, 2, 3], &[1, 2, 3]), PSNR_MAX);
    // 全部差 1：mse = 1 → 10*log10(65025) ≈ 48.13
    let a = vec![100u8; 100];
    let b = vec![101u8; 100];
    assert!((psnr(&a, &b) - 48.1308).abs() < 1e-3);
    assert_eq!(psnr(&[1], &[1, 2]), 0.0);
    assert_eq!(psnr(&[], &[]), 0.0);
}

#[test]
fn window_bounds() {
    assert_eq!(match_window(5, 100, 2), 3..8);
    assert_eq!(match_window(0, 100, 2), 0..3);
    // 只送入 6 个输入：上界被 fed 截断
    assert_eq!(match_window(5, 6, 2), 3..6);
    // 输出先于输入：窗口为空
    assert_eq!(match_window(9, 4, 2), 0..0);
}

#[test]
fn pick_best_prefers_expected_on_tie() {
    let c = [(4, 40.0), (5, 40.005), (6, 30.0)];
    assert_eq!(pick_best(5, &c), Some(5));
    assert_eq!(pick_best(4, &c), Some(4));
    let c = [(4, 45.0), (5, 31.0), (6, 30.0)];
    assert_eq!(pick_best(5, &c), Some(4));
    assert_eq!(pick_best(5, &[]), None);
    // 期望序号不在候选里
    assert_eq!(pick_best(9, &[(4, 45.0)]), Some(4));
}

#[test]
fn percentiles_nearest_rank() {
    let mut v: Vec<u64> = (1..=100).collect();
    let p = percentiles(&mut v);
    assert_eq!((p.p50, p.p95, p.p99, p.max), (50, 95, 99, 100));
    let mut one = [7u64];
    assert_eq!(
        percentiles(&mut one),
        Percentiles {
            p50: 7,
            p95: 7,
            p99: 7,
            max: 7
        }
    );
    assert_eq!(percentiles(&mut []), Percentiles::default());
    let mut unsorted = [9u64, 1, 5];
    assert_eq!(percentiles(&mut unsorted).p50, 5);
}

fn sample_report() -> FullReport {
    FullReport {
        codec: "hevc".into(),
        size: (1920, 1080),
        frames: 300,
        resize: Some((1280, 720)),
        min_psnr: 30.0,
        min_psnr_uv: 25.0,
        encoder: "nvenc \"x\"".into(),
        no_readback: false,
        backends: vec![
            BackendReport {
                name: "nvdec".into(),
                inputs: 10,
                outputs: 10,
                first_immediate: true,
                psnr_min: 40.0,
                psnr_avg: 42.5,
                ..Default::default()
            },
            BackendReport {
                name: "mf".into(),
                skipped: Some("不可用".into()),
                ..Default::default()
            },
        ],
    }
}

#[test]
fn json_is_escaped_and_complete() {
    let j = sample_report().to_json();
    assert!(j.starts_with('{') && j.ends_with('}'));
    assert!(j.contains("\"encoder\":\"nvenc \\\"x\\\"\""));
    assert!(j.contains("\"resize\":[1280,720]"));
    assert!(j.contains("\"skipped\":\"不可用\""));
    assert!(j.contains("\"passed\":true"));
    assert_eq!(j.matches('{').count(), j.matches('}').count());
}

#[test]
fn table_and_pass_logic() {
    let r = sample_report();
    let t = r.to_table();
    assert!(t.contains("nvdec") && t.contains("跳过"));
    assert!(r.backends[0].passed());
    assert!(!r.backends[1].passed());
    let mut b = r.backends[0].clone();
    b.failures.push("x".into());
    assert!(!b.passed());
    assert_eq!(b.dropped(), 0);
}

#[test]
fn nvdec_failure_fatal_only_with_nvidia_and_available() {
    assert!(nvdec_failure_is_fatal(0x10DE, true));
    assert!(!nvdec_failure_is_fatal(0x10DE, false));
    assert!(!nvdec_failure_is_fatal(0x8086, true));
    assert!(!nvdec_failure_is_fatal(0, false));
}

#[test]
fn vpl_failure_fatal_only_with_intel_and_available() {
    assert!(vpl_failure_is_fatal(0x8086, true));
    assert!(!vpl_failure_is_fatal(0x8086, false));
    assert!(!vpl_failure_is_fatal(0x10DE, true));
    assert!(!vpl_failure_is_fatal(0x1002, true));
    assert!(!vpl_failure_is_fatal(0, false));
}

#[test]
fn amf_failure_fatal_only_with_amd_and_available() {
    assert!(amf_failure_is_fatal(0x1002, true));
    assert!(!amf_failure_is_fatal(0x1002, false));
    assert!(!amf_failure_is_fatal(0x10DE, true));
    assert!(!amf_failure_is_fatal(0x8086, true));
    assert!(!amf_failure_is_fatal(0, false));
}

#[test]
fn select_backend_names_by_mode_and_vendor() {
    use BackendSelection::*;
    for vendor in [0x8086, 0x10DE, 0x1002, 0] {
        assert_eq!(select_backend_names(Nvdec, vendor), &["nvdec"]);
        assert_eq!(select_backend_names(Vpl, vendor), &["vpl"]);
        assert_eq!(select_backend_names(Amf, vendor), &["amf"]);
        assert_eq!(select_backend_names(Mf, vendor), &["mf"]);
        assert_eq!(
            select_backend_names(All, vendor),
            &["nvdec", "vpl", "amf", "mf"]
        );
    }
    // Both：按主设备厂商选原厂 + mf（NVIDIA→nvdec、Intel→vpl、AMD→amf，其它→nvdec）。
    assert_eq!(select_backend_names(Both, 0x10DE), &["nvdec", "mf"]);
    assert_eq!(select_backend_names(Both, 0x8086), &["vpl", "mf"]);
    assert_eq!(select_backend_names(Both, 0x1002), &["amf", "mf"]);
    assert_eq!(select_backend_names(Both, 0), &["nvdec", "mf"]);
}

#[test]
fn explicit_single_backend_classification() {
    use BackendSelection::*;
    assert!(is_explicit_single_backend(Nvdec));
    assert!(is_explicit_single_backend(Vpl));
    assert!(is_explicit_single_backend(Amf));
    assert!(is_explicit_single_backend(Mf));
    assert!(!is_explicit_single_backend(Both));
    assert!(!is_explicit_single_backend(All));
}

#[test]
fn max_resolution_covers_request_and_4096() {
    assert_eq!(max_resolution_for((1920, 1080)), (4096, 4096));
    assert_eq!(max_resolution_for((8192, 2160)), (8192, 4096));
    let (w, h) = parse_size("8192x8192").unwrap();
    assert_eq!(max_resolution_for((w, h)), (8192, 8192));
}

#[test]
fn mean_and_fmt_db() {
    assert_eq!(mean(10.0, 4), 2.5);
    assert_eq!(mean(10.0, 0), 0.0);
    assert_eq!(fmt_db(41.234), "41.23");
    assert_eq!(fmt_db(f64::INFINITY), "—");
    assert_eq!(fmt_db(f64::NAN), "—");
}

#[test]
fn no_sample_psnr_serializes_null_not_inf() {
    let b = BackendReport {
        name: "x".into(),
        psnr_min: f64::INFINITY,
        uv_psnr_min: f64::INFINITY,
        ..Default::default()
    };
    let r = FullReport {
        backends: vec![b],
        min_psnr_uv: 25.0,
        ..Default::default()
    };
    let j = r.to_json();
    assert!(j.contains("\"psnr_y_min\":null"));
    assert!(j.contains("\"psnr_uv_min\":null"));
    assert!(j.contains("\"psnr_uv_avg\":0.000"));
    assert!(j.contains("\"min_psnr_uv\":25.000"));
    assert!(!j.to_lowercase().contains("inf"));
    assert!(r.to_table().contains('—'));
}

#[test]
fn json_has_uv_and_drained_and_table_marks_skip() {
    let mut r = sample_report();
    r.backends[0].uv_psnr_min = 33.0;
    r.backends[0].uv_psnr_avg = 35.5;
    r.backends[0].drained = 2;
    let j = r.to_json();
    assert!(j.contains("\"psnr_uv_min\":33.000"));
    assert!(j.contains("\"psnr_uv_avg\":35.500"));
    assert!(j.contains("\"drained\":2"));
    let t = r.to_table();
    assert!(t.contains("PSNR-UV 平均") && t.contains("跳过"));
    assert!(t.contains("跳过：不可用"));
    // 默认读回模式不输出 gpu_ready 行与字段
    assert!(!t.contains("gpu_ready"));
    assert!(!j.contains("gpu_ready_us"));
    assert!(!j.contains("no_readback"));
}

fn no_readback_ok_report() -> BackendReport {
    BackendReport {
        name: "vpl".into(),
        inputs: 300,
        outputs: 300,
        first_immediate: true,
        decode_us: Percentiles {
            p50: 400,
            p95: 700,
            p99: 900,
            max: 1200,
        },
        gpu_ready_us: Some(Percentiles {
            p50: 450,
            p95: 800,
            p99: 1050,
            max: 1400,
        }),
        psnr_min: f64::INFINITY,
        psnr_avg: f64::NAN,
        uv_psnr_min: f64::INFINITY,
        uv_psnr_avg: f64::NAN,
        outputs_after_resize: 150,
        ..Default::default()
    }
}

#[test]
fn no_readback_skips_psnr_gate_but_enforces_structural_invariants() {
    let rules = EvalRules {
        min_psnr: 30.0,
        min_psnr_uv: 25.0,
        expect_resize: true,
        strict_latency: true,
        no_readback: true,
    };

    // 1. 合法纯测速报告：PSNR 为 +inf/NaN 仍应通过
    let mut ok = no_readback_ok_report();
    evaluate_report(&mut ok, &rules);
    assert!(ok.passed(), "unexpected failures: {:?}", ok.failures);

    // 同样的报告在默认读回模式下必须因缺 PSNR 失败
    let mut readback_missing_psnr = no_readback_ok_report();
    evaluate_report(
        &mut readback_missing_psnr,
        &EvalRules {
            no_readback: false,
            ..rules
        },
    );
    assert!(!readback_missing_psnr.passed());
    assert!(readback_missing_psnr
        .failures
        .iter()
        .any(|f| f.contains("PSNR-Y")));

    // 2. 丢帧必须失败
    let mut dropped = no_readback_ok_report();
    dropped.outputs = 299;
    evaluate_report(&mut dropped, &rules);
    assert!(!dropped.passed());
    assert!(dropped.failures.iter().any(|f| f.contains("丢弃 1 帧")));

    // 3. 顺序错必须失败
    let mut order_err = no_readback_ok_report();
    order_err.order_errors = 1;
    evaluate_report(&mut order_err, &rules);
    assert!(!order_err.passed());

    // 4. 尺寸错必须失败
    let mut size_err = no_readback_ok_report();
    size_err.size_errors = 1;
    evaluate_report(&mut size_err, &rules);
    assert!(!size_err.passed());

    // 5. SRV 校验失败必须失败（即使 failures 尚未预先写入）
    let mut srv_err = no_readback_ok_report();
    srv_err.srv_errors = 1;
    assert!(!srv_err.passed());
    evaluate_report(&mut srv_err, &rules);
    assert!(!srv_err.passed());
    assert!(srv_err.failures.iter().any(|f| f.contains("SRV")));

    // 6. resize 未恢复必须失败
    let mut no_resize_out = no_readback_ok_report();
    no_resize_out.outputs_after_resize = 0;
    evaluate_report(&mut no_resize_out, &rules);
    assert!(!no_resize_out.passed());
    assert!(no_resize_out.failures.iter().any(|f| f.contains("resize")));

    // 7. strict_latency 要求首帧立即产出
    let mut delayed = no_readback_ok_report();
    delayed.first_immediate = false;
    evaluate_report(&mut delayed, &rules);
    assert!(!delayed.passed());
}

#[test]
fn no_readback_table_and_json_include_gpu_ready_percentiles() {
    let report = FullReport {
        codec: "hevc".into(),
        size: (1920, 1080),
        frames: 300,
        resize: Some((1280, 720)),
        min_psnr: 30.0,
        min_psnr_uv: 25.0,
        encoder: "nvenc".into(),
        no_readback: true,
        backends: vec![no_readback_ok_report()],
    };
    let table = report.to_table();
    assert!(table.contains("gpu_ready µs p50"));
    assert!(table.contains("gpu_ready µs p95"));
    assert!(table.contains("gpu_ready µs p99"));
    assert!(table.contains("450") && table.contains("800") && table.contains("1050"));

    let json = report.to_json();
    assert!(json.contains("\"no_readback\":true"));
    assert!(json.contains("\"gpu_ready_us\":{\"p50\":450,\"p95\":800,\"p99\":1050,\"max\":1400}"));
    assert!(json.contains("\"psnr_y_min\":null"));
    assert!(json.contains("\"psnr_y_avg\":null"));
    assert_eq!(json.matches('{').count(), json.matches('}').count());
}
