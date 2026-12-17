//! Windows 真实 ConPTY 端到端集成测试（在 `windows-latest` CI 与本地 Windows 环境执行）。

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rc_pty_win::WinConPtyProvider;
use rc_tools::terminal::{
    TerminalClientEngine, TerminalEvent, TerminalHostEngine, MAX_CONCURRENT_TERMINALS,
    MAX_TERMINAL_WIRE_FRAME_BYTES,
};

fn pump_once(
    client: &mut TerminalClientEngine,
    host: &mut TerminalHostEngine,
) -> Vec<TerminalEvent> {
    let mut events = Vec::new();
    for frame in client.poll_outgoing(32) {
        assert!(frame.len() <= MAX_TERMINAL_WIRE_FRAME_BYTES);
        host.handle_incoming(&frame);
    }
    for frame in host.poll_outgoing(32) {
        assert!(frame.len() <= MAX_TERMINAL_WIRE_FRAME_BYTES);
        events.extend(client.handle_incoming(&frame));
    }
    events
}

fn new_win_host() -> TerminalHostEngine {
    TerminalHostEngine::with_provider(Arc::new(WinConPtyProvider))
}

/// 等待 ConPTY 吐出首批初始化输出（或满 3s 兜底），避免在冷启动的共享 CI 虚拟机上
/// 过早灌入输入与 PSReadLine 初始化竞态。
fn wait_for_initial_prompt(
    client: &mut TerminalClientEngine,
    host: &mut TerminalHostEngine,
    term_id: u32,
    output_acc: &mut String,
) {
    let prompt_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < prompt_deadline {
        let mut got_output = false;
        for ev in pump_once(client, host) {
            if let TerminalEvent::Output {
                term_id: tid,
                text_utf8_lossy,
                ..
            } = ev
            {
                if tid == term_id && !text_utf8_lossy.is_empty() {
                    output_acc.push_str(&text_utf8_lossy);
                    got_output = true;
                }
            }
        }
        if got_output {
            thread::sleep(Duration::from_millis(120));
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

#[test]
fn real_conpty_echo_utf8_resize_and_exit_zero() {
    let mut client = TerminalClientEngine::new();
    let mut host = new_win_host();

    let term_id = client.open(80, 24);
    let mut opened = false;
    let mut output_acc = String::new();
    let mut exit_code = None;
    let mut sent_cmd = false;

    // PowerShell 在共享 CI 虚拟机上冷启动较慢，使用 25s 宽松上限配合 15ms 短轮询。
    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline && exit_code.is_none() {
        for ev in pump_once(&mut client, &mut host) {
            match ev {
                TerminalEvent::Opened {
                    term_id: tid,
                    ok,
                    title,
                    cwd,
                    error,
                    ..
                } => {
                    assert_eq!(tid, term_id);
                    assert!(ok, "ConPTY open failed: {error:?}");
                    assert!(!title.is_empty());
                    assert!(!cwd.is_empty());
                    opened = true;
                }
                TerminalEvent::Output {
                    term_id: tid,
                    text_utf8_lossy,
                    ..
                } => {
                    assert_eq!(tid, term_id);
                    output_acc.push_str(&text_utf8_lossy);
                }
                TerminalEvent::Exited { term_id: tid, code } => {
                    assert_eq!(tid, term_id);
                    exit_code = Some(code);
                }
                TerminalEvent::SessionList { .. }
                | TerminalEvent::Attached { .. }
                | TerminalEvent::Renamed { .. }
                | TerminalEvent::FontList { .. }
                | TerminalEvent::FontReady { .. } => {}
            }
        }
        if opened && !sent_cmd {
            wait_for_initial_prompt(&mut client, &mut host, term_id, &mut output_acc);
            client.resize(term_id, 120, 40);
            // 使用 CR 分隔两条独立命令，同时兼容 pwsh.exe / powershell.exe / cmd.exe。
            client.send_input(term_id, "echo RC_CONPTY_HELLO_中文\rexit 0\r".as_bytes());
            sent_cmd = true;
        }
        if exit_code.is_none() {
            thread::sleep(Duration::from_millis(15));
        }
    }

    assert!(opened, "expected Opened event");
    assert_eq!(
        exit_code,
        Some(0),
        "expected Exited(0), got output: {output_acc:?}"
    );
    assert!(
        output_acc.contains("RC_CONPTY_HELLO"),
        "expected RC_CONPTY_HELLO in output, got: {output_acc:?}"
    );
    assert_eq!(host.active_count(), 0);
}

#[test]
fn real_conpty_handles_exit_code_259_without_still_active_hang() {
    let mut client = TerminalClientEngine::new();
    let mut host = new_win_host();

    let term_id = client.open(80, 24);
    let mut opened = false;
    let mut sent = false;
    let mut output_acc = String::new();
    let mut exit_code = None;
    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline && exit_code.is_none() {
        for ev in pump_once(&mut client, &mut host) {
            match ev {
                TerminalEvent::Opened { ok, error, .. } => {
                    assert!(ok, "open failed: {error:?}");
                    opened = true;
                }
                TerminalEvent::Exited { term_id: tid, code } if tid == term_id => {
                    exit_code = Some(code);
                }
                _ => {}
            }
        }
        if opened && !sent {
            wait_for_initial_prompt(&mut client, &mut host, term_id, &mut output_acc);
            client.send_input(term_id, b"exit 259\r");
            sent = true;
        }
        if exit_code.is_none() {
            thread::sleep(Duration::from_millis(15));
        }
    }

    assert_eq!(
        exit_code,
        Some(259),
        "exit 259 must not be misclassified as STILL_ACTIVE"
    );
    assert_eq!(host.active_count(), 0);
}

#[test]
fn real_conpty_background_open_attach_replay_rename_close_and_drop_bound() {
    let mut client = TerminalClientEngine::new();
    let mut host = new_win_host();

    client.open_background(80, 24, Some("win-bg".to_string()));
    let mut bg_id = None;
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline && bg_id.is_none() {
        for ev in pump_once(&mut client, &mut host) {
            if let TerminalEvent::Opened {
                term_id,
                name,
                attached,
                ok,
                error,
                ..
            } = ev
            {
                assert!(ok, "background open failed: {error:?}");
                assert_eq!(name, "win-bg");
                assert!(!attached);
                bg_id = Some(term_id);
            }
        }
        if bg_id.is_none() {
            thread::sleep(Duration::from_millis(15));
        }
    }
    let bg_id = bg_id.expect("background ConPTY should open");

    // 附着、重命名、脱离、再关闭。
    client.attach(bg_id, 100, 30);
    let mut attached = false;
    let attach_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < attach_deadline && !attached {
        for ev in pump_once(&mut client, &mut host) {
            if let TerminalEvent::Attached {
                term_id, ok, error, ..
            } = ev
            {
                assert_eq!(term_id, bg_id);
                assert!(ok, "attach failed: {error:?}");
                attached = true;
            }
        }
        if !attached {
            thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(attached);

    client.rename(bg_id, "win-renamed".to_string());
    let mut renamed = false;
    let rename_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < rename_deadline && !renamed {
        for ev in pump_once(&mut client, &mut host) {
            if let TerminalEvent::Renamed {
                term_id, name, ok, ..
            } = ev
            {
                assert_eq!(term_id, bg_id);
                assert!(ok);
                assert_eq!(name, "win-renamed");
                renamed = true;
            }
        }
        if !renamed {
            thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(renamed);

    // 脱离后保持会话存活，随后显式关闭并在有界时间内完成清理。
    client.detach(bg_id);
    let _ = pump_once(&mut client, &mut host);
    assert_eq!(host.active_count(), 1);

    let close_start = Instant::now();
    client.close(bg_id);
    let mut closed = false;
    let close_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < close_deadline && !closed {
        for ev in pump_once(&mut client, &mut host) {
            if let TerminalEvent::Exited { term_id, .. } = ev {
                assert_eq!(term_id, bg_id);
                closed = true;
            }
        }
        if !closed {
            thread::sleep(Duration::from_millis(10));
        }
    }
    assert!(closed);
    assert_eq!(host.active_count(), 0);
    assert!(
        close_start.elapsed() < Duration::from_secs(2),
        "ConPTY close took too long: {:?}",
        close_start.elapsed()
    );
}

#[test]
fn real_conpty_drop_terminates_grandchild_process_tree() {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };

    let mut client = TerminalClientEngine::new();
    let mut host = new_win_host();

    let term_id = client.open(80, 24);
    let mut opened = false;
    let mut title = String::new();
    let mut output_acc = String::new();
    let open_deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < open_deadline && !opened {
        for ev in pump_once(&mut client, &mut host) {
            if let TerminalEvent::Opened {
                term_id: tid,
                ok,
                title: t,
                error,
                ..
            } = ev
            {
                assert_eq!(tid, term_id);
                assert!(ok, "open failed: {error:?}");
                title = t;
                opened = true;
            }
        }
        if !opened {
            thread::sleep(Duration::from_millis(15));
        }
    }
    assert!(opened);

    wait_for_initial_prompt(&mut client, &mut host, term_id, &mut output_acc);

    // 仅在 PowerShell 环境（所有现代 Windows / CI 默认）通过 Start-Process 精确抓孙进程 PID；
    // 若极端环境回退到 cmd.exe 则直接验证长驻 ping 子进程可被干净 Drop 回收。
    if title.eq_ignore_ascii_case("cmd.exe") {
        client.send_input(term_id, b"ping -n 60 127.0.0.1\r");
        let _ = pump_once(&mut client, &mut host);
        thread::sleep(Duration::from_millis(300));
        let drop_start = Instant::now();
        drop(host);
        assert!(drop_start.elapsed() < Duration::from_secs(2));
        return;
    }

    let pid_file = std::env::temp_dir().join(format!(
        "rc-pty-grandchild-{}-{}.pid",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    let _ = std::fs::remove_file(&pid_file);
    let cmd = format!(
        "$p = Start-Process -FilePath ping.exe -ArgumentList '-n','60','127.0.0.1' -PassThru -WindowStyle Hidden; Set-Content -Path '{}' -Value $p.Id\r",
        pid_file.to_string_lossy()
    );
    client.send_input(term_id, cmd.as_bytes());

    let mut child_pid: Option<u32> = None;
    let pid_deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < pid_deadline && child_pid.is_none() {
        let _ = pump_once(&mut client, &mut host);
        if let Ok(raw) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = raw.trim().parse::<u32>() {
                if pid > 0 {
                    child_pid = Some(pid);
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    let _ = std::fs::remove_file(&pid_file);
    let child_pid = child_pid.expect("expected grandchild ping.exe PID file to be written");

    // 提前打开 SYNCHRONIZE 句柄（防止进程退出后 PID 被系统复用的竞态）。
    // SAFETY: `OpenProcess` 仅请求 `PROCESS_SYNCHRONIZE` 权限用于等待该孙进程退出。
    let sync_handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, child_pid) }
        .expect("grandchild process should still be alive before Drop");

    let drop_start = Instant::now();
    drop(host);
    assert!(
        drop_start.elapsed() < Duration::from_secs(2),
        "ConPTY drop with active grandchild took too long: {:?}",
        drop_start.elapsed()
    );

    // SAFETY: `sync_handle` 为有效进程同步句柄，最多等待 3 秒确认 Job Object 已终止孙进程。
    let wait_res = unsafe { WaitForSingleObject(sync_handle, 3_000) };
    // SAFETY: 句柄由本测试独占，等待结束后立即关闭。
    unsafe {
        let _ = CloseHandle(sync_handle);
    }
    assert_eq!(
        wait_res, WAIT_OBJECT_0,
        "ChildJobGuard must terminate grandchild ping.exe (pid={child_pid}) on Drop"
    );
}

#[test]
fn real_conpty_enforces_max_concurrent_and_drops_cleanly_within_budget() {
    let mut client = TerminalClientEngine::new();
    let mut host = new_win_host();

    for _ in 0..=MAX_CONCURRENT_TERMINALS {
        client.open(80, 24);
    }

    let mut ok_count = 0usize;
    let mut err_count = 0usize;
    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline && (ok_count + err_count) <= MAX_CONCURRENT_TERMINALS {
        for ev in pump_once(&mut client, &mut host) {
            if let TerminalEvent::Opened { ok, .. } = ev {
                if ok {
                    ok_count += 1;
                } else {
                    err_count += 1;
                }
            }
        }
        if (ok_count + err_count) <= MAX_CONCURRENT_TERMINALS {
            thread::sleep(Duration::from_millis(15));
        }
    }

    assert_eq!(ok_count, MAX_CONCURRENT_TERMINALS);
    assert_eq!(err_count, 1);
    assert_eq!(host.active_count(), MAX_CONCURRENT_TERMINALS);

    // 8 路并发同时 Drop 必须在 3s 停机预算内干净收尾。
    let drop_start = Instant::now();
    drop(host);
    assert!(
        drop_start.elapsed() < Duration::from_secs(3),
        "dropping 8 ConPTY sessions exceeded 3s budget: {:?}",
        drop_start.elapsed()
    );
}
