use super::*;

fn sample_info(term_id: u32, name: &str, created: u64) -> TerminalSessionInfo {
    TerminalSessionInfo {
        term_id,
        name: name.to_string(),
        created_at_unix_sec: created,
        title: "zsh".to_string(),
        cwd: "/Users/yii".to_string(),
        cols: 80,
        rows: 24,
        attached: false,
    }
}

#[test]
fn create_background_and_attach_lifecycle_never_leaks_orphans() {
    let mut mgr = TerminalManager::new();
    assert_eq!(mgr.view_mode, TerminalViewMode::List);

    // 1. 列表页创建后台会话（attach = false）
    let acts = mgr.request_create_background(10);
    assert!(mgr.bg_creating);
    assert!(acts.contains(&TerminalAction::Open {
        cols: 80,
        rows: 24,
        name: None,
        attach: false,
    }));
    // 重复点击被防抖拦截（无风暴）
    assert!(mgr.request_create_background(11).is_empty());

    // 远端回包 Opened(attached=false) → 留在列表视图，不抢焦点
    let acts = mgr.handle_event(
        TerminalEvent::Opened {
            term_id: 1,
            name: "session1".to_string(),
            created_at_unix_sec: 100,
            title: "zsh".to_string(),
            cwd: "/home".to_string(),
            attached: false,
            ok: true,
            error: None,
        },
        80,
        24,
    );
    assert!(!mgr.bg_creating);
    assert_eq!(mgr.view_mode, TerminalViewMode::List);
    assert_eq!(mgr.sessions.len(), 1);
    assert!(acts.is_empty());

    // 2. 点击打开会话 1 → 切 Live 并 Attach
    let acts = mgr.request_open_session(1, 100, 30);
    assert_eq!(mgr.view_mode, TerminalViewMode::Live);
    assert_eq!(mgr.active_term_id, Some(1));
    assert!(acts.contains(&TerminalAction::Attach {
        term_id: 1,
        cols: 100,
        rows: 30,
    }));

    let acts = mgr.handle_event(
        TerminalEvent::Attached {
            term_id: 1,
            session: Some(sample_info(1, "session1", 100)),
            ok: true,
            error: None,
        },
        100,
        30,
    );
    assert!(mgr.is_active_connected());
    assert!(acts.contains(&TerminalAction::Resize {
        term_id: 1,
        cols: 100,
        rows: 30,
    }));

    // 3. 在终端内点击「+」新建并附着 → 必须先 Detach 会话 1，再 Open(attach=true)
    let acts = mgr.request_create_and_attach(20, 100, 30);
    assert!(acts.contains(&TerminalAction::Detach(1)));
    assert!(acts.contains(&TerminalAction::ClearInputQueue(Some(1))));
    assert!(acts.contains(&TerminalAction::Open {
        cols: 100,
        rows: 30,
        name: None,
        attach: true,
    }));
    assert!(!acts.iter().any(|a| matches!(a, TerminalAction::Close(_))));

    let acts = mgr.handle_event(
        TerminalEvent::Opened {
            term_id: 2,
            name: "session2".to_string(),
            created_at_unix_sec: 200,
            title: "zsh".to_string(),
            cwd: "/work".to_string(),
            attached: true,
            ok: true,
            error: None,
        },
        100,
        30,
    );
    assert_eq!(mgr.active_term_id, Some(2));
    assert!(mgr.is_active_connected());
    assert_eq!(mgr.sessions.len(), 2);
    assert!(acts.contains(&TerminalAction::FocusTerminal));

    // 4. 切换回会话 1 → Detach(2) + Attach(1)
    let acts = mgr.request_open_session(1, 100, 30);
    assert!(acts.contains(&TerminalAction::Detach(2)));
    assert!(acts.contains(&TerminalAction::Attach {
        term_id: 1,
        cols: 100,
        rows: 30,
    }));

    // 5. 返回列表与关窗均只发 Detach，绝不发 Close
    let acts = mgr.request_return_to_list(true);
    assert_eq!(mgr.view_mode, TerminalViewMode::List);
    assert_eq!(mgr.active_term_id, None);
    assert!(acts.contains(&TerminalAction::Detach(1)));
    assert!(acts.contains(&TerminalAction::List));
    assert!(!acts.iter().any(|a| matches!(a, TerminalAction::Close(_))));
}

