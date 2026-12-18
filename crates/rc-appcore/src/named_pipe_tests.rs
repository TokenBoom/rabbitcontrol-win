use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::System::Threading::INFINITE;

use super::*;

#[test]
fn concurrent_pipe_server_handles_multiple_persistent_clients_and_stops_cleanly() {
    let pipe_name = format!(r"\\.\pipe\rabbitcontrol-stream-test-{}", std::process::id());
    let stop = Arc::new(OwnedEvent::new_manual_reset().expect("create stop event"));
    let mut server =
        ConcurrentPipeServer::create(&pipe_name, None, 8, MAX_LENGTH_PREFIXED_FRAME_BYTES)
            .expect("create concurrent server");

    // 验证首实例防劫持：同名再次 create 必须失败
    assert!(
        ConcurrentPipeServer::create(&pipe_name, None, 8, MAX_LENGTH_PREFIXED_FRAME_BYTES).is_err()
    );

    let stop_srv = Arc::clone(&stop);
    let srv_thread = std::thread::spawn(move || {
        let mut workers = Vec::new();
        while let Ok(Some(conn)) = server.accept(&stop_srv) {
            let stop_conn = Arc::clone(&stop_srv);
            workers.push(std::thread::spawn(move || {
                while let Ok(req) = conn.read_frame(INFINITE, &[stop_conn.raw()]) {
                    let mut reply = b"echo:".to_vec();
                    reply.extend_from_slice(&req);
                    if conn.write_frame(&reply, 2_000, &[stop_conn.raw()]).is_err() {
                        break;
                    }
                }
            }));
        }
        for w in workers {
            let _ = w.join();
        }
    });

    // 两个持久客户端并发连续收发多帧（含大载荷，验证无粘包/半包）
    let c1 = PersistentPipeClient::connect(&pipe_name, 2_000).expect("client 1 connect");
    let c2 = PersistentPipeClient::connect(&pipe_name, 2_000).expect("client 2 connect");

    let big_payload = vec![0x5Au8; 128 * 1024];
    let r1 = c1
        .round_trip(&big_payload, 2_000)
        .expect("client 1 big frame");
    assert_eq!(r1.len(), 5 + big_payload.len());
    assert_eq!(&r1[..5], b"echo:");
    assert_eq!(&r1[5..], &big_payload[..]);

    let r2 = c2.round_trip(b"hello-2", 2_000).expect("client 2 frame");
    assert_eq!(r2, b"echo:hello-2");

    let r1b = c1
        .round_trip(b"second-frame", 2_000)
        .expect("client 1 second frame");
    assert_eq!(r1b, b"echo:second-frame");

    // 触发停机事件：即使连接仍打开，服务端与工作线程应在 1 秒内无 UAF 退出
    let stop_started = Instant::now();
    stop.set();
    srv_thread.join().expect("server thread join");
    assert!(stop_started.elapsed() < Duration::from_secs(2));
    drop(c1);
    drop(c2);
}

