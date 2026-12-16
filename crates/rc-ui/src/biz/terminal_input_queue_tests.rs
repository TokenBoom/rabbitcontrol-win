use super::*;

#[test]
fn split_utf8_never_breaks_multibyte_chars_and_handles_edge_inputs() {
    // 每个汉字 3 字节，每个 Emoji 4 字节
    let sample = "中文🚀测试🎉数据";
    let parts = split_utf8_safe_str(sample, 5);
    let rejoined: String = parts.concat();
    assert_eq!(rejoined, sample);
    for p in parts {
        assert!(p.len() <= 5, "chunk len {} > 5", p.len());
    }

    // max_bytes < 4 遇到 4 字节 Emoji 仍保证单字符前进，不死循环
    let small = split_utf8_safe_bytes("🚀中a".as_bytes(), 2);
    assert_eq!(small.concat(), "🚀中a".as_bytes());

    // 非法 UTF-8 字节也能有界切片且完全保留原字节
    let invalid = [0xFFu8, 0xFE, 0x80, 0x81, b'x', 0xC3];
    let chunks = split_utf8_safe_bytes(&invalid, 3);
    assert_eq!(chunks.concat(), invalid);
}

#[test]
fn queue_full_retries_with_backoff_and_respects_per_tick_cap() {
    let mut q = TerminalInputQueue::new();
    // 放入 6 块（96 KiB）
    let payload = vec![b'a'; INPUT_CHUNK_BYTES * 6];
    assert_eq!(q.enqueue_bytes(1, &payload), EnqueueOutcome::Queued);
    assert_eq!(q.queued_bytes(1), INPUT_CHUNK_BYTES * 6);

    // Tick 1：第 1 块返回 QueueFull，不丢弃并挂起到 tick 2
    let mut calls = 0usize;
    let out1 = q.drain_tick(
        1,
        |_| true,
        |_, _| {
            calls += 1;
            SendResult::QueueFull
        },
    );
    assert_eq!(calls, 1);
    assert_eq!(out1.sent_chunks, 0);
    assert!(out1.errors.is_empty());
    assert_eq!(q.queued_bytes(1), INPUT_CHUNK_BYTES * 6);

    // Tick 1 再次调用不会风暴重试
    let out_same = q.drain_tick(1, |_| true, |_, _| panic!("same tick must not retry"));
    assert_eq!(out_same.sent_chunks, 0);

    // Tick 2：最多连续发送 MAX_CHUNKS_PER_TICK (4) 块，剩余 2 块留到下一拍
    let mut sent_total = 0usize;
    let out2 = q.drain_tick(
        2,
        |_| true,
        |_, bytes| {
            sent_total += bytes.len();
            SendResult::Ok
        },
    );
    assert_eq!(out2.sent_chunks, MAX_CHUNKS_PER_TICK);
    assert_eq!(sent_total, INPUT_CHUNK_BYTES * 4);
    assert_eq!(q.queued_bytes(1), INPUT_CHUNK_BYTES * 2);

    // Tick 3：发完剩余 2 块并自动回收空槽位
    let out3 = q.drain_tick(
        3,
        |_| true,
        |_, bytes| {
            sent_total += bytes.len();
            SendResult::Ok
        },
    );
    assert_eq!(out3.sent_chunks, 2);
    assert_eq!(sent_total, INPUT_CHUNK_BYTES * 6);
    assert!(!q.has_pending());
    assert_eq!(q.queues.len(), 0);
}

