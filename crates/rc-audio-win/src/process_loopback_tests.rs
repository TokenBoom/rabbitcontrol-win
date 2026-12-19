use super::*;

#[test]
fn prune_descendant_pids_removes_children_and_breaks_cycles_deterministically() {
    let mut parents = HashMap::new();
    // 树 1: 100 -> 101 -> 102
    parents.insert(101, 100);
    parents.insert(102, 101);
    // 独立树 2: 200 -> 201
    parents.insert(201, 200);
    // PID 复用环: 300 <-> 301
    parents.insert(300, 301);
    parents.insert(301, 300);

    let roots = prune_descendant_pids(&[0, 102, 100, 101, 200, 201, 100], &parents, 8);
    assert_eq!(roots, vec![100, 200]);

    // 环中同时存在两个候选：确定性保留入参最靠前者，绝不全部丢弃
    let cycle_pair = prune_descendant_pids(&[300, 301], &parents, 8);
    assert_eq!(cycle_pair, vec![300]);

    let single_in_cycle = prune_descendant_pids(&[301], &parents, 8);
    assert_eq!(single_in_cycle, vec![301]);
}

#[test]
fn prune_descendant_pids_respects_cap_and_order() {
    let parents = HashMap::new();
    let roots = prune_descendant_pids(&[10, 20, 30, 40, 50], &parents, 3);
    assert_eq!(roots, vec![10, 20, 30]);
}

#[test]
fn matches_app_id_supports_full_path_and_exe_name_case_insensitively() {
    assert!(matches_app_id(
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        "c:/program files/google/chrome/application/chrome.exe"
    ));
    assert!(matches_app_id(
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        "CHROME.EXE"
    ));
    assert!(!matches_app_id(
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"D:\Other\chrome.exe"
    ));
    assert!(!matches_app_id(r"C:\app.exe", ""));
}

#[test]
fn mix_pcm_frames_saturates_picks_max_ts_and_filters_mismatched_rates() {
    let f1 = PcmFrame {
        sample_rate: 48_000,
        channels: 2,
        timestamp_us: 250,
        samples: vec![25_000, -25_000, 100, -100],
    };
    let f2 = PcmFrame {
        sample_rate: 48_000,
        channels: 2,
        timestamp_us: 200,
        samples: vec![20_000, -20_000, 50],
    };
    let wrong_rate = PcmFrame {
        sample_rate: 44_100,
        channels: 2,
        timestamp_us: 300,
        samples: vec![1_000, 1_000, 1_000, 1_000],
    };

    let mixed = mix_pcm_frames(vec![f1, f2, wrong_rate], 48_000, 2).expect("mixed frame");
    assert_eq!(mixed.sample_rate, 48_000);
    assert_eq!(mixed.channels, 2);
    assert_eq!(mixed.timestamp_us, 250);
    assert_eq!(mixed.samples, vec![i16::MAX, i16::MIN, 150, -100]);
}

#[test]
fn poll_mixed_queues_aligns_out_of_phase_workers_into_single_mixed_frame() {
    let q0 = Mutex::new(VecDeque::new());
    let q1 = Mutex::new(VecDeque::new());
    let mut deadline = None;
    let t0 = Instant::now();

    // Worker 0 先到达，Worker 1 晚 4ms：宽限期内暂不吐出，避免 2× 帧率风暴与静音穿插
    q0.lock().unwrap().push_back(PcmFrame {
        sample_rate: 48_000,
        channels: 2,
        timestamp_us: 1000,
        samples: vec![1000, -1000],
    });
    assert!(
        poll_mixed_queues_at(&[(&q0, true), (&q1, true)], &mut deadline, t0, 48_000, 2).is_none()
    );
    assert!(deadline.is_some());

    // 4ms 后 Worker 1 到达：两路同时就绪，立刻合并为单帧
    q1.lock().unwrap().push_back(PcmFrame {
        sample_rate: 48_000,
        channels: 2,
        timestamp_us: 1004,
        samples: vec![500, -500],
    });
    let frame = poll_mixed_queues_at(
        &[(&q0, true), (&q1, true)],
        &mut deadline,
        t0 + Duration::from_millis(4),
        48_000,
        2,
    )
    .expect("aligned mixed frame");
    assert_eq!(frame.samples, vec![1500, -1500]);
    assert_eq!(frame.timestamp_us, 1004);
    assert!(deadline.is_none());

    // 10ms 精确反相（WASAPI 引擎半周期谐波）：W0@20ms 与 W1@30ms 必须在 16ms 宽限内锁相合并为单帧
    let t_anti = t0 + Duration::from_millis(20);
    q0.lock().unwrap().push_back(PcmFrame {
        sample_rate: 48_000,
        channels: 2,
        timestamp_us: 20_000,
        samples: vec![700, -700],
    });
    assert!(poll_mixed_queues_at(
        &[(&q0, true), (&q1, true)],
        &mut deadline,
        t_anti,
        48_000,
        2
    )
    .is_none());
    assert!(poll_mixed_queues_at(
        &[(&q0, true), (&q1, true)],
        &mut deadline,
        t_anti + Duration::from_millis(8),
        48_000,
        2,
    )
    .is_none());
    q1.lock().unwrap().push_back(PcmFrame {
        sample_rate: 48_000,
        channels: 2,
        timestamp_us: 30_000,
        samples: vec![300, -300],
    });
    let anti_mixed = poll_mixed_queues_at(
        &[(&q0, true), (&q1, true)],
        &mut deadline,
        t_anti + Duration::from_millis(10),
        48_000,
        2,
    )
    .expect("10ms anti-phase streams must lock and merge");
    assert_eq!(anti_mixed.samples, vec![1000, -1000]);
    assert_eq!(anti_mixed.timestamp_us, 30_000);
    assert!(deadline.is_none());

    // Worker 1 长时间无帧（超过 16ms 宽限）：Worker 0 仍按时吐出不卡死
    q0.lock().unwrap().push_back(PcmFrame {
        sample_rate: 48_000,
        channels: 2,
        timestamp_us: 40_000,
        samples: vec![300, 300],
    });
    let t1 = t0 + Duration::from_millis(40);
    assert!(
        poll_mixed_queues_at(&[(&q0, true), (&q1, true)], &mut deadline, t1, 48_000, 2).is_none()
    );
    let single = poll_mixed_queues_at(
        &[(&q0, true), (&q1, true)],
        &mut deadline,
        t1 + MIX_SKEW_GRACE,
        48_000,
        2,
    )
    .expect("grace timeout emits ready stream");
    assert_eq!(single.samples, vec![300, 300]);
}
