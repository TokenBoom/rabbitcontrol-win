use super::*;

#[test]
fn cooldown_handles_one_second_without_off_by_one_bug() {
    let mut st = TerminalLockState::new();
    st.reset_for_session("123456789".to_string());

    let tr = st.apply_remote_lock_state(100, true, false, Some("yii".to_string()), 1);
    assert!(tr.newly_locked);
    assert_eq!(st.remaining_cooldown_secs(100), 1);
    assert_eq!(st.remaining_cooldown_secs(119), 1);
    assert_eq!(st.remaining_cooldown_secs(120), 0);

    // 冷却期内禁止提交（实时倒计时由 UI 层统一拼接）
    let err = st
        .prepare_manual_submit(105, "secret".to_string(), None, false)
        .unwrap_err();
    assert!(err.contains("验证过于频繁"));

    // 到点自动清除冷却与旧报错并允许提交
    assert!(st.on_tick(120));
    assert!(st.error_message.is_empty());
    assert_eq!(st.remaining_cooldown_secs(120), 0);
    assert!(st
        .prepare_manual_submit(120, "secret".to_string(), None, true)
        .is_ok());
}

#[test]
fn auto_unlock_guards_against_stale_seq_session_switch_and_client_lock() {
    let mut st = TerminalLockState::new();
    st.reset_for_session("111222333".to_string());
    let tr = st.apply_remote_lock_state(10, true, false, Some("alice".to_string()), 0);
    let (sgen, useq, dk) = tr.query_saved_password.expect("应发起已保存密码查询");
    assert_eq!(dk, "111222333");

    // ClientLock 锁定期间不触发自动解锁
    assert!(st
        .on_saved_password_checked(11, sgen, useq, true, true, true)
        .is_none());
    assert!(st.has_saved_password);

    // ClientLock 解锁后允许触发且仅触发 1 次（无风暴）
    let (auto_gen, auto_seq, auto_dk) = st
        .try_begin_auto_unlock(12, false, true)
        .expect("应触发静默自动解锁");
    assert_eq!(auto_dk, "111222333");
    assert!(st.try_begin_auto_unlock(13, false, true).is_none());

    // 模拟切换会话：旧后台 DPAPI 回传必须被静默丢弃
    st.reset_for_session("999888777".to_string());
    let _ = st.apply_remote_lock_state(14, true, false, Some("bob".to_string()), 0);
    assert!(st
        .on_auto_unlock_loaded(
            15,
            auto_gen,
            auto_seq,
            "111222333",
            false,
            true,
            Ok(Some(Zeroizing::new("old-pw".to_string()))),
        )
        .is_none());
}

#[test]
fn repeated_remote_lock_push_during_auto_unlock_neither_deadlocks_nor_storms_dpapi() {
    let mut st = TerminalLockState::new();
    st.reset_for_session("777888999".to_string());
    let tr1 = st.apply_remote_lock_state(10, true, false, Some("alice".to_string()), 0);
    let (sgen, useq, _) = tr1.query_saved_password.expect("首次锁定应查 DPAPI");

    let (auto_gen, auto_seq, auto_dk) = st
        .on_saved_password_checked(11, sgen, useq, true, false, true)
        .expect("应启动静默自动解锁");
    assert!(st.auto_in_flight);

    // 远端在自动解锁在途期间重复推送锁定状态：既不得重复触发 DPAPI 查询，也不得递增 unlock_seq 导致死锁
    let tr2 = st.apply_remote_lock_state(12, true, false, Some("alice".to_string()), 0);
    assert!(tr2.query_saved_password.is_none());
    assert!(!tr2.newly_locked);
    assert!(st.auto_in_flight);

    // 在途 DPAPI 读密回包仍能正常匹配并释放/提交
    let loaded = st
        .on_auto_unlock_loaded(
            13,
            auto_gen,
            auto_seq,
            &auto_dk,
            false,
            true,
            Ok(Some(Zeroizing::new("pw-ok".to_string()))),
        )
        .expect("重复锁态推送不应使在途自动解锁失配卡死");
    assert_eq!(loaded.0.as_str(), "pw-ok");
    assert_eq!(loaded.1.as_deref(), Some("alice"));

    // 若重复推送带 cooldown > 0，应立即取消 auto_in_flight 避免卡死手动提交
    let tr3 = st.apply_remote_lock_state(14, true, false, Some("alice".to_string()), 2);
    assert!(tr3.query_saved_password.is_none());
    assert!(!st.auto_in_flight);
    assert_eq!(st.remaining_cooldown_secs(14), 2);
    // 冷却结束后恢复手动提交
    assert!(st
        .prepare_manual_submit(14 + 40, "manual".to_string(), None, false)
        .is_ok());
}

#[test]
fn external_unlock_resets_auto_attempted_and_blocks_manual_submit_when_unlocked() {
    let mut st = TerminalLockState::new();
    st.reset_for_session("555666777".to_string());
    // 未锁定时拒绝手动提交
    assert!(st
        .prepare_manual_submit(0, "pw".to_string(), None, false)
        .is_err());

    let tr1 = st.apply_remote_lock_state(10, true, false, Some("alice".to_string()), 0);
    let (sgen, useq, _) = tr1.query_saved_password.unwrap();
    let _ = st.on_saved_password_checked(11, sgen, useq, true, false, true);
    assert!(st.auto_attempted);

    // 远端被物理桌面解锁 → auto_attempted 必须复位
    let unlock_tr = st.apply_remote_lock_state(20, false, false, Some("alice".to_string()), 0);
    assert!(unlock_tr.newly_unlocked);
    assert!(!st.auto_attempted);
    assert!(!st.auto_in_flight);
    assert!(st
        .prepare_manual_submit(21, "pw".to_string(), None, false)
        .is_err());

    // 之后再次锁屏 → 允许重新走新一轮自动解锁
    let tr2 = st.apply_remote_lock_state(30, true, false, Some("alice".to_string()), 0);
    let (sgen2, useq2, _) = tr2.query_saved_password.expect("新一轮锁屏应重新查 DPAPI");
    assert!(st
        .on_saved_password_checked(31, sgen2, useq2, true, false, true)
        .is_some());
}

#[test]
fn remember_password_only_persists_after_unlock_ok() {
    let mut st = TerminalLockState::new();
    st.reset_for_session("444555666".to_string());
    let _ = st.apply_remote_lock_state(0, true, false, Some("yii".to_string()), 0);

    let (pw, user) = st
        .prepare_manual_submit(1, "wrong".to_string(), None, true)
        .unwrap();
    assert_eq!(pw.as_str(), "wrong");
    assert_eq!(user, None);

    // 校验失败：绝不落盘，清空待记忆密码
    let fail_tr = st.apply_unlock_result(2, false, Some("密码错误".to_string()), 0);
    assert!(fail_tr.persist_password.is_none());
    assert!(!fail_tr.newly_unlocked);
    assert!(st.error_message.contains("密码错误"));

    // 再次提交正确密码并成功 → 返回待落盘副本
    let _ = st
        .prepare_manual_submit(3, "right-pw".to_string(), None, true)
        .unwrap();
    let ok_tr = st.apply_unlock_result(4, true, None, 0);
    assert!(ok_tr.newly_unlocked);
    let (saved_dk, saved_pw) = ok_tr.persist_password.expect("验证通过后应返回待落盘密码");
    assert_eq!(saved_dk, "444555666");
    assert_eq!(saved_pw.as_str(), "right-pw");
    assert!(!st.is_blocking());
}