#[test]
fn per_connection_cancel_event_unblocks_blocked_read_immediately() {
    let pipe_name = format!(r"\\.\pipe\rabbitcontrol-cancel-test-{}", std::process::id());
    let stop = Arc::new(OwnedEvent::new_manual_reset().expect("stop"));
    let conn_cancel = Arc::new(OwnedEvent::new_manual_reset().expect("conn_cancel"));
    let mut server =
        ConcurrentPipeServer::create(&pipe_name, None, 4, 65_536).expect("create server");

    let stop_srv = Arc::clone(&stop);
    let cancel_srv = Arc::clone(&conn_cancel);
    let srv_thread = std::thread::spawn(move || {
        let conn = server
            .accept(&stop_srv)
            .expect("accept ok")
            .expect("got connection");
        conn.read_frame(INFINITE, &[stop_srv.raw(), cancel_srv.raw()])
    });

    let _client = PersistentPipeClient::connect(&pipe_name, 2_000).expect("connect");
    std::thread::sleep(Duration::from_millis(50));
    let started = Instant::now();
    conn_cancel.set();
    let result = srv_thread.join().expect("join");
    assert_eq!(result, Err(PipeError::Cancelled));
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn pipe_server_wait_client_cancels_cleanly_when_stop_flips_mid_wait() {
    let pipe_name = format!(r"\\.\pipe\rabbitcontrol-legacy-stop-{}", std::process::id());
    let server = PipeServer::create(&pipe_name, 4096, None).expect("create legacy server");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let waiter = std::thread::spawn(move || {
        let ok = server.wait_client(&stop_bg);
        assert!(!ok);
    });
    std::thread::sleep(Duration::from_millis(80));
    let started = Instant::now();
    stop.store(true, Ordering::SeqCst);
    waiter.join().expect("wait_client exits without UAF");
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn write_frame_atomic_report_distinguishes_success_and_zero_bytes_delivered() {
    let pipe_name = format!(
        r"\\.\pipe\rabbitcontrol-atomic-write-{}",
        std::process::id()
    );
    let stop = Arc::new(OwnedEvent::new_manual_reset().expect("stop"));
    let mut server =
        ConcurrentPipeServer::create(&pipe_name, None, 4, 65_536).expect("create server");

    let stop_srv = Arc::clone(&stop);
    let (read_done_tx, read_done_rx) = std::sync::mpsc::channel::<()>();
    let srv_thread = std::thread::spawn(move || {
        let conn = server
            .accept(&stop_srv)
            .expect("accept ok")
            .expect("got conn");
        // 正常写入必须返回 Ok(())
        conn.write_frame_atomic_report(b"surface-ready", 2_000, &[stop_srv.raw()])
            .expect("atomic write succeeds");
        // 预置取消事件时必须确定性返回 ZeroBytesDelivered(Cancelled)
        let pre_cancelled = OwnedEvent::new_manual_reset().expect("cancel event");
        pre_cancelled.set();
        let err = conn
            .write_frame_atomic_report(b"never-sent", 2_000, &[pre_cancelled.raw()])
            .expect_err("pre-cancelled must fail");
        assert_eq!(
            err,
            AtomicWriteError::ZeroBytesDelivered(PipeError::Cancelled)
        );
        // 空载荷必须返回 ZeroBytesDelivered
        assert!(matches!(
            conn.write_frame_atomic_report(b"", 2_000, &[]),
            Err(AtomicWriteError::ZeroBytesDelivered(PipeError::Io(_)))
        ));
        // 必须等客户端读完首帧再释放服务端句柄：NPFS 在服务端句柄先关闭时会丢弃未读数据（BrokenPipe）
        let _ = read_done_rx.recv_timeout(Duration::from_secs(5));
    });

    let client = PersistentPipeClient::connect(&pipe_name, 2_000).expect("connect");
    let got = client.read_frame(2_000).expect("read surface-ready");
    assert_eq!(got, b"surface-ready");
    let _ = read_done_tx.send(());
    srv_thread.join().expect("server thread join");
}

#[test]
fn read_frame_rejects_zero_length_and_oversized_frames() {
    let pipe_name = format!(r"\\.\pipe\rabbitcontrol-bad-len-{}", std::process::id());
    let stop = Arc::new(OwnedEvent::new_manual_reset().expect("stop"));
    let mut server =
        ConcurrentPipeServer::create(&pipe_name, None, 4, 2_048).expect("create server");

    let stop_srv = Arc::clone(&stop);
    let srv_thread = std::thread::spawn(move || {
        let c1 = server.accept(&stop_srv).expect("a1").expect("conn1");
        assert!(matches!(
            c1.read_frame(2_000, &[stop_srv.raw()]),
            Err(PipeError::Io(_))
        ));
        let c2 = server.accept(&stop_srv).expect("a2").expect("conn2");
        assert!(matches!(
            c2.read_frame(2_000, &[stop_srv.raw()]),
            Err(PipeError::Io(_))
        ));
    });

    // 保持客户端句柄存活直至服务端 read_frame 读完帧头，避免客户端早退触发 Windows NPFS
    // FILE_PIPE_CLOSING_STATE / ERROR_NO_DATA 导致 accept 跳过连接。
    let send_raw_header = |len: u32| -> OwnedHandle {
        let wide = encode_wide(&pipe_name);
        let h = loop {
            match unsafe {
                windows::Win32::Storage::FileSystem::CreateFileW(
                    windows::core::PCWSTR(wide.as_ptr()),
                    windows::Win32::Storage::FileSystem::FILE_GENERIC_READ.0
                        | windows::Win32::Storage::FileSystem::FILE_GENERIC_WRITE.0,
                    windows::Win32::Storage::FileSystem::FILE_SHARE_NONE,
                    None,
                    windows::Win32::Storage::FileSystem::OPEN_EXISTING,
                    windows::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED,
                    None,
                )
            } {
                Ok(handle) => break handle,
                Err(err) if err.code() == ERROR_PIPE_BUSY.to_hresult() => unsafe {
                    let _ = WaitNamedPipeW(windows::core::PCWSTR(wide.as_ptr()), 500);
                },
                Err(err) => panic!("open raw client failed: {err}"),
            }
        };
        let h = OwnedHandle(h);
        let ev = OwnedEvent::new_manual_reset().expect("ev");
        let hdr = len.to_le_bytes();
        let _ = run_overlapped_io(h.0, ev.raw(), &[], 2_000, |ov| unsafe {
            windows::Win32::Storage::FileSystem::WriteFile(h.0, Some(&hdr), None, Some(ov))
        });
        h
    };

    let _raw1 = send_raw_header(0);
    let _raw2 = send_raw_header(4_096); // 超过服务端 max_frame_bytes=2048
    srv_thread.join().expect("server thread join");
}

#[test]
fn pipe_server_exists_tracks_live_and_absent_pipes() {
    let name = format!(
        r"\\.\pipe\rc-test-exists-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    assert!(!pipe_server_exists(&name));
    let server = ConcurrentPipeServer::create(&name, None, 2, 1024).expect("create pipe server");
    assert!(pipe_server_exists(&name));
    drop(server);
    assert!(!pipe_server_exists(&name));
}
