use std::cell::Cell;

use super::*;

fn temp_journal_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rc-audio-win-host-mute-test-{}-{}",
        std::process::id(),
        name
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    dir.join(JOURNAL_FILENAME)
}

#[test]
fn mute_persists_journal_and_restore_cleans_it_up() {
    let path = temp_journal_path("persist_restore");
    let store = Mutex::new(None);
    let hw_muted = Cell::new(false);

    let res = set_muted_with(
        &store,
        &path,
        4242,
        111_222_333,
        true,
        || Ok(hw_muted.get()),
        |m| {
            hw_muted.set(m);
            Ok(m)
        },
    )
    .expect("mute ok");
    assert!(res);
    assert!(hw_muted.get());
    let journal = read_journal(&path).expect("journal persisted");
    assert_eq!(journal.owner_pid, 4242);
    assert_eq!(journal.owner_creation_time_100ns, 111_222_333);
    assert!(!journal.original_muted);

    restore_with(&store, &path, 4242, 111_222_333, |m| {
        hw_muted.set(m);
        Ok(m)
    })
    .expect("restore ok");
    assert!(!hw_muted.get());
    assert!(!path.exists());
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn startup_recovery_skips_live_owner_preserves_journal_on_hw_err_and_recovers_on_retry() {
    let path = temp_journal_path("recovery");
    let journal = HostMuteJournal {
        version: JOURNAL_VERSION,
        owner_pid: 9999,
        owner_creation_time_100ns: 777_888,
        original_muted: false,
    };
    write_journal_atomic(&path, &journal).expect("write journal");

    // 1) owner 进程仍存活且创建时间一致：绝不干预、绝不删日志
    let mut writes = Vec::new();
    let recovered = recover_from_journal_at(
        &path,
        |pid, ts| pid == 9999 && ts == 777_888,
        |m| {
            writes.push(m);
            Ok(m)
        },
    )
    .expect("live skip ok");
    assert!(!recovered);
    assert!(writes.is_empty());
    assert!(path.exists());

    // 2) owner 已死但音频服务暂未就绪（write_fn 报错）：必须保留日志等待下次重试
    let err = recover_from_journal_at(&path, |_, _| false, |_| Err("Audiosrv starting".into()));
    assert!(err.is_err());
    assert!(path.exists());

    // 3) owner 已退出（或 PID 复用导致创建时间不匹配）且音频就绪：恢复并删除日志
    let recovered = recover_from_journal_at(
        &path,
        |_, _| false,
        |m| {
            writes.push(m);
            Ok(m)
        },
    )
    .expect("dead recover ok");
    assert!(recovered);
    assert_eq!(writes, vec![false]);
    assert!(!path.exists());
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn failed_initial_mute_rolls_back_snapshot_and_failed_restore_preserves_journal() {
    let path = temp_journal_path("error_rollback");
    let store = Mutex::new(None);

    // 1) 首次 mute 写硬件失败：内存快照必须回滚为 None 且不残留磁盘日志
    let err = set_muted_with(
        &store,
        &path,
        5555,
        10_000,
        true,
        || Ok(false),
        |_| Err("endpoint lost".into()),
    );
    assert!(err.is_err());
    assert_eq!(*store.lock().unwrap(), None);
    assert!(!path.exists());

    // 2) 成功后，restore 写硬件失败：必须保留内存快照与磁盘恢复日志
    set_muted_with(&store, &path, 5555, 10_000, true, || Ok(false), Ok).expect("mute ok");
    assert!(path.exists());
    assert!(restore_with(&store, &path, 5555, 10_000, |_| Err("busy".into())).is_err());
    assert_eq!(*store.lock().unwrap(), Some(false));
    assert!(path.exists());

    // 3) 再次 restore 成功：清理快照与磁盘恢复日志
    restore_with(&store, &path, 5555, 10_000, Ok).expect("restore retry ok");
    assert_eq!(*store.lock().unwrap(), None);
    assert!(!path.exists());
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn failed_repeated_mute_preserves_existing_owned_journal_and_snapshot() {
    let path = temp_journal_path("repeat_mute_err");
    let store = Mutex::new(None);

    // 1) 首次 mute 成功并落盘本进程恢复日志
    set_muted_with(&store, &path, 6666, 30_000, true, || Ok(false), Ok).expect("initial mute ok");
    assert!(path.exists());
    assert_eq!(*store.lock().unwrap(), Some(false));

    // 2) 重复 mute(true) 写硬件失败：绝不能删除此前已存在的本进程恢复日志或清空快照
    let err = set_muted_with(
        &store,
        &path,
        6666,
        30_000,
        true,
        || Ok(true),
        |_| Err("transient endpoint stall".into()),
    );
    assert!(err.is_err());
    assert!(path.exists());
    assert_eq!(*store.lock().unwrap(), Some(false));

    // 3) 即使落盘阶段锁超时导致未写入新日志，失败路径同样绝不能误删已有本进程日志
    let mut held_lock = Some(
        rc_client_core::config_paths::acquire_file_lock(&path, JOURNAL_LOCK_TIMEOUT)
            .expect("hold lock for timeout test"),
    );
    let err_locked = set_muted_with(
        &store,
        &path,
        6666,
        30_000,
        true,
        || Ok(true),
        |_| {
            // 释放锁模拟写硬件失败时锁刚好释放、进入 Err 清理分支的竞态
            let _ = held_lock.take();
            Err("endpoint stall after lock timeout".into())
        },
    );
    assert!(err_locked.is_err());
    assert!(path.exists());
    assert_eq!(*store.lock().unwrap(), Some(false));

    clear_with(&store, &path, 6666, 30_000);
    assert!(!path.exists());
    let _ = fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn unmute_removes_journal_while_preserving_original_snapshot_for_remute() {
    let path = temp_journal_path("unmute_remute");
    let store = Mutex::new(None);
    let hw_muted = Cell::new(false);

    set_muted_with(
        &store,
        &path,
        5555,
        20_000,
        true,
        || Ok(hw_muted.get()),
        |m| {
            hw_muted.set(m);
            Ok(m)
        },
    )
    .expect("first mute");
    assert!(path.exists());

    // 会话中途主动取消静音：移除崩溃日志，但保留内存中的 pre-session 快照
    set_muted_with(
        &store,
        &path,
        5555,
        20_000,
        false,
        || Ok(hw_muted.get()),
        |m| {
            hw_muted.set(m);
            Ok(m)
        },
    )
    .expect("mid-session unmute");
    assert!(!path.exists());
    assert_eq!(*store.lock().unwrap(), Some(false));

    // 再次静音：恢复日志继续记录最初的 original_muted = false
    set_muted_with(
        &store,
        &path,
        5555,
        20_000,
        true,
        || Ok(true),
        |m| {
            hw_muted.set(m);
            Ok(m)
        },
    )
    .expect("second mute");
    let j = read_journal(&path).expect("journal recreated");
    assert!(!j.original_muted);

    clear_with(&store, &path, 5555, 20_000);
    assert!(!path.exists());
    assert_eq!(*store.lock().unwrap(), None);
    let _ = fs::remove_dir_all(path.parent().unwrap());
}