#[test]
fn stale_attached_and_opened_replies_are_immediately_detached() {
    let mut mgr = TerminalManager::new();
    let _ = mgr.request_open_session(1, 80, 24);
    // 在 Attached 到达前用户快速切到了会话 2
    let _ = mgr.request_open_session(2, 80, 24);
    let acts = mgr.handle_event(
        TerminalEvent::Attached {
            term_id: 1,
            session: Some(sample_info(1, "session1", 10)),
            ok: true,
            error: None,
        },
        80,
        24,
    );
    assert_eq!(acts, vec![TerminalAction::Detach(1)]);
    assert_eq!(mgr.active_term_id, Some(2));

    // 迟到会话 1 的 Output 被严格丢弃，绝不串屏
    let out = mgr.handle_event(
        TerminalEvent::Output {
            term_id: 1,
            text_utf8_lossy: "stale".to_string(),
            bytes: b"stale".to_vec(),
        },
        80,
        24,
    );
    assert!(out.is_empty());

    // 新建并附着发出后用户在等待期退回列表 → 迟到的 Opened(attached=true) 自动补发 Detach
    let _ = mgr.request_create_and_attach(50, 80, 24);
    let _ = mgr.request_return_to_list(true);
    let acts = mgr.handle_event(
        TerminalEvent::Opened {
            term_id: 3,
            name: "session3".to_string(),
            created_at_unix_sec: 300,
            title: String::new(),
            cwd: String::new(),
            attached: true,
            ok: true,
            error: None,
        },
        80,
        24,
    );
    assert!(acts.contains(&TerminalAction::Detach(3)));
    assert_eq!(mgr.view_mode, TerminalViewMode::List);
    assert_eq!(mgr.active_term_id, None);
}

#[test]
fn timed_out_background_open_interleaved_with_create_and_attach_does_not_misbind() {
    let mut mgr = TerminalManager::new();
    // 1. 列表页发起后台创建，随后 10s 超时
    let _ = mgr.request_create_background(0);
    assert!(mgr.on_tick(CREATE_TIMEOUT_TICKS));
    assert!(!mgr.bg_creating);

    // 2. 用户转而发起新建并附着（Open(attach=true)）
    let _ = mgr.request_create_and_attach(CREATE_TIMEOUT_TICKS + 1, 80, 24);
    assert_eq!(mgr.view_mode, TerminalViewMode::Live);

    // 3. 迟到的后台创建回包 Opened(attached=false) 先到：
    //    绝不能被当成 CreateAndAttach 抢占 Live 视图，也不能消费掉 Attach 的 pending 记录
    let acts = mgr.handle_event(
        TerminalEvent::Opened {
            term_id: 10,
            name: "late-bg".to_string(),
            created_at_unix_sec: 100,
            title: String::new(),
            cwd: String::new(),
            attached: false,
            ok: true,
            error: None,
        },
        80,
        24,
    );
    assert!(acts.is_empty());
    assert_eq!(mgr.active_term_id, None);
    assert_eq!(mgr.sessions.len(), 1);

    // 4. 随后真正的 Opened(attached=true) 到达：仍能准确绑定并切入会话 11
    let acts = mgr.handle_event(
        TerminalEvent::Opened {
            term_id: 11,
            name: "live-new".to_string(),
            created_at_unix_sec: 101,
            title: String::new(),
            cwd: String::new(),
            attached: true,
            ok: true,
            error: None,
        },
        80,
        24,
    );
    assert_eq!(mgr.active_term_id, Some(11));
    assert!(mgr.is_active_connected());
    assert!(acts.contains(&TerminalAction::FocusTerminal));
}

#[test]
fn session_list_closes_stale_rename_modal_and_clears_notice_in_list_view() {
    let mut mgr = TerminalManager::new();
    let _ = mgr.handle_event(
        TerminalEvent::SessionList {
            sessions: vec![sample_info(1, "s1", 10), sample_info(2, "s2", 20)],
        },
        80,
        24,
    );
    assert!(mgr.begin_rename(1).is_some());
    // 模拟在列表视图残留断线提示后收到新 SessionList（且会话 1 已被远端销毁）
    mgr.notice_message = Some("已断开".to_string());
    mgr.notice_allow_reconnect = true;
    let acts = mgr.handle_event(
        TerminalEvent::SessionList {
            sessions: vec![sample_info(2, "s2", 20)],
        },
        80,
        24,
    );
    assert!(acts.contains(&TerminalAction::CloseRenameModal));
    assert!(acts.contains(&TerminalAction::HideNotice));
    assert_eq!(mgr.rename_target_term_id, None);
    assert!(mgr.notice_message.is_none());
    assert!(!mgr.notice_allow_reconnect);
}

