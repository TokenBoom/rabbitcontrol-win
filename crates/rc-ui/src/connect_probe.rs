//! 无界面连接诊断：`rabbitcontrol-win --connect-probe <设备码>`。
//!
//! 当「第二台设备」去连一个被控端，把协商结果和画面统计打印出来。用途是在**一台机器上**
//! 做端到端验证：被控端是后台进程 `rc-host-agent`（或另一个主界面实例），本进程用
//! `RC_CONFIG_DIR` 指向另一套配置目录，以同一账号登录成另一台设备，再去连它。
//!
//! ```text
//! set RC_CONFIG_DIR=D:\rc-probe-profile      # 另一套配置目录（第二台设备的身份）
//! set RC_PROBE_PASSWORD=<账号密码>            # 首次登录用；之后走会话恢复
//! rabbitcontrol-win --connect-probe 419450905 --origin https://host:21118 --email a@b.c --seconds 20
//! ```
//!
//! `--switch-fps 30`：画面起来后做一次「只切帧率」（`SetStreamParams { width: 0, height: 0, fps }`，
//! 与会话窗口画质菜单同一条路），看被控端是否照办且分辨率不变；`--auto-bitrate`：每次收到
//! 显示能力就按流像素与帧率下发自适应码率（同样与主界面一致）。
//!
//! 不渲染到窗口（解码、呈现走平台默认的离屏表面），所以锁屏时也能跑。退出码：0 = 协商成功
//! 且收到了画面；1 = 失败（原因在 stderr）；2 = 参数错误。

use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_appcore::signal_runtime::SignalRuntime;
use rc_client_core::auth_client::AuthSessionManager;
use rc_client_core::server_config::{self, ServerConnectionState};
use rc_client_core::session_bridge::{SessionCommand, SessionHandle, SessionUpdate};

use crate::biz::{auth, session as sess};

/// 等信令上线、等被控端回应的上限。
const SIGNAL_ONLINE_TIMEOUT: Duration = Duration::from_secs(20);

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let index = args.iter().position(|arg| arg == flag)?;
    args.get(index + 1).map(String::as_str)
}

/// 诊断入口。返回进程退出码。
pub fn run(args: &[String]) -> i32 {
    let Some(code) = flag_value(args, "--connect-probe") else {
        eprintln!(
            "用法：rabbitcontrol-win --connect-probe <设备码> [--seconds 20] \
             [--origin https://主机:21118 --email 邮箱]（密码用环境变量 RC_PROBE_PASSWORD）"
        );
        return 2;
    };
    let seconds: u64 = flag_value(args, "--seconds")
        .and_then(|value| value.parse().ok())
        .unwrap_or(20)
        .clamp(3, 600);
    // 第二台设备的身份必须放在另一套配置目录里：同一设备同一时刻只能有一条信令连接，
    // 用默认配置目录会把自己正在运行的主界面 / 后台进程顶下线。
    let profile = rc_client_core::config_paths::config_dir();
    if profile == rc_client_core::config_paths::user_config_dir()
        && !args.iter().any(|arg| arg == "--allow-default-profile")
    {
        eprintln!(
            "拒绝运行：当前配置目录就是默认的那一套（{}）。\n\
             请用环境变量 RC_CONFIG_DIR 指向另一个目录，让本进程成为「第二台设备」；\
             确实要占用本机身份请加 --allow-default-profile。",
            profile.display()
        );
        return 2;
    }
    match probe(code, seconds, args) {
        Ok(summary) => {
            eprintln!("[probe] 通过：{summary}");
            0
        }
        Err(err) => {
            eprintln!("[probe] 失败：{err}");
            1
        }
    }
}