#[test]
fn ctrl_c_aborts_pending_bracketed_paste_and_handles_double_ctrl_c_on_queue_full() {
    let mut q = TerminalInputQueue::new();
    let big = "x".repeat(INPUT_CHUNK_BYTES * 5);
    assert_eq!(q.enqueue_paste(7, &big, true), EnqueueOutcome::Queued);

    // Tick 1 先发出 4 块（包含 BRACKET_START + 3 块正文，此时处于 in_bracketed_paste = true）
    let mut wire = Vec::new();
    let out1 = q.drain_tick(
        1,
        |_| true,
        |_, bytes| {
            wire.push(bytes.to_vec());
            SendResult::Ok
        },
    );
    assert_eq!(out1.sent_chunks, MAX_CHUNKS_PER_TICK);
    assert_eq!(wire[0], b"\x1b[200~");
    assert!(q.has_pending());

    // 用户按 Ctrl+C 中止剩余粘贴
    assert_eq!(q.enqueue_bytes(7, &[0x03]), EnqueueOutcome::AbortedPaste);

    // 若 BRACKET_END 遇 QueueFull，用户连按第二次 Ctrl+C 仍须保持先发 BRACKET_END 再发 0x03
    let out_full = q.drain_tick(2, |_| true, |_, _| SendResult::QueueFull);
    assert_eq!(out_full.sent_chunks, 0);
    assert_eq!(q.enqueue_bytes(7, &[0x03]), EnqueueOutcome::AbortedPaste);

    let mut tail = Vec::new();
    let out2 = q.drain_tick(
        3,
        |_| true,
        |_, bytes| {
            tail.push(bytes.to_vec());
            SendResult::Ok
        },
    );
    assert_eq!(out2.sent_chunks, 2);
    assert_eq!(
        tail[0], b"\x1b[201~",
        "必须先闭合括号粘贴，避免远端 shell 卡死"
    );
    assert_eq!(tail[1], b"\x03", "随后立即发送 Ctrl+C");
    assert!(!q.has_pending());
    assert_eq!(q.queues.len(), 0);
}

#[test]
fn clear_unsendable_and_fatal_prune_slots_without_leaks() {
    let mut q = TerminalInputQueue::new();
    assert_eq!(q.enqueue_bytes(1, b"hello"), EnqueueOutcome::Queued);
    assert_eq!(q.enqueue_bytes(2, b"world"), EnqueueOutcome::Queued);
    assert_eq!(q.queues.len(), 2);

    // clear(Some(1)) 立即移除槽位
    q.clear(Some(1));
    assert_eq!(q.queues.len(), 1);
    assert_eq!(q.queued_bytes(1), 0);

    // is_sendable == false 时整槽清空并回收，绝不调用 send
    let out_unsendable = q.drain_tick(1, |_| false, |_, _| panic!("unsendable must not send"));
    assert_eq!(out_unsendable.sent_chunks, 0);
    assert!(out_unsendable.errors.is_empty());
    assert_eq!(q.queues.len(), 0);

    // SendResult::Fatal 上报错误并清空回收槽位
    assert_eq!(q.enqueue_bytes(3, b"boom"), EnqueueOutcome::Queued);
    let out_fatal = q.drain_tick(2, |_| true, |_, _| SendResult::Fatal("连接已断开".into()));
    assert_eq!(out_fatal.errors, vec![(3, "连接已断开".to_string())]);
    assert_eq!(q.queues.len(), 0);

    // clear(None) 清空全部槽位
    assert_eq!(q.enqueue_bytes(4, b"a"), EnqueueOutcome::Queued);
    q.clear(None);
    assert_eq!(q.queues.len(), 0);
}

#[test]
fn oversized_paste_is_rejected_before_allocation_and_queue_full_timeout_errors() {
    let mut q = TerminalInputQueue::new();
    let huge = "a".repeat(INPUT_QUEUE_MAX_BYTES + 1);
    assert_eq!(q.enqueue_paste(1, &huge, true), EnqueueOutcome::TooLarge);
    assert!(!q.has_pending());
    assert_eq!(q.queues.len(), 0);

    // enqueue_bytes 同样不得在拒绝超限负载时泄漏空槽位
    assert_eq!(
        q.enqueue_bytes(9, huge.as_bytes()),
        EnqueueOutcome::TooLarge
    );
    assert!(!q.has_pending());
    assert_eq!(q.queues.len(), 0);

    assert_eq!(q.enqueue_bytes(2, b"hi"), EnqueueOutcome::Queued);
    let mut last_err = None;
    for tick in 1..=QUEUE_FULL_MAX_WAIT_TICKS {
        let out = q.drain_tick(tick, |_| true, |_, _| SendResult::QueueFull);
        if !out.errors.is_empty() {
            last_err = Some(out.errors);
            break;
        }
    }
    assert!(
        last_err.is_some(),
        "持续 QueueFull 满 200 ticks 必须报错并清空队列"
    );
    assert!(!q.has_pending());
    assert_eq!(q.queues.len(), 0);
}