#[test]
fn max_sessions_cap_and_create_timeout_recovery() {
    let mut mgr = TerminalManager::new();
    let list: Vec<_> = (1..=MAX_CONCURRENT_TERMINALS as u32)
        .map(|i| sample_info(i, &format!("s{i}"), u64::from(i)))
        .collect();
    let _ = mgr.handle_event(TerminalEvent::SessionList { sessions: list }, 80, 24);
    assert_eq!(mgr.sessions.len(), MAX_CONCURRENT_TERMINALS);

    let acts = mgr.request_create_background(0);
    assert!(matches!(acts.as_slice(), [TerminalAction::Toast(_)]));
    assert!(!mgr.bg_creating);

    // 删除一个后可创建，超时后自动复位防永久卡死
    let _ = mgr.handle_event(
        TerminalEvent::Exited {
            term_id: 8,
            code: 0,
        },
        80,
        24,
    );
    let _ = mgr.request_create_background(100);
    assert!(mgr.bg_creating);
    assert!(!mgr.on_tick(100 + CREATE_TIMEOUT_TICKS - 1));
    assert!(mgr.bg_creating);
    assert!(mgr.on_tick(100 + CREATE_TIMEOUT_TICKS));
    assert!(!mgr.bg_creating);
}

#[test]
fn rename_terminate_reconnect_and_timer_behavior() {
    let mut mgr = TerminalManager::new();
    let _ = mgr.handle_event(
        TerminalEvent::SessionList {
            sessions: vec![sample_info(1, "session1", 10)],
        },
        80,
        24,
    );

    assert_eq!(mgr.begin_rename(1).as_deref(), Some("session1"));
    // 空名校验拒绝
    let bad = mgr.submit_rename("   ");
    assert!(matches!(
        bad.as_slice(),
        [TerminalAction::SetRenameError(_)]
    ));
    assert!(!mgr.rename_in_flight);

    let ok_req = mgr.submit_rename("build-box");
    assert_eq!(
        ok_req,
        vec![TerminalAction::Rename {
            term_id: 1,
            name: "build-box".to_string(),
        }]
    );
    assert!(mgr.rename_in_flight);

    let acts = mgr.handle_event(
        TerminalEvent::Renamed {
            term_id: 1,
            name: "build-box".to_string(),
            ok: true,
            error: None,
        },
        80,
        24,
    );
    assert!(acts.contains(&TerminalAction::CloseRenameModal));
    assert_eq!(mgr.find_session(1).unwrap().name, "build-box");

    // 进入终端并验证计时器按 20 ticks = 1 秒递增
    let _ = mgr.request_open_session(1, 80, 24);
    let _ = mgr.handle_event(
        TerminalEvent::Attached {
            term_id: 1,
            session: Some(sample_info(1, "build-box", 10)),
            ok: true,
            error: None,
        },
        80,
        24,
    );
    for tick in 1..20 {
        assert!(!mgr.on_tick(tick));
    }
    assert!(mgr.on_tick(20));
    assert_eq!(mgr.formatted_elapsed(), "00:00:01");

    // 断线再重连就绪 → 自动 List + 重新 Attach(1)
    let disc = mgr.on_disconnected("网络中断", true, true, false);
    assert!(disc
        .iter()
        .any(|a| matches!(a, TerminalAction::WriteSystemNotice(_))));
    assert!(!mgr.is_active_connected());
    let ready = mgr.on_session_ready(80, 24);
    assert!(ready.contains(&TerminalAction::List));
    assert!(ready.contains(&TerminalAction::Attach {
        term_id: 1,
        cols: 80,
        rows: 24,
    }));

    // 终止活跃会话 → 回到列表并提示
    let term_acts = mgr.request_terminate(1);
    assert!(term_acts.contains(&TerminalAction::Close(1)));
    let exit_acts = mgr.handle_event(
        TerminalEvent::Exited {
            term_id: 1,
            code: 0,
        },
        80,
        24,
    );
    assert_eq!(mgr.view_mode, TerminalViewMode::List);
    assert_eq!(mgr.active_term_id, None);
    assert!(exit_acts.contains(&TerminalAction::Toast("会话已终止".to_string())));
}
