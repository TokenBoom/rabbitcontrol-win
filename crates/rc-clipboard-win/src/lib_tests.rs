use super::*;

/// 交互会话可用性探测：锁屏 / 非交互窗口站下剪贴板不可用，测试降级跳过。
fn clipboard_available() -> bool {
    let mut backend = WinClipboard::new().expect("构造后端");
    backend.change_count().is_ok()
        && try_open_clipboard().is_ok()
        && unsafe { CloseClipboard() }.is_ok()
}

#[test]
fn change_count_is_readable_and_monotonic() {
    let mut backend = WinClipboard::new().expect("构造后端");
    let a = backend.change_count().expect("读取变更计数");
    let b = backend.change_count().expect("再次读取变更计数");
    assert!(b >= a);
}

#[test]
fn connect_while_locked_does_not_replay_prelock_clipboard_on_unlock() {
    let mut backend = WinClipboard::new().expect("构造后端");
    let c0 = backend.change_count_with_state(true, || {
        panic!("锁屏/安全桌面期间不应查询 Win32 剪贴板序号");
    });
    assert_eq!(c0, 0);

    assert_eq!(backend.change_count_with_state(false, || 42), 0);
    assert_eq!(backend.change_count_with_state(false, || 43), 1);
    assert_eq!(backend.change_count_with_state(false, || 43), 1);
}

#[test]
fn locked_period_mutation_does_not_replay_on_unlock_and_invalidation_fires_after_unlock() {
    let mut backend = WinClipboard::new().expect("构造后端");
    assert_eq!(backend.change_count_with_state(false, || 42), 0);
    assert_eq!(backend.change_count_with_state(false, || 43), 1);

    let frozen = backend.change_count_with_state(true, || {
        panic!("锁屏/安全桌面期间不应查询 Win32 剪贴板序号");
    });
    assert_eq!(frozen, 1);

    backend.note_suppressed_write();
    assert!(!backend.take_invalidation_with_state(true));
    assert!(backend.take_invalidation_with_state(false));
    assert!(!backend.take_invalidation_with_state(false));

    assert_eq!(backend.change_count_with_state(false, || 99), 1);
    assert_eq!(backend.change_count_with_state(false, || 100), 2);
}

#[test]
fn text_roundtrip_restores_clipboard() {
    if !clipboard_available() {
        eprintln!("剪贴板不可用（锁屏/非交互会话），跳过往返测试");
        return;
    }
    let mut backend = WinClipboard::new().expect("构造后端");
    let saved = backend.read_text().expect("读取现场");
    backend
        .write_text("RabbitControl 剪贴板往返测试 ✅")
        .expect("写入");
    let read = backend.read_text().expect("读回");
    assert_eq!(read.as_deref(), Some("RabbitControl 剪贴板往返测试 ✅"));
    match saved {
        Some(prev) => backend.write_text(&prev).expect("恢复现场"),
        None => backend.write_text("").expect("清空恢复"),
    }
}