/// 登录（恢复会话，或用 `--email` + `RC_PROBE_PASSWORD` 重新登录）。
fn sign_in(
    manager: &Arc<AuthSessionManager>,
    server_path: &std::path::Path,
    args: &[String],
) -> Result<auth::AccountSession, String> {
    if !manager.server_config().is_configured() {
        let origin = flag_value(args, "--origin")
            .ok_or("这套配置目录还没保存服务器，请加 --origin https://主机:21118")?;
        let ca_fp = match flag_value(args, "--ca-fingerprint") {
            Some(fp) => fp.to_string(),
            None => {
                let preview = crate::biz::settings::probe_server_only(origin, None)?;
                let detected = preview
                    .ca_fingerprint_sha256
                    .as_deref()
                    .unwrap_or("<服务器未返回 Root CA 指纹>");
                return Err(format!(
                    "首次配置服务器已强制 CA 指纹核验（fail-closed）；\
                     当前探测到 CA SHA-256：{detected}。\
                     请核对后追加 --ca-fingerprint {detected} 重试。"
                ));
            }
        };
        let _ = auth::probe_and_save_server_with_options(
            manager,
            server_path,
            origin,
            None,
            None,
            None,
            Some(&ca_fp),
            false,
        )?;
    }
    if let Some(account) = auth::restore_session(manager, server_path, false)? {
        if account.must_change_password {
            manager.wipe_local_credentials();
            return Err("该账号需要先修改初始密码后再使用无头探针。".to_string());
        }
        eprintln!("[probe] 恢复登录：{}", account.email);
        return Ok(account);
    }
    let email = flag_value(args, "--email")
        .ok_or("没有已保存的登录，请加 --email 并设置环境变量 RC_PROBE_PASSWORD")?;
    let password = std::env::var("RC_PROBE_PASSWORD")
        .ok()
        .filter(|password| !password.is_empty())
        .ok_or("没有已保存的登录：请设置环境变量 RC_PROBE_PASSWORD")?;
    let account = auth::login(manager, server_path, email, &password, false)?;
    if account.must_change_password {
        let _ = manager.logout(None);
        return Err("该账号需要先修改初始密码后再使用无头探针。".to_string());
    }
    eprintln!(
        "[probe] 登录成功：{}，本机设备码 {}",
        account.email,
        account
            .device_id
            .as_deref()
            .map(server_config::format_device_id)
            .unwrap_or_default()
    );
    Ok(account)
}

