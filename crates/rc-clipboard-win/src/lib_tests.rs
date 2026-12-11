use super::*;

/// 交互会话可用性探测：锁屏 / 非交互窗口站下剪贴板不可用，测试降级跳过。
fn clipboard_available() -> bool {
    let mut backend = WinClipboard::new().expect("构造后端");
    backend.change_count().is_ok()
        && open_clipboard_bounded()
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
    // 锁屏态建连首拍：不查 Win32 剪贴板，建立基线 0
    let c0 = backend.change_count_with_state(true, || {
        panic!("锁屏/安全桌面期间不应查询 Win32 剪贴板序号");
    });
    assert_eq!(c0, 0);

    // 解锁后本机已有锁屏前的旧剪贴板序号 42：必须无声重锚，序号仍为 0（绝不外泄旧板）
    assert_eq!(backend.change_count_with_state(false, || 42), 0);
    // 后续真实新复制（42 -> 43）才会递增上报
    assert_eq!(backend.change_count_with_state(false, || 43), 1);
    assert_eq!(backend.change_count_with_state(false, || 43), 1);
}

#[test]
fn locked_period_mutation_does_not_replay_on_unlock_and_invalidation_fires_after_unlock() {
    let mut backend = WinClipboard::new().expect("构造后端");
    // 解锁态初始基线 42 -> 0；真实复制 43 -> 1
    assert_eq!(backend.change_count_with_state(false, || 42), 0);
    assert_eq!(backend.change_count_with_state(false, || 43), 1);

    // 切入锁屏：冻结返回 1 且绝不调用 raw_seq
    let frozen = backend.change_count_with_state(true, || {
        panic!("锁屏/安全桌面期间不应查询 Win32 剪贴板序号");
    });
    assert_eq!(frozen, 1);

    // 锁屏期间抑制对端写入：锁屏期不消费 invalidation，解锁后消费一次清除去重基准
    backend.note_suppressed_write();
    assert!(!backend.take_invalidation_with_state(true));
    assert!(backend.take_invalidation_with_state(false));
    assert!(!backend.take_invalidation_with_state(false));

    // 锁屏期间后台进程把系统序号改成 99：解锁瞬间无声重锚，序号保持 1（不回放锁屏期变更）
    assert_eq!(backend.change_count_with_state(false, || 99), 1);
    // 解锁后用户新复制（99 -> 100）：正常递增为 2
    assert_eq!(backend.change_count_with_state(false, || 100), 2);
}

#[test]
fn text_roundtrip_restores_clipboard() {
    if !clipboard_available() {
        eprintln!("剪贴板不可用（锁屏/非交互会话），跳过往返测试");
        return;
    }
    let mut backend = WinClipboard::new().expect("构造后端");
    // 保存现场 → 写入已知文本 → 读回校验 → 恢复现场
    let saved = backend.read_text().expect("读取现场");
    backend
        .write_text("RabbitControl 剪贴板往返测试 ✅")
        .expect("写入");
    let read = backend.read_text().expect("读回");
    assert_eq!(read.as_deref(), Some("RabbitControl 剪贴板往返测试 ✅"));
    match saved {
        Some(prev) => backend.write_text(&prev).expect("恢复现场"),
        // 原本无文本：写回空串（clear-only 语义允许）
        None => backend.write_text("").expect("清空恢复"),
    }
}