#[test]
fn busy_open_and_global_lock_errors_are_bounded_and_deduplicated() {
    use rc_session::clipboard::{ClipboardAction, ClipboardChannel, ClipboardConfig};

    struct ContendedReadClipboard {
        inner: WinClipboard,
        raw_seq: u64,
        open_succeeds: bool,
        global_lock_fails: bool,
        text: Option<String>,
        log_events: Vec<ReadBusyLogEvent>,
    }

    impl ClipboardBackend for ContendedReadClipboard {
        fn change_count(&mut self) -> Result<u64> {
            let seq = self.raw_seq;
            Ok(self.inner.change_count_with_state(false, || seq))
        }

        fn read_text(&mut self) -> Result<Option<String>> {
            let ok = self.open_succeeds;
            let lock_fail = self.global_lock_fails;
            let text = self.text.clone();
            let (res, log_ev) = self.inner.read_text_with_state(
                false,
                || if ok { Ok(()) } else { Err("ACCESS_DENIED") },
                || {
                    if lock_fail {
                        Err(Error::Io(std::io::Error::other("GlobalLock 失败")))
                    } else {
                        Ok(text)
                    }
                },
            );
            if log_ev != ReadBusyLogEvent::None {
                self.log_events.push(log_ev);
            }
            res
        }

        fn write_text(&mut self, _text: &str) -> Result<()> {
            Ok(())
        }
    }

    let mut backend = ContendedReadClipboard {
        inner: WinClipboard::new().expect("构造后端"),
        raw_seq: 10,
        open_succeeds: false,
        global_lock_fails: false,
        text: Some("windows-copied-text".to_string()),
        log_events: Vec::new(),
    };
    let mut ch = ClipboardChannel::new(ClipboardConfig::default());

    assert_eq!(
        ch.pump_local(&mut backend, 0).expect("基线拍"),
        ClipboardAction::Idle
    );

    // 1) 短时占用：2 拍返回 Err（仅首拍触发一次 FirstBusy），占用解除后成功同步
    backend.raw_seq = 11;
    assert!(ch.pump_local(&mut backend, 100_000).is_err());
    assert!(ch.pump_local(&mut backend, 150_000).is_err());
    assert_eq!(backend.log_events, vec![ReadBusyLogEvent::FirstBusy]);
    assert_eq!(ch.stats().non_text_dropped, 0);

    backend.open_succeeds = true;
    assert_eq!(
        ch.pump_local(&mut backend, 200_000).expect("重试拍"),
        ClipboardAction::SendToPeer("windows-copied-text".to_string())
    );

    // 2) 持久 OpenClipboard 占用：超限止损，仅产生 1 次 FirstBusy + 1 次 GaveUp
    backend.open_succeeds = false;
    backend.log_events.clear();
    backend.raw_seq = 12;
    let mut now_us = 300_000u64;
    for _ in 0..MAX_READ_BUSY_RETRIES {
        assert!(ch.pump_local(&mut backend, now_us).is_err());
        now_us += 50_000;
    }
    assert_eq!(
        ch.pump_local(&mut backend, now_us).expect("超限止损拍"),
        ClipboardAction::Idle
    );
    assert_eq!(
        backend.log_events,
        vec![ReadBusyLogEvent::FirstBusy, ReadBusyLogEvent::GaveUp]
    );
    now_us += 50_000;
    assert_eq!(
        ch.pump_local(&mut backend, now_us).expect("止损后静默拍"),
        ClipboardAction::Idle
    );
    assert_eq!(backend.log_events.len(), 2);

    // 3) 持久 GlobalLock 失败（OpenClipboard 成功）：同样受 MAX_READ_BUSY_RETRIES 止损，杜绝 20Hz 风暴
    backend.open_succeeds = true;
    backend.global_lock_fails = true;
    backend.log_events.clear();
    backend.raw_seq = 13;
    for _ in 0..MAX_READ_BUSY_RETRIES {
        now_us += 50_000;
        assert!(ch.pump_local(&mut backend, now_us).is_err());
    }
    now_us += 50_000;
    assert_eq!(
        ch.pump_local(&mut backend, now_us)
            .expect("GlobalLock 止损"),
        ClipboardAction::Idle
    );
    assert_eq!(
        backend.log_events,
        vec![ReadBusyLogEvent::FirstBusy, ReadBusyLogEvent::GaveUp]
    );
    now_us += 50_000;
    assert_eq!(
        ch.pump_local(&mut backend, now_us).expect("止损后静默"),
        ClipboardAction::Idle
    );
    assert_eq!(backend.log_events.len(), 2);

    // 4) 新复制恢复后正常同步
    backend.global_lock_fails = false;
    backend.raw_seq = 14;
    backend.text = Some("recovered-copy".to_string());
    now_us += 100_000;
    assert_eq!(
        ch.pump_local(&mut backend, now_us).expect("恢复拍"),
        ClipboardAction::SendToPeer("recovered-copy".to_string())
    );
}