/// 等到信令上线（拿到本机设备码）。
fn wait_signal_online(runtime: &SignalRuntime) -> Result<(), String> {
    let deadline = Instant::now() + SIGNAL_ONLINE_TIMEOUT;
    loop {
        let events = runtime.poll();
        if let Some(status) = events.status {
            if let Some(err) = status.error_message {
                return Err(format!("信令：{err}"));
            }
            if status.state == ServerConnectionState::Connected && status.device_id.is_some() {
                return Ok(());
            }
        }
        if Instant::now() >= deadline {
            return Err("信令 20 秒内没有上线".to_string());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn probe(code: &str, seconds: u64, args: &[String]) -> Result<String, String> {
    rc_platform_win::register_all();
    rc_appcore::p2p_port_lease::register_hook();
    // 和主界面 / 后台进程一样：先恢复保存的出站代理，再登录、连信令——
    // 代理这条路径有没有真的生效，靠这个探针来验证（配置目录里写什么代理就走什么代理）
    let prefs =
        rc_client_core::app_prefs::load_from_path(&rc_client_core::app_prefs::default_prefs_path());
    rc_client_core::proxy::set_global_proxy_config(prefs.proxy.clone());
    match rc_client_core::proxy::resolve_effective_proxy(&prefs.proxy) {
        Ok(Some(resolved)) => eprintln!(
            "[probe] 出站代理：{}://{}",
            resolved.protocol.as_scheme(),
            rc_client_core::server_config::format_host_port(&resolved.host, resolved.port)
        ),
        Ok(None) => eprintln!("[probe] 出站代理：不使用（直连）"),
        Err(err) => return Err(format!("代理配置无效：{err}")),
    }
    let auth_runtime =
        auth::AuthRuntime::new(false, Arc::new(std::sync::atomic::AtomicBool::new(false)))?;
    let account = sign_in(&auth_runtime.manager(), &auth_runtime.server_path(), args)?;

    let runtime = SignalRuntime::new(auth_runtime.manager());
    if crate::biz::daemon_auth::is_daemon_managed_for_current_user() {
        runtime.set_token_hooks(Some(SignalRuntime::build_daemon_token_hooks(
            auth_runtime.manager(),
            Arc::new(|_| {}),
            Arc::new(|_, _| {}),
        )));
    }
    runtime.sync(true)?;
    let _ = runtime.set_wol_enabled(prefs.allow_wol);
    wait_signal_online(&runtime)?;
    eprintln!("[probe] 请求连接 {code} …");
    // 探针不带「接管」：目标正被别的设备控制时如实失败，正好用来验证服务端的这层门禁
    let grant = runtime.request_connect(code, sess::CONNECT_TIMEOUT, false)?;
    // 建连时请求的帧率（默认 60）
    let start_fps: u32 = flag_value(args, "--fps")
        .and_then(|value| value.parse().ok())
        .unwrap_or(60);
    let init_bps = sess::bitrate_preset_to_bps("14m");
    let mut still_refinement_enabled = if prefs.still_refinement_user_override {
        prefs.still_refinement_enabled
    } else {
        rc_client_core::app_prefs::default_still_refinement_for_bitrate(init_bps)
    };
    let params = sess::ConnectParams {
        password: None,
        watch_only: false,
        bitrate_bps: init_bps,
        fps: start_fps,
        initial_mouse_mode: None,
        lan_direct: None,
        lan_direct_addrs: Vec::new(),
        signal_client: runtime.signal_client(),
        signaling_proxy: None,
        self_device_id: runtime.snapshot().and_then(|s| s.device_id),
        self_device_name: sess::local_device_name(),
        still_refinement_enabled,
        codec_selection_pref: prefs.codec_selection_pref,
        connection_mode: prefs.connection_mode,
        tools_only: false,
    };
    let cfg = sess::build_session_config(&auth_runtime.manager(), grant, &params)?;
    let handle = SessionHandle::spawn(cfg);

    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut last_hud = Instant::now() - Duration::from_secs(1);
    let mut negotiated: Option<String> = None;
    let mut frames_seen = 0u32;
    let mut ended: Option<String> = None;
    // 被控端最近一次上报的（锁屏，采集挂起）及无显示输出提示
    let mut host_screen: Option<(bool, bool)> = None;
    let mut no_display_hint_seen: Option<String> = None;
    // 与会话窗口画质菜单同一条路的两项操作（见模块文档）：被控端能力、下发时刻、是否生效
    let switch_fps = flag_value(args, "--switch-fps").and_then(|value| value.parse::<u32>().ok());
    let auto_bitrate = args.iter().any(|arg| arg == "--auto-bitrate");
    let mut quality = sess::QualityState::default();
    let mut switch_sent_at: Option<Instant> = None;
    let mut switch_confirmed = false;
    let mut auto_sent_bps = 0u32;
    while Instant::now() < deadline && ended.is_none() {
        while let Some(update) = handle.try_recv_update() {
            match update {
                SessionUpdate::Connecting { phase, .. } => {
                    eprintln!("[probe] 连接中：{}", sess::connect_phase_text(&phase))
                }
                SessionUpdate::Negotiated {
                    width,
                    height,
                    fps,
                    bitrate_bps,
                    backend,
                    transport,
                    mtls_active,
                    ..
                } => {
                    let text = format!(
                        "{width}x{height} @ {fps} fps · {} kbps · 解码/呈现 {backend} · 传输 {transport} · mTLS {mtls_active}",
                        bitrate_bps / 1000
                    );
                    eprintln!("[probe] 已协商：{text}");
                    negotiated = Some(text);
                }
                SessionUpdate::Hud(hud) => {
                    if Instant::now().duration_since(last_hud) < Duration::from_millis(900) {
                        continue;
                    }
                    last_hud = Instant::now();
                    if hud.fps > 0.0 {
                        frames_seen += 1;
                    }
                    eprintln!(
                        "[probe] HUD {}：{:.1} fps · {:.0} kbps · 往返 {:?} ms · 端到端 {:?} ms · 丢包 {:.2}% · {}",
                        hud.elapsed,
                        hud.fps,
                        hud.bitrate_kbps,
                        hud.rtt_ms,
                        hud.frame_ms,
                        hud.loss_pct,
                        hud.resolution_label
                    );
                    // 画面稳定了几次统计之后再切帧率
                    if let (Some(target), None) = (switch_fps, switch_sent_at) {
                        if frames_seen >= 3 {
                            match sess::clamp_stream_request(0, 0, target, &quality) {
                                Some((width, height, fps)) => {
                                    eprintln!(
                                        "[probe] 下发只切帧率：SetStreamParams {{ width: {width}, height: {height}, fps: {fps} }}"
                                    );
                                    handle.send(SessionCommand::SetStreamParams { width, height, fps });
                                    switch_sent_at = Some(Instant::now());
                                }
                                None => eprintln!(
                                    "[probe] 只切帧率 {target} fps 被预钳制拒绝（被控端最高 {} fps）",
                                    quality.max_fps
                                ),
                            }
                        }
                    }
                }
                SessionUpdate::DisplayConfig {
                    width,
                    height,
                    fps,
                    native_width,
                    native_height,
                    max_fps,
                    presets,
                    codec,
                    supported_codecs,
                    display_width,
                    display_height,
                    display_hidpi,
                    ..
                } => {
                    quality = sess::QualityState {
                        presets: presets.clone(),
                        width,
                        height,
                        fps,
                        max_fps,
                        native_width,
                        native_height,
                        display_width,
                        display_height,
                        display_hidpi,
                        codec: codec.clone(),
                        supported_codecs: supported_codecs.clone(),
                        ..Default::default()
                    };
                    let presets: Vec<&str> = presets.iter().map(|p| p.label.as_str()).collect();
                    eprintln!(
                        "[probe] 显示能力：流 {width}×{height}@{fps}（最高 {max_fps}）· 逻辑档位 {display_width}×{display_height}{} · 原生 {native_width}×{native_height} · 编码 {} · 可选 {supported_codecs:?} · 预设 {presets:?}",
                        if display_hidpi { " HiDPI" } else { "" },
                        codec.as_deref().unwrap_or("")
                    );
                    if let Some(sent_at) = switch_sent_at {
                        if Some(fps) == switch_fps {
                            switch_confirmed = true;
                            eprintln!(
                                "[probe] 只切帧率生效（{} ms 后被控端回报）：{width}×{height}@{fps}",
                                sent_at.elapsed().as_millis()
                            );
                        }
                    }
                    if auto_bitrate && width > 0 && height > 0 && fps > 0 {
                        let bps = sess::recommended_auto_bitrate(width, height, fps);
                        if bps != auto_sent_bps {
                            auto_sent_bps = bps;
                            eprintln!("[probe] 自适应码率：{width}×{height}@{fps} → SetBitrate {{ bps: {bps} }}");
                            handle.send(SessionCommand::SetBitrate { bps });
                            if !prefs.still_refinement_user_override {
                                let next_still =
                                    rc_client_core::app_prefs::default_still_refinement_for_bitrate(
                                        bps,
                                    );
                                if still_refinement_enabled != next_still {
                                    still_refinement_enabled = next_still;
                                    eprintln!("[probe] 自适应码率联动文字锐化：{bps} bps → SetStillRefinementEnabled {{ enabled: {next_still} }}");
                                    handle.set_still_refinement_enabled(next_still);
                                }
                            }
                        }
                    }
                }
                // core v0.2.63 的 HostScreenState 多了 macOS 专属字段（登录窗口 / 用户名 / 解锁支持），win 忽略
                SessionUpdate::HostScreenState {
                    locked,
                    capture_suspended,
                    no_display_output,
                    no_display_hint,
                    ..
                } => {
                    if no_display_output {
                        let hint_text =
                            no_display_hint.unwrap_or_else(|| "被控端没有活动显示输出".to_string());
                        if no_display_hint_seen.as_deref() != Some(hint_text.as_str()) {
                            eprintln!("[probe] 远端无显示输出：{hint_text}");
                            no_display_hint_seen = Some(hint_text);
                        }
                    } else {
                        no_display_hint_seen = None;
                        if host_screen != Some((locked, capture_suspended)) {
                            host_screen = Some((locked, capture_suspended));
                            eprintln!(
                                "[probe] 远端状态：锁屏 {locked} · 采集挂起 {capture_suspended}{}",
                                sess::host_screen_hint(locked, capture_suspended)
                                    .map(|hint| format!("（{hint}）"))
                                    .unwrap_or_default()
                            );
                        }
                    }
                }
                SessionUpdate::Ended { reason, .. } => ended = Some(reason),
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    sess::disconnect(&handle);
    sess::join_session(handle);
    runtime.stop();
    drop(account);

    if let Some(reason) = ended {
        return Err(format!("会话提前结束：{reason}"));
    }
    let negotiated = negotiated.ok_or("没有完成协商（被控端没有回应，或握手失败）")?;
    if switch_fps.is_some() && !switch_confirmed {
        return Err(format!(
            "已协商（{negotiated}），但下发 (0, 0, {switch_fps:?}) 只切帧率后被控端没有照办"
        ));
    }
    if frames_seen == 0 {
        let suspended = no_display_hint_seen
            .as_deref()
            .or_else(|| {
                host_screen
                    .and_then(|(locked, suspended)| sess::host_screen_hint(locked, suspended))
            })
            .map(|hint| format!("；{hint}"))
            .unwrap_or_default();
        return Err(format!(
            "已协商（{negotiated}），但 {seconds} 秒内没有收到任何画面（帧率始终为 0）{suspended}"
        ));
    }
    let switched = if switch_fps.is_some() {
        format!("；只切帧率到 {switch_fps:?} fps 生效")
    } else {
        String::new()
    };
    Ok(format!(
        "{negotiated}；{frames_seen} 次统计都收到了画面{switched}"
    ))
}