#[test]
fn nonblocking_deferred_write_flushes_respects_local_copy_and_caps_contention() {
    use rc_session::clipboard::{ClipboardAction, ClipboardChannel, ClipboardConfig};

    struct DeferredWriteClipboard {
        inner: WinClipboard,
        raw_seq: u64,
        open_succeeds: bool,
        locked: bool,
        local_text: String,
        written: Vec<String>,
        write_events: Vec<WriteLogEvent>,
    }

    impl ClipboardBackend for DeferredWriteClipboard {
        fn change_count(&mut self) -> Result<u64> {
            let locked = self.locked;
            let open_ok = self.open_succeeds;
            let raw_seq_cell = std::cell::Cell::new(self.raw_seq);
            let mut written_text = None;
            let (ev, _) = self.inner.flush_pending_write_with_state(
                locked,
                || raw_seq_cell.get(),
                || {
                    if open_ok {
                        Ok(())
                    } else {
                        Err("ACCESS_DENIED")
                    }
                },
                |t| {
                    written_text = Some(t.to_string());
                    let next = raw_seq_cell.get() + 1;
                    raw_seq_cell.set(next);
                    Ok(next)
                },
            );
            self.raw_seq = raw_seq_cell.get();
            if let Some(t) = written_text {
                self.local_text = t.clone();
                self.written.push(t);
            }
            if ev != WriteLogEvent::None {
                self.write_events.push(ev);
            }
            let seq = self.raw_seq;
            Ok(self.inner.change_count_with_state(locked, || seq))
        }

        fn read_text(&mut self) -> Result<Option<String>> {
            Ok(Some(self.local_text.clone()))
        }

        fn write_text(&mut self, text: &str) -> Result<()> {
            let locked = self.locked;
            let open_ok = self.open_succeeds;
            let raw_seq_cell = std::cell::Cell::new(self.raw_seq);
            let mut wrote = None;
            let (res, ev, _) = self.inner.write_text_with_state(
                locked,
                text,
                || raw_seq_cell.get(),
                || {
                    if open_ok {
                        Ok(())
                    } else {
                        Err("ACCESS_DENIED")
                    }
                },
                |t| {
                    wrote = Some(t.to_string());
                    let next = raw_seq_cell.get() + 1;
                    raw_seq_cell.set(next);
                    Ok(next)
                },
            );
            self.raw_seq = raw_seq_cell.get();
            if let Some(t) = wrote {
                self.local_text = t.clone();
                self.written.push(t);
            }
            if ev != WriteLogEvent::None {
                self.write_events.push(ev);
            }
            res
        }

        fn take_external_invalidation(&mut self) -> bool {
            self.inner.take_invalidation_with_state(self.locked)
        }
    }

    let mut backend = DeferredWriteClipboard {
        inner: WinClipboard::new().expect("构造后端"),
        raw_seq: 1,
        open_succeeds: false,
        locked: false,
        local_text: "initial".to_string(),
        written: Vec::new(),
        write_events: Vec::new(),
    };
    let mut ch = ClipboardChannel::new(ClipboardConfig::default());
    assert_eq!(
        ch.pump_local(&mut backend, 0).expect("基线"),
        ClipboardAction::Idle
    );

    // 1) 占用期间连续两次对端写入：零阻塞转入单槽最新优先，仅记一次 DeferredBusy
    assert_eq!(
        ch.on_peer_text(&mut backend, "peer-v1").expect("延后 v1"),
        ClipboardAction::WrittenLocal("peer-v1".to_string())
    );
    assert_eq!(
        ch.on_peer_text(&mut backend, "peer-v2").expect("覆盖 v2"),
        ClipboardAction::WrittenLocal("peer-v2".to_string())
    );
    assert_eq!(backend.write_events, vec![WriteLogEvent::DeferredBusy]);
    assert!(backend.written.is_empty());

    // 2) 下一拍占用解除：仅写入最新 peer-v2，且重锚基线不触发回声发送
    backend.open_succeeds = true;
    assert_eq!(
        ch.pump_local(&mut backend, 50_000).expect("冲刷拍"),
        ClipboardAction::Idle
    );
    assert_eq!(backend.written, vec!["peer-v2".to_string()]);

    // 3) Trigger A：立即写入 v1 成功后（未经过 pump_local），紧接着 v2 遇到占用 ->
    //    不得误判 v1 产生的序号推进为本机新复制，必须正常冲刷 v2 且零旧值回声！
    assert_eq!(
        ch.on_peer_text(&mut backend, "immediate-v1")
            .expect("立即写入 v1"),
        ClipboardAction::WrittenLocal("immediate-v1".to_string())
    );
    backend.open_succeeds = false;
    assert_eq!(
        ch.on_peer_text(&mut backend, "contended-v2")
            .expect("占用延后 v2"),
        ClipboardAction::WrittenLocal("contended-v2".to_string())
    );
    backend.open_succeeds = true;
    assert_eq!(
        ch.pump_local(&mut backend, 100_000)
            .expect("Trigger A 冲刷 v2 零回声"),
        ClipboardAction::Idle
    );
    assert_eq!(
        backend.written.last().map(String::as_str),
        Some("contended-v2")
    );

    // 4) Trigger B：未轮询的旧本机复制 -> 后到对端写入遇占用（CB5 后到权威覆盖）->
    //    必须冲刷后到对端文本而不把旧本机复制回发对端
    backend.raw_seq += 1;
    backend.local_text = "older-unpolled-local".to_string();
    backend.open_succeeds = false;
    assert_eq!(
        ch.on_peer_text(&mut backend, "newer-peer-wins")
            .expect("CB5 延后"),
        ClipboardAction::WrittenLocal("newer-peer-wins".to_string())
    );
    backend.open_succeeds = true;
    assert_eq!(
        ch.pump_local(&mut backend, 150_000)
            .expect("Trigger B 对端优先"),
        ClipboardAction::Idle
    );
    assert_eq!(
        backend.written.last().map(String::as_str),
        Some("newer-peer-wins")
    );

    // 5) 持久占用：最多重试 MAX_WRITE_BUSY_RETRIES 拍后放弃并触发 invalidation，
    //    随后对端重发相同文本不会因旧 last_written 被误去重
    backend.open_succeeds = false;
    backend.write_events.clear();
    assert_eq!(
        ch.on_peer_text(&mut backend, "peer-retryable")
            .expect("延后"),
        ClipboardAction::WrittenLocal("peer-retryable".to_string())
    );
    let mut now_us = 200_000u64;
    for _ in 0..MAX_WRITE_BUSY_RETRIES {
        assert_eq!(
            ch.pump_local(&mut backend, now_us).expect("重试拍"),
            ClipboardAction::Idle
        );
        now_us += 50_000;
    }
    assert_eq!(
        backend.write_events,
        vec![WriteLogEvent::DeferredBusy, WriteLogEvent::GaveUpBusy]
    );
    backend.open_succeeds = true;
    assert_eq!(
        ch.on_peer_text(&mut backend, "peer-retryable")
            .expect("失效后重发应真正写入"),
        ClipboardAction::WrittenLocal("peer-retryable".to_string())
    );
    assert_eq!(
        backend.written.last().map(String::as_str),
        Some("peer-retryable")
    );

    // 6) 等待补写期间本机发生新复制：取消过期远端补写、优先同步本机新复制
    backend.open_succeeds = false;
    assert_eq!(
        ch.on_peer_text(&mut backend, "stale-peer").expect("延后"),
        ClipboardAction::WrittenLocal("stale-peer".to_string())
    );
    backend.raw_seq += 1;
    backend.local_text = "local-newer-copy".to_string();
    backend.open_succeeds = true;
    assert_eq!(
        ch.pump_local(&mut backend, now_us + 100_000)
            .expect("本机优先"),
        ClipboardAction::SendToPeer("local-newer-copy".to_string())
    );
    assert_ne!(
        backend.written.last().map(String::as_str),
        Some("stale-peer")
    );

    // 7) Trigger C1：首拍前（last_raw_seq == None）对端写入遇占用，随后本机发生新复制 -> 本机新复制优先
    let mut fresh = DeferredWriteClipboard {
        inner: WinClipboard::new().expect("构造新后端"),
        raw_seq: 10,
        open_succeeds: false,
        locked: false,
        local_text: "pre-existing".to_string(),
        written: Vec::new(),
        write_events: Vec::new(),
    };
    let mut fresh_ch = ClipboardChannel::new(ClipboardConfig::default());
    assert_eq!(
        fresh_ch
            .on_peer_text(&mut fresh, "first-tick-peer")
            .expect("首拍前延后"),
        ClipboardAction::WrittenLocal("first-tick-peer".to_string())
    );
    fresh.raw_seq = 11;
    fresh.local_text = "post-enqueue-local".to_string();
    fresh.open_succeeds = true;
    assert_eq!(
        fresh_ch.pump_local(&mut fresh, 0).expect("首拍基线建立"),
        ClipboardAction::Idle
    );
    assert!(
        fresh.written.is_empty(),
        "入队后本机新复制应取消过期挂起写入，绝不覆写本机新剪贴板"
    );

    // 8) Trigger C2：锁屏期系统序号推进，解锁后在首拍 pump_local 前收到对端写入遇占用 -> 必须正常冲刷
    backend.locked = true;
    assert_eq!(
        ch.pump_local(&mut backend, now_us + 150_000)
            .expect("锁屏冻结"),
        ClipboardAction::Idle
    );
    backend.raw_seq += 5;
    backend.locked = false;
    backend.open_succeeds = false;
    assert_eq!(
        ch.on_peer_text(&mut backend, "post-unlock-peer")
            .expect("解锁后延后"),
        ClipboardAction::WrittenLocal("post-unlock-peer".to_string())
    );
    backend.open_succeeds = true;
    assert_eq!(
        ch.pump_local(&mut backend, now_us + 200_000)
            .expect("Trigger C2 解锁后冲刷"),
        ClipboardAction::Idle
    );
    assert_eq!(
        backend.written.last().map(String::as_str),
        Some("post-unlock-peer")
    );
}
