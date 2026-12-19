//! 会话编排（GUI-free）：信令连接请求 → [`UiSessionConfig`] 组装 →
//! [`SessionHandle`] 启动，以及给 UI 消费的画质菜单 / HUD 纯逻辑。
//!
//! 阻塞式 `request_connect` 必须由调用方放在后台线程执行（见
//! `app.rs` 的线程模型）；本模块只提供纯组装与轮询语义，不引用
//! windows 类型，可单测。
//!
//! # Retina 的两套尺寸（core v0.2.9）
//!
//! 控 macOS Retina 被控端时，`presets` 是显示器的**逻辑档位**（如 `1512×982 (HiDPI)`），
//! 而 `width×height` 是实际视频流的**物理像素**（如 `3024×1964`）。被控端用
//! `display_width / display_height / display_hidpi` 告诉控制端当前生效的是哪个逻辑档位
//! （旧被控端不上报，为 0）。所以：菜单的勾按逻辑档位去匹配预设；只切帧率时宽高发 0，
//! 绝不能把逻辑分辨率发回去——那会关掉被控端的自动物理直出。语义与 macOS v0.2.8+ 一致。

use std::time::Duration;

use rc_client_core::app_prefs::{self, ConnectionMode};
use rc_client_core::auth_client::AuthSessionManager;
use rc_client_core::codec_selector::CodecSelectionPref;
use rc_client_core::display_ctrl::{
    base64_decode, partition_presets_for_menu, DisplayDescriptor, DisplayPreset,
    HighRefreshAdvisory, HighRefreshLevel, StreamCodec,
};
use rc_client_core::hud::HudSnapshot;
use rc_client_core::input_bridge::{self, UiInputEvent};
use rc_client_core::relay_transport::SessionMtlsBundle;
use rc_client_core::session_bridge::{
    NetworkDiagnostics, SessionHandle, SessionUpdate, UiSessionConfig,
};
use rc_client_core::signal_client::{ActiveControllerSummary, ConnectGrant, SignalClientHandle};
use rc_session::auth::OwnerTicketSigner;

/// 连接参数（UI → 后台线程的纯值包）。
#[derive(Clone)]
pub struct ConnectParams {
    /// 可选会话密码。
    pub password: Option<String>,
    /// 仅观看。
    pub watch_only: bool,
    /// 请求码率（bps）。
    pub bitrate_bps: u32,
    /// 请求帧率。
    pub fps: u32,
    /// 首连鼠标模式覆盖（仅 `"remote"` / `"local"`；默认 `"smart"` 或观看模式传 `None`，避免首连额外重建管线）。
    pub initial_mouse_mode: Option<String>,
    /// LAN 直连候选地址（可选单地址兼容入口）。
    pub lan_direct: Option<String>,
    /// 局域网直连多地址候选（按优先级排序，用于双栈并发竞速）。
    pub lan_direct_addrs: Vec<std::net::SocketAddr>,
    /// 信令客户端句柄（core v0.2.6+：P2P → 中继降级时用它重新申请中继）。
    pub signal_client: Option<std::sync::Arc<SignalClientHandle>>,
    /// 代理模式下的跨进程信令代理（Tier 2b TCP P2P 与运行期 Relay 令牌续签）。
    pub signaling_proxy:
        Option<std::sync::Arc<dyn rc_client_core::session_bridge::SessionSignalingProxy>>,
    /// 本端作为控制端的身份（core v0.2.8：被控端展示「谁在控制」）：设备码与设备名。
    /// 没拿到设备码（信令还没连上）时为 `None`，不上报。
    pub self_device_id: Option<String>,
    /// 本端设备名（计算机名）。
    pub self_device_name: Option<String>,
    /// 「静止画面无损文字锐化」（设置页开关，core v0.2.17）。
    pub still_refinement_enabled: bool,
    /// 编解码选型偏好模式（自动 / 办公清晰 / 低延迟）。
    pub codec_selection_pref: CodecSelectionPref,
    /// 连接路由策略（自动 / 仅P2P / 强制中继）。
    pub connection_mode: ConnectionMode,
    /// 纯工具后台会话模式（不启动音视频画面流，可随时原地热升级桌面）。
    pub tools_only: bool,
}

impl std::fmt::Debug for ConnectParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectParams")
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("watch_only", &self.watch_only)
            .field("bitrate_bps", &self.bitrate_bps)
            .field("fps", &self.fps)
            .field("initial_mouse_mode", &self.initial_mouse_mode)
            .field("lan_direct", &self.lan_direct)
            .field("lan_direct_addrs", &self.lan_direct_addrs)
            .field("has_signal_client", &self.signal_client.is_some())
            .field("has_signaling_proxy", &self.signaling_proxy.is_some())
            .field("self_device_id", &self.self_device_id)
            .field("self_device_name", &self.self_device_name)
            .field("still_refinement_enabled", &self.still_refinement_enabled)
            .field("codec_selection_pref", &self.codec_selection_pref)
            .field("connection_mode", &self.connection_mode)
            .field("tools_only", &self.tools_only)
            .finish()
    }
}

/// `request_connect` 阻塞上限。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

fn build_mtls_and_signer(
    manager: &AuthSessionManager,
    owner_grant: Option<&rc_client_core::cert_manager::OwnerGrantPayload>,
) -> Result<
    (
        SessionMtlsBundle,
        Option<std::sync::Arc<dyn OwnerTicketSigner>>,
    ),
    String,
> {
    let mtls_config = rc_appcore::host::build_mtls(manager)?;
    let cert_manager = manager.cert_manager();

    let owner_signer = owner_grant
        .cloned()
        .map(|grant| cert_manager.create_owner_ticket_signer(grant))
        .transpose()?
        .map(|signer| std::sync::Arc::new(signer) as std::sync::Arc<dyn OwnerTicketSigner>);
    Ok((mtls_config, owner_signer))
}

/// 组装 `UiSessionConfig`：凭据 + mTLS 束 + Owner 免密签名器。
///
/// 全路径无条件强制开启 mTLS 1.3，并校验目标为 9 位数字设备码。
fn collect_lan_direct_candidates(params: &ConnectParams) -> Vec<std::net::SocketAddr> {
    if params.connection_mode == ConnectionMode::TcpRelay {
        return Vec::new();
    }
    let mut addrs = params.lan_direct_addrs.clone();
    if let Some(primary) = params
        .lan_direct
        .as_deref()
        .and_then(|addr| addr.parse::<std::net::SocketAddr>().ok())
    {
        if !addrs.contains(&primary) {
            addrs.insert(0, primary);
        }
    }
    addrs
}

/// 从 `AppPrefs` 解析首次建连时的帧率与初始鼠标模式（纯函数，便于单测）。
///
/// - 分辨率故意保持 `0×0`（与 macOS `stream_menus_ui` 一致：首次连接保持被控端原始/Retina 2× 物理直出，
///   不将历史全局分辨率跨设备覆盖到另一台被控端；用户手动切换的分辨率仍持久化在 `AppPrefs` 中）。
/// - `fps` 校验落在 `MIN_FPS..=MAX_FPS`，越界时回落 `DEFAULT_FPS`（60）。
/// - `initial_mouse_mode` 仅在非观看模式且为 `"remote"` / `"local"` 时携带，避免首连多一次采集/编码重建。
pub fn resolve_connect_stream_prefs(
    prefs: &app_prefs::AppPrefs,
    watch_only: bool,
) -> (u32, Option<String>) {
    let fps = if (app_prefs::MIN_FPS..=app_prefs::MAX_FPS).contains(&prefs.fps) {
        prefs.fps
    } else {
        app_prefs::DEFAULT_FPS
    };
    let initial_mouse_mode = if watch_only {
        None
    } else {
        rc_client_core::display_ctrl::sanitize_initial_mouse_mode(&prefs.mouse_mode)
            .map(str::to_string)
    };
    (fps, initial_mouse_mode)
}

/// 根据信令授予构建控制端会话配置。
pub fn build_session_config(
    manager: &AuthSessionManager,
    grant: ConnectGrant,
    params: &ConnectParams,
) -> Result<UiSessionConfig, String> {
    let target_device_id = grant.target_id.trim().to_string();
    if target_device_id.len() != 9 || !target_device_id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(rc_appcore::auth_text::ui_error_text(
            &rc_appcore::auth_text::validation_ui_error("仅支持通过 9 位设备码建立 mTLS 加密连接"),
        ));
    }
    let (mtls_config, owner_signer) = build_mtls_and_signer(manager, grant.owner_grant.as_ref())?;

    let lan_direct_addrs = collect_lan_direct_candidates(params);
    let lan_direct_addr = lan_direct_addrs.first().copied();
    Ok(UiSessionConfig {
        signal_client: params.signal_client.clone(),
        signaling_proxy: params.signaling_proxy.clone(),
        target_device_id: Some(target_device_id),
        connect_addr: grant
            .peer_public_addr
            .clone()
            .and_then(|addr| addr.parse().ok())
            .unwrap_or_else(|| std::net::SocketAddr::from(([127, 0, 0, 1], 9901))),
        relay_grant: Some(grant),
        password: params.password.clone(),
        watch_only: params.watch_only,
        // 单会话架构：不出站剪贴板焦点门控（None = core 沿用原单会话行为；
        // 1-to-N 多设备并发远控落地时再按焦点注入 ClipboardOutboundGate，见 win#29）
        clipboard_outbound_gate: None,
        // 首次连接保持 0×0（与 macOS 一致：保留被控端原生分辨率与 Retina 2× 自动物理直出）
        width: 0,
        height: 0,
        fps: params.fps,
        bitrate_bps: params.bitrate_bps,
        prefer_hardware: true,
        // 真后端里再选一次：解码走不走显卡（core v0.2.16 把它和「用不用真后端」拆开了）。
        prefer_hardware_decode: true,
        clipboard_enabled: true,
        connection_mode: params.connection_mode,
        tools_only: params.tools_only,
        audio_enabled: !params.tools_only,
        encrypt_connection: true,
        mtls_config: Some(mtls_config),
        owner_grant: None,
        owner_signer,
        lan_direct_addr,
        lan_direct_addrs,
        force_relay: params.connection_mode == ConnectionMode::TcpRelay,
        self_device_id: params.self_device_id.clone(),
        self_device_name: params.self_device_name.clone(),
        self_os: None,
        still_refinement_enabled: params.still_refinement_enabled,
        codec_selection_pref: params.codec_selection_pref,
        initial_mouse_mode: params.initial_mouse_mode.clone(),
    })
}

/// 解析 `data:image/...;base64,...` 图像载荷；非图像 MIME 或解码失败返回 `None`。
pub fn parse_data_url_image(data_url: &str) -> Option<Vec<u8>> {
    let rest = data_url.trim().strip_prefix("data:")?;
    let (meta, body) = rest.split_once(',')?;
    let meta_lower = meta.to_ascii_lowercase();
    if !meta_lower.starts_with("image/") || !meta_lower.contains(";base64") {
        return None;
    }
    let clean: String = body.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let decoded = base64_decode(&clean)?;
    (!decoded.is_empty()).then_some(decoded)
}

/// 将已落盘的壁纸文件名与设备名记录到 `AppPrefs.device_snapshots`（纯内存变更，适合放入跨进程 RMW 闭包的无 I/O 路径）。
pub fn record_device_wallpaper_snapshot(
    prefs: &mut app_prefs::AppPrefs,
    device_key: &str,
    device_name: Option<&str>,
    file: &str,
) {
    let now_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let entry = prefs
        .device_snapshots
        .entry(device_key.to_string())
        .or_default();
    if let Some(name) = device_name.map(str::trim).filter(|s| !s.is_empty()) {
        entry.name = name.to_string();
    }
    entry.wallpaper_file = Some(file.to_string());
    if now_ts > 0 {
        entry.last_connected_ts = now_ts;
    }
}

/// 解析并写入设备壁纸缩略图，返回落盘文件名（调用方负责保存 `AppPrefs`；供测试端到端校验）。
#[cfg(test)]
pub fn save_device_wallpaper_snapshot(
    prefs: &mut app_prefs::AppPrefs,
    device_key: &str,
    device_name: Option<&str>,
    data_url: &str,
    wallpapers_dir: &std::path::Path,
) -> Option<String> {
    let bytes = parse_data_url_image(data_url)?;
    let file = app_prefs::save_device_wallpaper(wallpapers_dir, device_key, &bytes).ok()?;
    record_device_wallpaper_snapshot(prefs, device_key, device_name, &file);
    Some(file)
}

/// 本端设备名（计算机名）：被控端展示「谁在控制」用。取不到时为 `None`，不上报。
pub fn local_device_name() -> Option<String> {
    std::env::var("COMPUTERNAME")
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
}

/// 一个码率档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitratePreset {
    /// 档位名（与 core `AppPrefs::bitrate_preset` 认的一致）。
    pub name: &'static str,
    /// 菜单上的文案。
    pub label: &'static str,
    /// 下发的码率（bps）；自适应是 0——不下发固定值，按分辨率与帧率动态调，见
    /// [`recommended_auto_bitrate`]。
    pub bps: u32,
}

/// 码率档位（设置页「画质偏好」与会话窗口「码率」共用，顺序即菜单顺序）。
///
/// 自适应 / 流畅 4M / 8M / 14M / 30M / 60M / 100M / 150M。「流畅 4M」是 core v0.2.16 加的，
/// 给弱网用；后三档是 core v0.2.9 为 Retina 2× 流（`3024×1964@90` 要 80 Mbps）加的。
pub const BITRATE_PRESETS: [BitratePreset; 8] = [
    BitratePreset {
        name: "auto",
        label: "自适应",
        bps: 0,
    },
    BitratePreset {
        name: "4m",
        label: "流畅 4 Mbps",
        bps: 4_000_000,
    },
    BitratePreset {
        name: "8m",
        label: "8 Mbps",
        bps: 8_000_000,
    },
    BitratePreset {
        name: "14m",
        label: "14 Mbps",
        bps: 14_000_000,
    },
    BitratePreset {
        name: "30m",
        label: "30 Mbps",
        bps: 30_000_000,
    },
    BitratePreset {
        name: "60m",
        label: "60 Mbps",
        bps: 60_000_000,
    },
    BitratePreset {
        name: "100m",
        label: "100 Mbps",
        bps: 100_000_000,
    },
    BitratePreset {
        name: "150m",
        label: "150 Mbps",
        bps: 150_000_000,
    },
];

/// 自适应档建连时的起步码率：还不知道流尺寸，先给 core 的默认码率（v0.2.12 起是 14 Mbps，
/// 以前是 30 Mbps）。拿到流的分辨率与帧率后再按 [`recommended_auto_bitrate`] 重算。
pub fn auto_start_bitrate_bps() -> u32 {
    app_prefs::DEFAULT_BITRATE_BPS
}

/// 码率档位 → bps；自适应与不认识的档位按起步码率（固定档位认不出时不能给 0）。
pub fn bitrate_preset_to_bps(preset: &str) -> u32 {
    BITRATE_PRESETS
        .iter()
        .find(|known| known.name == preset)
        .filter(|known| known.bps > 0)
        .map_or_else(auto_start_bitrate_bps, |known| known.bps)
}

/// 自适应档按流像素与帧率的推荐码率（core 的单一真源，与 macOS 同一张表）：
/// 像素率 ≥ 700M → 36 Mbps、≥ 450M → 24、≥ 300M → 16、≥ 150M → 14、其余 10
/// （core v0.2.14 校准过的档位；之前是 14–120 Mbps，实网 UDP 直连时轻载也会被抬到 35 Mbps 以上）。
/// 例如 `3024×1964@60` → 16 Mbps、`@90` → 24 Mbps、`@120` → 36 Mbps，`1080p60` → 10 Mbps。
pub fn recommended_auto_bitrate(width: u32, height: u32, fps: u32) -> u32 {
    app_prefs::recommended_auto_bitrate_bps(width, height, fps)
}

/// UI 侧会话状态快照（由 [`SessionUpdate`] 归纳，纯值便于跨线程）。
#[derive(Debug, Clone, PartialEq)]
pub enum SessionView {
    /// 未在会话中。
    Idle,
    /// 连接中（阶段文案）。
    Connecting(String),
    /// 已协商（后端标签 / 传输方式 / 分辨率 / 链路 IP 与指纹）。
    Negotiated {
        width: u32,
        height: u32,
        fps: u32,
        backend: String,
        transport: String,
        mtls_active: bool,
        watch_only: bool,
        local_ip: Option<String>,
        remote_ip: Option<String>,
        peer_cert_fingerprint: Option<String>,
    },
    /// 已结束（原因）。
    Ended(String),
}

/// 由 [`SessionUpdate`] 归纳 UI 状态（纯函数，便于单测）。
pub fn view_state_of(update: &SessionUpdate, current: &SessionView) -> SessionView {
    match update {
        SessionUpdate::Connecting { phase, watch_only } => {
            let _ = watch_only;
            SessionView::Connecting(connect_phase_text(phase))
        }
        SessionUpdate::Negotiated {
            width,
            height,
            fps,
            backend,
            transport,
            mtls_active,
            watch_only,
            local_ip,
            remote_ip,
            peer_cert_fingerprint,
            ..
        } => SessionView::Negotiated {
            width: *width,
            height: *height,
            fps: *fps,
            backend: backend.clone(),
            transport: transport.clone(),
            mtls_active: *mtls_active,
            watch_only: *watch_only,
            local_ip: local_ip.clone(),
            remote_ip: remote_ip.clone(),
            peer_cert_fingerprint: peer_cert_fingerprint.clone(),
        },
        SessionUpdate::Reconnecting {
            attempt,
            max_attempts,
            reason,
        } => SessionView::Connecting(format!("重连中 {attempt}/{max_attempts}：{reason}")),
        SessionUpdate::Ended {
            reason, ui_error, ..
        } => {
            // v0.2.2 UiError 集成：优先用结构化错误标题+建议
            match ui_error {
                Some(err) => {
                    let mut text = err.title.clone();
                    if !err.suggestion.is_empty() {
                        text.push_str(&format!("（{}）", err.suggestion));
                    }
                    SessionView::Ended(text)
                }
                None => SessionView::Ended(reason.clone()),
            }
        }
        SessionUpdate::MediaState { .. } | SessionUpdate::MediaResumed { .. } => {
            // 音频/视频暂停恢复状态：HUD/状态条可选展示，v1 不改变视图状态
            current.clone()
        }
        SessionUpdate::ToolPermissionDenied { .. } => {
            // 工具权限被拒：不改变连接状态（工具面板自行提示）
            current.clone()
        }
        SessionUpdate::ToolPermissionsUpdated { .. } => current.clone(),
        SessionUpdate::NetworkDiagnostics(_) => {
            // 低频网络诊断快照独立缓存与渲染，绝不覆盖主连接生命周期视图状态
            current.clone()
        }
        SessionUpdate::WindowModeCapabilities(_)
        | SessionUpdate::WindowAppsList { .. }
        | SessionUpdate::WindowAppIcons { .. }
        | SessionUpdate::WindowLiveIcon { .. }
        | SessionUpdate::WindowOpenResult { .. }
        | SessionUpdate::WindowTopology { .. }
        | SessionUpdate::WindowNotification { .. }
        | SessionUpdate::WindowBadge { .. }
        | SessionUpdate::WindowDropEvent(_) => {
            // 单应用窗口模式事件族独立消费，不覆盖顶层连接/协商状态快照
            current.clone()
        }
        SessionUpdate::DisplayConfig {
            width, height, fps, ..
        } => match current {
            SessionView::Negotiated {
                width: cur_w,
                height: cur_h,
                fps: cur_fps,
                backend,
                transport,
                mtls_active,
                watch_only,
                local_ip,
                remote_ip,
                peer_cert_fingerprint,
            } => SessionView::Negotiated {
                width: if *width > 0 { *width } else { *cur_w },
                height: if *height > 0 { *height } else { *cur_h },
                fps: if *fps > 0 { *fps } else { *cur_fps },
                backend: backend.clone(),
                transport: transport.clone(),
                mtls_active: *mtls_active,
                watch_only: *watch_only,
                local_ip: local_ip.clone(),
                remote_ip: remote_ip.clone(),
                peer_cert_fingerprint: peer_cert_fingerprint.clone(),
            },
            _ => current.clone(),
        },
        other => {
            let _ = other;
            current.clone()
        }
    }
}

/// 会话画质状态（由 `SessionUpdate::DisplayConfig` 归纳；被控端权威数据）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct QualityState {
    /// 被控端预设列表，由高到低（逻辑档位，带「原生 / HiDPI」标记）。
    pub presets: Vec<DisplayPreset>,
    /// 当前生效的视频流宽（物理像素）。
    pub width: u32,
    /// 当前生效的视频流高（物理像素）。
    pub height: u32,
    /// 当前生效帧率。
    pub fps: u32,
    /// 被控端允许的最高帧率。
    pub max_fps: u32,
    /// 被控端主显示器的原生逻辑宽 / 高（v0.2.9；旧被控端为 0）。
    pub native_width: u32,
    pub native_height: u32,
    /// 当前生效的显示器逻辑宽 / 高（v0.2.9 Retina 分离；旧被控端为 0，此时与流尺寸同义）。
    pub display_width: u32,
    pub display_height: u32,
    /// 当前显示器档位是 HiDPI / Retina 缩放（物理像素多于逻辑像素）。
    pub display_hidpi: bool,
    /// 当前编码器（`"h264"` / `"hevc"` / `"av1"`；旧版被控端未上报时 `None`）。
    pub codec: Option<String>,
    /// 被控端支持编码器列表（如 `["hevc", "h264"]`）。
    pub supported_codecs: Vec<String>,
    /// 控制端硬件解码路径是否支持 HEVC。
    pub client_supports_hevc: bool,
    /// 控制端硬件解码路径是否支持 AV1。
    pub client_supports_av1: bool,
    /// Core 评估的高刷建议（含 `can_enable_hevc` 一键升级能力与推荐分辨率）。
    pub advisory: HighRefreshAdvisory,
    /// 对端是否支持静止画面无损文字锐化。
    pub peer_supports_still_refinement: Option<bool>,
    /// 对端是否具备真 RGB 采集能力（`RefinementCapability.true_rgb_capture`）。
    pub peer_true_rgb_capture: Option<bool>,
    /// 当前生效鼠标模式（`"smart"` / `"remote"` / `"local"`；未上报时 `None`）。
    pub mouse_mode: Option<String>,
    /// 可用显示器列表 `(display_id, 展示名)`（M3.8）。
    pub displays: Vec<(u32, String)>,
    /// 完整显示器描述列表（含原生、虚拟屏标记）。
    pub display_items: Vec<DisplayDescriptor>,
    /// 当前采集的显示器 ID。
    pub active_display_id: u32,
    /// 算力自适应降档原因码。
    pub adaptive_reason: Option<String>,
    /// 自适应降档前原始请求宽度。
    pub requested_width: Option<u32>,
    /// 自适应降档前原始请求高度。
    pub requested_height: Option<u32>,
    /// 自适应降档前原始请求帧率。
    pub requested_fps: Option<u32>,
    /// 被控端当前采集后端标签。
    pub capture_backend: Option<String>,
    /// 被控端当前编码器是否启用硬件加速。
    pub encoder_hardware: Option<bool>,
    /// `codec_choice_v1` 会话态编解码能力与两阶段切换权威快照。
    pub codec_choice: Option<rc_client_core::session_bridge::CodecChoiceSnapshot>,
}

/// 鼠标模式候选（固定顺序，与下拉框索引一一对应）。
pub const MOUSE_MODES: [(&str, &str); 3] = [
    ("smart", "智能跟踪"),
    ("remote", "远程光标"),
    ("local", "本地光标"),
];

/// 远端光标的形状状态：被控端在「智能跟踪」下推来的 `SessionUpdate::CursorShapeState`。
///
/// 位图只在**新形状**时带一次（按 `shape_id` 去重），之后只推可见性和标识。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCursor {
    /// 远端的光标此刻可见。
    pub visible: bool,
    /// 有自定义形状（没有就是系统默认的那一张）。
    pub has_custom_shape: bool,
    /// 形状标识（像素一样的形状永远同一个数；0 = 没有自定义形状）。
    pub shape_id: u64,
    /// 位图宽（像素）。
    pub width: u32,
    /// 位图高（像素）。
    pub height: u32,
    /// 热点（像素，相对左上角）。
    pub hotspot_x: i32,
    /// 热点（像素，相对左上角）。
    pub hotspot_y: i32,
    /// 远端位图相对逻辑点的缩放百分比（0 表示未上报）。
    pub scale_pct: u16,
    /// 新形状的位图：RGBA8 的 Base64；形状没变时为 `None`。
    pub rgba_b64: Option<String>,
}

/// 会话舞台上的系统光标该怎么显示（与 macOS `syncCursorVisibility` 同一套规则）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorPolicy {
    /// 系统默认光标：本地模式、仅观看、远端光标不可见、或者还没有自定义形状。
    Default,
    /// 隐藏本地光标：「远程光标」时光标在画面里，本地的不显示。
    Hidden,
    /// 本地指针 + 远端的形状：「智能跟踪」时指针跟着本地鼠标走（画面不动也跟手），
    /// 形状用被控端推来的那一张。
    RemoteShape {
        /// 用哪个形状。
        shape_id: u64,
        /// 远端光标位图相对逻辑点的缩放百分比（0 表示未上报）。
        scale_pct: u16,
    },
}

/// 舞台上的系统光标按什么策略显示。
///
/// - `remote`：隐藏本地光标，光标在画面里。仅观看的会话也一样——不藏会同时看到两个指针；
/// - `smart`（而且本端在控制、不是仅观看）：远端光标可见、有自定义形状时用远端的形状；
///   对端没推过形状、或光标藏着（打字时有些程序会藏光标）就退回系统默认——不能把本地的
///   光标藏没了，否则用户找不到自己的指针；
/// - 其余（`local`、仅观看下的 `smart`、旧版被控端没上报模式）：系统默认。
pub fn cursor_policy(
    mouse_mode: Option<&str>,
    cursor: Option<&RemoteCursor>,
    controlling: bool,
) -> CursorPolicy {
    match mouse_mode {
        Some("remote") => CursorPolicy::Hidden,
        Some("smart") if controlling => match cursor {
            Some(cursor) if cursor.visible && cursor.has_custom_shape && cursor.shape_id != 0 => {
                CursorPolicy::RemoteShape {
                    shape_id: cursor.shape_id,
                    scale_pct: cursor.scale_pct,
                }
            }
            _ => CursorPolicy::Default,
        },
        _ => CursorPolicy::Default,
    }
}

impl RemoteCursor {
    /// 从会话更新里取出来；不是光标形状状态返回 `None`。
    pub fn from_update(update: &SessionUpdate) -> Option<Self> {
        let SessionUpdate::CursorShapeState {
            visible,
            has_custom_shape,
            shape_id,
            width,
            height,
            hotspot_x,
            hotspot_y,
            scale_pct,
            rgba_b64,
        } = update
        else {
            return None;
        };
        Some(Self {
            visible: *visible,
            has_custom_shape: *has_custom_shape,
            shape_id: *shape_id,
            width: *width,
            height: *height,
            hotspot_x: *hotspot_x,
            hotspot_y: *hotspot_y,
            scale_pct: *scale_pct,
            rgba_b64: rgba_b64.clone(),
        })
    }

    /// 位图（BGRA、直通 alpha、行从上到下），给系统光标用。没带位图、解不出来、长度和
    /// 尺寸对不上，或者**整张全透明**，返回 `None`。
    ///
    /// 全透明的位图当它没有形状（core v0.2.18 的智能鼠标修复，与 macOS `session-input.js`
    /// 的 `maxAlpha === 0` 同一条规则）：被控端偶尔会推来一张看不见的「隐形」形状，拿它建
    /// 系统光标的话本地的指针就没了。规则是「智能跟踪」下**永远不藏本地光标**，没有能用的
    /// 形状就退回系统箭头；只有「远程光标」模式才藏（光标在画面里）。
    pub fn image(&self) -> Option<rc_win32core::cursor::CursorImage> {
        let rgba = rc_client_core::display_ctrl::base64_decode(self.rgba_b64.as_deref()?)?;
        let expected = (self.width as usize)
            .checked_mul(self.height as usize)?
            .checked_mul(4)?;
        if self.width == 0 || self.height == 0 || self.width > 512 || self.height > 512 {
            return None;
        }
        if rgba.len() != expected || rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 0) {
            return None;
        }
        let bgra: Vec<u8> = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|px| [px[2], px[1], px[0], px[3]])
            .collect();
        Some(rc_win32core::cursor::CursorImage {
            width: self.width,
            height: self.height,
            hotspot_x: self.hotspot_x,
            hotspot_y: self.hotspot_y,
            bgra,
        })
    }

    /// 按本地屏幕 DPI 缩放比例重采样后的系统光标位图。
    pub fn scaled_image(&self, local_scale_pct: u16) -> Option<rc_win32core::cursor::CursorImage> {
        self.image().map(|img| {
            rc_win32core::cursor::scale_cursor_image(img, self.scale_pct, local_scale_pct)
        })
    }
}

/// 两个尺寸是否是同一档位（都非零，且宽高各差不超过 2 像素——偶数对齐会差 1–2）。
fn size_matches(a_width: u32, a_height: u32, b_width: u32, b_height: u32) -> bool {
    a_width > 0
        && a_height > 0
        && b_width > 0
        && b_height > 0
        && a_width.abs_diff(b_width) <= 2
        && a_height.abs_diff(b_height) <= 2
}

impl QualityState {
    /// 匹配预设、判断「当前档位」用的是哪一套尺寸：被控端报了逻辑档位就用逻辑档位
    /// （预设是逻辑档位，流是物理像素，拿流去比永远对不上）；否则退回流尺寸。
    fn current_size(&self) -> (u32, u32) {
        let by_display =
            !self.presets.is_empty() && self.display_width > 0 && self.display_height > 0;
        if by_display {
            (self.display_width, self.display_height)
        } else {
            (self.width, self.height)
        }
    }

    /// 当前档位在 `presets` 里的下标；对不上返回 `None`（与 macOS `isPresetActive` 同一规则：
    /// 尺寸差不超过 2 像素；同一尺寸另有 HiDPI 标记相反的档时，标记也得对得上）。
    fn current_preset_index_in(&self, presets: &[DisplayPreset]) -> Option<usize> {
        let (width, height) = self.current_size();
        if width == 0 || height == 0 {
            return None;
        }
        // 按逻辑档位匹配时才比较 HiDPI 标记（旧被控端不报这个标记）
        let by_display =
            !self.presets.is_empty() && self.display_width > 0 && self.display_height > 0;
        presets.iter().position(|preset| {
            if !size_matches(preset.width, preset.height, width, height) {
                return false;
            }
            if !by_display {
                return true;
            }
            let has_opposite_hidpi = presets.iter().any(|other| {
                other.is_hidpi != preset.is_hidpi
                    && size_matches(other.width, other.height, width, height)
            });
            !has_opposite_hidpi || preset.is_hidpi == self.display_hidpi
        })
    }

    /// 当前档位在被控端给的 `presets` 里的下标；对不上返回 `None`。
    fn matched_preset_index(&self) -> Option<usize> {
        self.current_preset_index_in(&self.presets)
    }
}

/// 分辨率菜单里的预设：被控端给的，加上（当前档位不在其中时）最前面补一项当前档位——
/// 这样当前档位永远有勾，切走了也切得回来（与 macOS 一致）。
pub fn menu_presets(quality: &QualityState) -> Vec<DisplayPreset> {
    let mut list = quality.presets.clone();
    if quality.matched_preset_index().is_some() {
        return list;
    }
    let by_display = !list.is_empty() && quality.display_width > 0 && quality.display_height > 0;
    let (width, height, hidpi) = if by_display {
        (
            quality.display_width,
            quality.display_height,
            quality.display_hidpi,
        )
    } else {
        (quality.width, quality.height, false)
    };
    if width == 0 || height == 0 {
        return list;
    }
    let matches_native = size_matches(width, height, quality.native_width, quality.native_height);
    list.insert(
        0,
        DisplayPreset {
            width,
            height,
            label: format!("{width} × {height}{}", if hidpi { " (HiDPI)" } else { "" }),
            is_native: matches_native,
            is_hidpi: hidpi,
        },
    );
    list
}

/// 预钳制流参数请求（ios 踩坑：越界请求被控端静默无流）。
///
/// 规则：`0` = 保持当前；尺寸必须等于当前档位（被控端报了逻辑档位就是逻辑档位，否则是流
/// 尺寸）或命中预设——Retina 的物理流尺寸不是合法请求（菜单里也没有它）；fps ≤ max_fps。
/// 返回 `None` 表示请求非法，调用方不得下发。
pub fn clamp_stream_request(
    width: u32,
    height: u32,
    fps: u32,
    state: &QualityState,
) -> Option<(u32, u32, u32)> {
    let (current_width, current_height) = state.current_size();
    let size_ok = (width == 0 && height == 0)
        || size_matches(width, height, current_width, current_height)
        || state
            .presets
            .iter()
            .any(|preset| size_matches(preset.width, preset.height, width, height));
    if !size_ok {
        return None;
    }
    if fps != 0 && (state.max_fps != 0 && fps > state.max_fps) {
        return None;
    }
    Some((width, height, fps))
}

/// 按被控端最高帧率生成升序帧率候选；未上报时提供五档默认预设。
pub fn fps_candidates(max_fps: u32) -> Vec<u32> {
    const BASE: [u32; 5] = [30, 60, 90, 120, 144];
    if max_fps == 0 {
        return BASE.to_vec();
    }
    let mut list: Vec<u32> = BASE.into_iter().filter(|&v| v <= max_fps).collect();
    if !list.contains(&max_fps) {
        list.push(max_fps);
        list.sort_unstable();
    }
    list
}

/// 会话窗口「显示与画质」菜单里的哪一组。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamSetting {
    /// 分辨率。
    Resolution,
    /// 帧率。
    Fps,
    /// 码率档位。
    Bitrate,
    /// 编解码器。
    Codec,
    /// 鼠标模式。
    Mouse,
    /// 显示器。
    Display,
}

/// 「显示与画质」菜单里的一组选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingGroup {
    /// 哪一组。
    pub setting: StreamSetting,
    /// 选项文案；可调的组第 0 项一律是「跟随当前」（保持被控端现在的值）。
    pub options: Vec<String>,
    /// 当前生效项的下标。
    pub selected: usize,
    /// 为假时整组不可选（对端没上报这项能力）。
    pub enabled: bool,
}

/// 由被控端能力与当前生效值，算出菜单的各组选项（纯函数，菜单与勾都从它来）。
///
/// `watch_only`：仅观看的会话不给人改被控端的鼠标模式（观看者没有控制权，和 macOS 的
/// 「观看模式下不可修改被控端外设与快捷键设置」一致），那一组置灰。
pub fn setting_groups(
    quality: &QualityState,
    fps_options: &[u32],
    bitrate_preset: &str,
    watch_only: bool,
) -> Vec<SettingGroup> {
    // 勾的下标按菜单里实际列出的预设算（当前档位不在被控端预设里时，菜单最前面补了一项）
    let presets = menu_presets(quality);
    let mut resolutions = vec!["跟随当前".to_string()];
    resolutions.extend(presets.iter().map(|preset| preset.label.clone()));
    let current_resolution = quality
        .current_preset_index_in(&presets)
        .map_or(0, |index| index + 1);

    let mut frame_rates = vec!["跟随当前".to_string()];
    frame_rates.extend(fps_options.iter().map(|fps| format!("{fps} fps")));
    let current_fps = fps_options
        .iter()
        .position(|fps| *fps == quality.fps)
        .map_or(0, |index| index + 1);

    let codec = if quality.supported_codecs.is_empty() {
        SettingGroup {
            setting: StreamSetting::Codec,
            options: vec!["自动".to_string()],
            selected: 0,
            enabled: false,
        }
    } else {
        let mut options = vec!["跟随当前".to_string()];
        options.extend(
            quality
                .supported_codecs
                .iter()
                .map(|codec| codec_label(codec)),
        );
        SettingGroup {
            setting: StreamSetting::Codec,
            selected: quality
                .codec
                .as_deref()
                .and_then(|codec| quality.supported_codecs.iter().position(|s| s == codec))
                .map_or(0, |index| index + 1),
            options,
            enabled: true,
        }
    };

    vec![
        SettingGroup {
            setting: StreamSetting::Resolution,
            selected: current_resolution,
            options: resolutions,
            enabled: true,
        },
        SettingGroup {
            setting: StreamSetting::Fps,
            selected: current_fps,
            options: frame_rates,
            enabled: true,
        },
        SettingGroup {
            setting: StreamSetting::Bitrate,
            selected: BITRATE_PRESETS
                .iter()
                .position(|preset| preset.name == bitrate_preset)
                .unwrap_or(0),
            options: BITRATE_PRESETS
                .iter()
                .map(|preset| preset.label.to_string())
                .collect(),
            enabled: true,
        },
        codec,
        SettingGroup {
            setting: StreamSetting::Mouse,
            selected: MOUSE_MODES
                .iter()
                .position(|(mode, _)| Some(*mode) == quality.mouse_mode.as_deref())
                .unwrap_or(0),
            options: MOUSE_MODES
                .iter()
                .map(|(_, label)| label.to_string())
                .collect(),
            enabled: !watch_only,
        },
        SettingGroup {
            setting: StreamSetting::Display,
            selected: quality
                .displays
                .iter()
                .position(|(id, _)| *id == quality.active_display_id)
                .unwrap_or(0),
            options: quality
                .displays
                .iter()
                .map(|(_, name)| name.clone())
                .collect(),
            enabled: !quality.displays.is_empty(),
        },
    ]
}

fn codec_label(codec: &str) -> String {
    match codec {
        "hevc" => "HEVC".to_string(),
        "h264" => "H.264".to_string(),
        "av1" => "AV1".to_string(),
        other => other.to_uppercase(),
    }
}

/// 分辨率菜单选了一项（下标 0 = 保持当前，返回 `None`）：下发目标档位与**当前帧率**。
///
/// 帧率照带当前值（与 macOS 一致）：被控端按「显式档位」处理，不会误当成只切帧率。
pub fn resolution_request(index: usize, quality: &QualityState) -> Option<(u32, u32, u32)> {
    let presets = menu_presets(quality);
    let preset = presets.get(index.checked_sub(1)?)?;
    Some((preset.width, preset.height, quality.fps))
}

/// 帧率菜单选了一项（下标 0 = 保持当前，返回 `None`）：只切帧率，宽高一并发 0。
///
/// 绝不能把当前逻辑分辨率一并发回去（core v0.2.9）：那会关掉被控端 Retina 的自动物理直出
/// （`auto_hidpi_active`），画面退回 1× 逻辑分辨率发糊。
pub fn fps_request(index: usize, fps_options: &[u32]) -> Option<(u32, u32, u32)> {
    Some((0, 0, fps_options.get(index.checked_sub(1)?)?.to_owned()))
}

/// 请求与当前生效值一致：不用下发（菜单回填触发的、或用户选了同一项）。
pub fn stream_request_unchanged(request: (u32, u32, u32), quality: &QualityState) -> bool {
    let (width, height, fps) = request;
    let (current_width, current_height) = quality.current_size();
    let size_same =
        (width == 0 && height == 0) || size_matches(width, height, current_width, current_height);
    let fps_same = fps == 0 || (quality.fps != 0 && fps == quality.fps);
    size_same && fps_same
}

/// 分辨率的简写（主流写法）：`4K` / `2K` / `1080p` / `720p`；对不上就用 `宽×高`。
pub fn short_size(width: u32, height: u32) -> String {
    match (width, height) {
        (3840, 2160) => "4K".to_string(),
        (2560, 1440) => "2K".to_string(),
        (_, 1080) => "1080p".to_string(),
        (_, 720) => "720p".to_string(),
        _ => format!("{width}×{height}"),
    }
}

/// 状态条上的连接信息：`1080p · 60 fps · P2P 直连`。
pub fn session_summary(
    width: u32,
    height: u32,
    fps: u32,
    transport: &str,
    watch_only: bool,
) -> String {
    let mut parts = vec![short_size(width, height), format!("{fps} fps")];
    if !transport.is_empty() {
        parts.push(transport.to_string());
    }
    if watch_only {
        parts.push("仅观看".to_string());
    }
    parts.join(" · ")
}

/// HUD 快照 → 两行等宽文本（纯函数可单测；core 契约：UI 只格式化）。
///
/// 形如：
/// `00:11:05 · UDP LAN · 1920x1080`
/// `60.0 fps · 14.2 Mbps · RTT 4.5 ms · 帧 12.3 ms · 丢包 0.1%`
///
/// 分辨率用 core 给的 `resolution_label`（v0.2.11）：控 Retina 被控端时显示成
/// `1512×982 HiDPI (3024x1964)`，逻辑档位和实际流像素都在；旧 core 没有这个字段时退回 `resolution`。
#[cfg(test)]
fn format_hud(s: &rc_client_core::hud::HudSnapshot) -> String {
    let rate = if s.bitrate_kbps >= 1000.0 {
        format!("{:.1} Mbps", s.bitrate_kbps / 1000.0)
    } else {
        format!("{:.0} kbps", s.bitrate_kbps)
    };
    let rtt = s
        .rtt_ms
        .map_or_else(|| "—".into(), |v| format!("{v:.1} ms"));
    let frame = s
        .frame_ms
        .map_or_else(|| "—".into(), |v| format!("{v:.1} ms"));
    let resolution = {
        let label = s.resolution_label.trim();
        if label.is_empty() {
            s.resolution.as_str()
        } else {
            label
        }
    };
    format!(
        "{} · {} · {}\n{:.1} fps · {} · RTT {} · 帧 {} · 丢包 {:.1}%",
        s.elapsed, s.transport, resolution, s.fps, rate, rtt, frame, s.loss_pct
    )
}

/// 分级格式化带宽文本（与 macOS HUD 一致）。
pub fn format_hud_bitrate(bitrate_kbps: f64) -> String {
    if bitrate_kbps >= 1000.0 {
        format!("{:.1} Mbps", bitrate_kbps / 1000.0)
    } else {
        format!("{:.0} Kbps", bitrate_kbps.max(0.0))
    }
}

/// 提取精简编码器角标。
pub fn codec_hud_tag(codec: Option<&str>) -> &'static str {
    match codec.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("hevc") | Some("h265") | Some("h.265") => "H265",
        Some("h264") | Some("h.264") => "H264",
        Some("av1") => "AV1",
        _ => "",
    }
}

/// 带编码器角标与 HiDPI 双分辨率拆分的两行富文本 HUD。
pub fn format_hud_rich(s: &HudSnapshot, codec: Option<&str>) -> String {
    let rate = format_hud_bitrate(s.bitrate_kbps);
    let rtt = s
        .rtt_ms
        .map_or_else(|| "—".into(), |v| format!("{v:.1} ms"));
    let frame = s
        .frame_ms
        .map_or_else(|| "—".into(), |v| format!("{v:.1} ms"));
    let tag = codec_hud_tag(codec);
    let raw_label = {
        let lbl = s.resolution_label.trim();
        if lbl.is_empty() {
            s.resolution.as_str()
        } else {
            lbl
        }
    };
    let line1_res = if let Some((logical, phys_rest)) = raw_label.split_once(" HiDPI ") {
        let phys = phys_rest.trim_matches(|c| c == '(' || c == ')' || c == ' ');
        if tag.is_empty() {
            format!("{logical} HiDPI · {phys}")
        } else {
            format!("{logical} HiDPI · {phys} · {tag}")
        }
    } else if tag.is_empty() {
        raw_label.to_string()
    } else {
        format!("{raw_label} · {tag}")
    };
    format!(
        "{} · {} · {}\n{:.1} fps · {} · RTT {} · 帧 {} · 丢包 {:.1}%",
        s.elapsed, s.transport, line1_res, s.fps, rate, rtt, frame, s.loss_pct
    )
}

/// 网络信号强度评级（与 macOS `session-net-popover.js` 同一阈值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkSignalLevel {
    Good,
    Warn,
    Poor,
    Offline,
}

/// 基于 RTT 与丢包率评定网络信号档位。
pub fn compute_signal_level(
    connected: bool,
    disconnected_after_connect: bool,
    rtt_ms: Option<f64>,
    loss_pct: Option<f64>,
) -> NetworkSignalLevel {
    if !connected {
        return if disconnected_after_connect {
            NetworkSignalLevel::Poor
        } else {
            NetworkSignalLevel::Offline
        };
    }
    let rtt = rtt_ms.filter(|v| v.is_finite());
    let loss = loss_pct.filter(|v| v.is_finite());
    if rtt.is_some_and(|r| r > 100.0) || loss.is_some_and(|l| l > 3.0) {
        return NetworkSignalLevel::Poor;
    }
    if rtt.is_some_and(|r| r >= 40.0) || loss.is_some_and(|l| l >= 1.0) {
        return NetworkSignalLevel::Warn;
    }
    NetworkSignalLevel::Good
}

/// 格式化加密传输通道名称。
pub fn format_encrypted_channel(transport: &str, mtls_active: bool) -> String {
    let raw = transport.trim();
    if raw.is_empty() {
        return "--".to_string();
    }
    let lower = raw.to_ascii_lowercase();
    let suffix = if mtls_active { "" } else { " (未加密)" };
    if lower.contains("relay") {
        return "mTLS 中继".to_string();
    }
    if lower.contains("lan") {
        return format!("UDP 局域网直连{suffix}");
    }
    if lower.contains("udp") {
        return format!("UDP P2P 直连{suffix}");
    }
    if lower.contains("tcp") {
        return format!("TCP P2P{suffix}");
    }
    format!("{raw}{suffix}")
}

/// 将 NAT 类型、对称端口步长与入站过滤行为格式化为中文简短摘要（对齐 macOS 口径）。
pub fn format_nat_summary(
    nat_type: &str,
    port_delta: Option<i16>,
    filtering: Option<&str>,
) -> String {
    let type_key = nat_type.trim().to_ascii_lowercase();
    let filter_key = filtering
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let filter_label = match filter_key.as_str() {
        "endpoint_independent" => Some("过滤: 端点独立"),
        "port_independent" => Some("过滤: 非端口受限"),
        "address_port_dependent" => Some("过滤: 端口受限"),
        _ => None,
    };

    if type_key.is_empty() {
        return match filter_label {
            Some(f) => format!("未知 · {f}"),
            None => "--".to_string(),
        };
    }

    let mut base = match type_key.as_str() {
        "public" => "公网直连",
        "cone_verified" => "已验证锥形",
        "cone_unverified" | "cone" => "未验证锥形",
        "adm_seq" => "地址相关顺序对称",
        "adm_random" => "地址相关随机对称",
        "apdm_seq" | "symmetric_seq" => "顺序对称",
        "apdm_random" | "symmetric_random" => "随机对称",
        "udp_blocked" => "UDP 受阻",
        _ => "未知",
    }
    .to_string();

    if matches!(type_key.as_str(), "adm_seq" | "apdm_seq" | "symmetric_seq") {
        if let Some(delta) = port_delta {
            if delta >= 0 {
                base.push_str(&format!(" Δ+{delta}"));
            } else {
                base.push_str(&format!(" Δ{delta}"));
            }
        }
    }

    match filter_label {
        Some(f) => format!("{base} · {f}"),
        None => base,
    }
}

/// 按 Unicode 字符数安全截断诊断文本，超出部分以省略号收尾。
fn truncate_diag_text(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let keep = max_chars.saturating_sub(1).max(1);
    let mut out: String = trimmed.chars().take(keep).collect();
    out.push('…');
    out
}

/// 格式化单个建连/复探阶段条目（阶段名称与耗时）。
fn format_diag_stage_entry(stage: &str, elapsed_ms: u64) -> Option<String> {
    let raw = stage.trim();
    if raw.is_empty() {
        return None;
    }
    let label = match raw.to_ascii_lowercase().as_str() {
        "lan" => "LAN",
        "udp_p2p" => "UDP P2P",
        "tcp_p2p" => "TCP P2P",
        "relay" => "中继",
        "reprobe" => "复探",
        "signal" => "信令",
        _ => raw,
    };
    Some(format!("{label} {elapsed_ms}ms"))
}

/// 生成直连诊断行展示文案与完整悬停提示 `(text, tooltip)`。
pub fn format_direct_diag_summary(diag: &NetworkDiagnostics) -> (String, String) {
    let reasons: Vec<&str> = diag
        .direct_fail_reasons
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    let format_reasons = || -> (String, String) {
        let full_title = reasons.join("；");
        let concise = if reasons.len() == 1 {
            truncate_diag_text(reasons[0], 32)
        } else {
            format!(
                "{} 等{}项",
                truncate_diag_text(reasons[0], 22),
                reasons.len()
            )
        };
        (concise, full_title)
    };

    let transport_lower = diag
        .active_transport
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let is_direct_transport = transport_lower.contains("lan") || transport_lower.contains("p2p");

    let last_failed = diag
        .stages
        .iter()
        .rev()
        .find(|st| !st.outcome.trim().eq_ignore_ascii_case("in_progress"))
        .is_some_and(|st| st.outcome.trim().eq_ignore_ascii_case("failed"));

    if !reasons.is_empty() && (!is_direct_transport || last_failed) {
        return format_reasons();
    }

    let chosen_ok = diag
        .stages
        .iter()
        .rev()
        .find(|st| {
            st.outcome.trim().eq_ignore_ascii_case("ok")
                && !st.stage.trim().is_empty()
                && !st.stage.trim().eq_ignore_ascii_case("signal")
        })
        .or_else(|| {
            diag.stages
                .iter()
                .rev()
                .find(|st| st.outcome.trim().eq_ignore_ascii_case("ok"))
        });

    if let Some(ok_stage) = chosen_ok {
        let stage_text = format_diag_stage_entry(&ok_stage.stage, ok_stage.elapsed_ms)
            .unwrap_or_else(|| "--".into());
        let mut chain_parts = Vec::with_capacity(diag.stages.len());
        for st in &diag.stages {
            let Some(mut entry) = format_diag_stage_entry(&st.stage, st.elapsed_ms) else {
                continue;
            };
            let out_lower = st.outcome.trim().to_ascii_lowercase();
            if out_lower == "failed" {
                entry.push_str("(失败)");
            } else if out_lower == "skipped" {
                entry.push_str("(跳过)");
            }
            chain_parts.push(entry);
        }
        return (stage_text, chain_parts.join(" → "));
    }

    if !reasons.is_empty() {
        return format_reasons();
    }

    ("--".to_string(), String::new())
}

/// 四段式网络与媒体详情浮层渲染模型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkPopoverModel {
    pub level: NetworkSignalLevel,
    pub rtt_text: String,
    pub frame_ms_text: String,
    pub fps_text: String,
    pub bitrate_text: String,
    pub loss_text: String,
    pub channel_text: String,
    /// 是否展示「被控端 / 控制端 IP」两行：仅直连（UDP LAN / UDP P2P / TCP P2P）展示，
    /// mTLS 中继（`TCP Relay`）时隐藏——对齐 macOS v0.2.63（macos#23 / win#33）的隐私策略。
    pub show_ip_rows: bool,
    pub remote_ip_text: String,
    pub local_ip_text: String,
    pub self_nat_text: String,
    pub peer_nat_text: String,
    pub direct_diag_text: String,
    pub direct_diag_tooltip: String,
    pub client_ver_text: String,
    pub client_os_text: String,
    pub hw_codec_text: String,
    pub codec_mode_text: String,
    pub capture_text: String,
}

/// 根据当前会话视图、HUD 快照、画质状态与网络诊断信息组装 4 段式网络/媒体详情面板。
pub fn build_network_popover_model(
    view: &SessionView,
    hud: Option<&HudSnapshot>,
    quality: &QualityState,
    net_diag: Option<&NetworkDiagnostics>,
    seen_connected: bool,
) -> NetworkPopoverModel {
    let (connected, ended, transport, mtls, backend, local_ip, remote_ip) = match view {
        SessionView::Negotiated {
            transport,
            mtls_active,
            backend,
            local_ip,
            remote_ip,
            ..
        } => {
            let live_transport = hud
                .map(|h| h.transport.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or(transport.as_str());
            (
                true,
                false,
                live_transport,
                *mtls_active,
                backend.as_str(),
                local_ip.as_deref(),
                remote_ip.as_deref(),
            )
        }
        SessionView::Ended(_) => (false, true, "", false, "", None, None),
        SessionView::Idle | SessionView::Connecting(_) => (false, false, "", false, "", None, None),
    };
    let rtt = hud.and_then(|h| h.rtt_ms);
    let loss = hud.map(|h| h.loss_pct);
    let level = compute_signal_level(connected, ended && seen_connected, rtt, loss);
    let or_dash = |s: Option<&str>| {
        s.map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("--")
            .to_string()
    };
    let (self_nat_text, peer_nat_text, direct_diag_text, direct_diag_tooltip) = match net_diag {
        Some(diag) => {
            let (diag_text, diag_tip) = format_direct_diag_summary(diag);
            (
                format_nat_summary(
                    &diag.self_nat_type,
                    diag.self_nat_port_delta,
                    diag.self_nat_filtering.as_deref(),
                ),
                format_nat_summary(
                    &diag.peer_nat_type,
                    diag.peer_nat_port_delta,
                    diag.peer_nat_filtering.as_deref(),
                ),
                diag_text,
                diag_tip,
            )
        }
        None => (
            "--".to_string(),
            "--".to_string(),
            "--".to_string(),
            String::new(),
        ),
    };
    let tag = codec_hud_tag(quality.codec.as_deref());
    // 中继走服务端转发，两端 IP 本就互不可达且属隐私信息：中继时收起 IP 两行（win#33 对齐 macOS）
    let show_ip_rows = !transport.contains("Relay");
    NetworkPopoverModel {
        show_ip_rows,
        level,
        rtt_text: rtt
            .filter(|v| v.is_finite())
            .map_or_else(|| "--".into(), |v| format!("{v:.1} ms")),
        frame_ms_text: hud
            .and_then(|h| h.frame_ms)
            .filter(|v| v.is_finite())
            .map_or_else(|| "--".into(), |v| format!("{v:.1} ms")),
        fps_text: hud
            .filter(|h| h.fps.is_finite())
            .map_or_else(|| "--".into(), |h| format!("{} fps", h.fps.round() as u32)),
        bitrate_text: hud
            .filter(|h| h.bitrate_kbps.is_finite())
            .map_or_else(|| "--".into(), |h| format_hud_bitrate(h.bitrate_kbps)),
        loss_text: loss
            .filter(|v| v.is_finite())
            .map_or_else(|| "--".into(), |v| format!("{v:.1}%")),
        channel_text: format_encrypted_channel(transport, mtls),
        remote_ip_text: or_dash(remote_ip),
        local_ip_text: or_dash(local_ip),
        self_nat_text,
        peer_nat_text,
        direct_diag_text,
        direct_diag_tooltip,
        client_ver_text: format!("{} v{}", std::env::consts::OS, env!("CARGO_PKG_VERSION")),
        client_os_text: format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH),
        hw_codec_text: crate::biz::session_codec_choice::format_hw_codec_label_with_choice(
            quality.encoder_hardware,
            backend,
            quality.codec_choice.as_ref(),
        ),
        codec_mode_text: if tag.is_empty() {
            "--".to_string()
        } else {
            tag.to_string()
        },
        capture_text: or_dash(quality.capture_backend.as_deref()),
    }
}

/// 帧率候选项展示文案：命中被控端最高帧率时附加「 · 屏幕原生」。
pub fn fps_option_label(fps: u32, max_fps: u32) -> String {
    if max_fps > 0 && fps == max_fps {
        format!("{fps} fps · 屏幕原生")
    } else {
        format!("{fps} fps")
    }
}

/// 画质模式选项清单（自动均衡 / 办公清晰 / 游戏模式）。
pub const CODEC_PREF_OPTIONS: [CodecSelectionPref; 3] = [
    CodecSelectionPref::Auto,
    CodecSelectionPref::OfficeClear,
    CodecSelectionPref::UltraLowLatency,
];

/// 画质模式标题。
pub fn codec_pref_label(pref: CodecSelectionPref) -> &'static str {
    match pref {
        CodecSelectionPref::OfficeClear => "办公清晰",
        CodecSelectionPref::UltraLowLatency => "游戏模式",
        CodecSelectionPref::Auto | CodecSelectionPref::Manual(_) => "自动均衡",
    }
}

/// 画质模式说明副文。
pub fn codec_pref_hint(pref: CodecSelectionPref) -> &'static str {
    match pref {
        CodecSelectionPref::OfficeClear => "优先文字清晰度，推荐开启静止画面无损锐化",
        CodecSelectionPref::UltraLowLatency => {
            "优先最低硬件延迟与满帧跟手，已自动暂停静止画面无损锐化"
        }
        CodecSelectionPref::Auto | CodecSelectionPref::Manual(_) => {
            "按网络与刷新率自动平衡画质与延迟"
        }
    }
}

/// 高刷门槛与 H.264 硬编甜点像素率阈值（对齐 macOS）。
const HIGH_REFRESH_FPS_THRESHOLD: u32 = 90;
const H264_HIGH_REFRESH_MAX_PIXEL_RATE: u64 = 280_000_000;

/// 判断目标流参数是否落在指定编码器的高刷甜点以内。
pub fn is_within_high_refresh_sweet_spot(
    width: u32,
    height: u32,
    fps: u32,
    codec: Option<&str>,
) -> bool {
    if fps < HIGH_REFRESH_FPS_THRESHOLD || width == 0 || height == 0 {
        return true;
    }
    let lower = codec.unwrap_or("h264").trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "hevc" | "h265" | "av1") {
        return true;
    }
    u64::from(width) * u64::from(height) * u64::from(fps) <= H264_HIGH_REFRESH_MAX_PIXEL_RATE
}

/// 格式化分辨率预设在菜单中的标注后缀（原生 / 高刷推荐 / 建议 HEVC / 高负载）。
pub fn preset_option_label(preset: &DisplayPreset, quality: &QualityState) -> String {
    let mut text = preset.label.clone();
    if preset.is_native && !text.contains("原生") {
        text.push_str(" · 原生");
    } else if quality.fps >= HIGH_REFRESH_FPS_THRESHOLD {
        let cur_codec = quality.codec.as_deref();
        if !is_within_high_refresh_sweet_spot(preset.width, preset.height, quality.fps, cur_codec) {
            let can_hevc = quality
                .supported_codecs
                .iter()
                .any(|c| c.eq_ignore_ascii_case("hevc"))
                && quality.client_supports_hevc;
            if matches!(cur_codec, Some("h264") | None) && can_hevc {
                text.push_str(" · 建议 HEVC");
            } else {
                text.push_str(" · 高负载");
            }
        }
    }
    text
}

/// 携带原始 1-based 菜单下标的分辨率预设条目（与 `resolution_request` 对齐）。
pub type IndexedDisplayPreset = (usize, DisplayPreset);

/// 按 core `partition_presets_for_menu` 将分辨率菜单拆分为「常用一级分组」与「其他分辨率二级分组」，
/// 并保留每个条目在 `menu_presets(quality)` 中的 1-based 稳定下标（保证点击 `Action::StreamSettingPicked`
/// 与 `resolution_request` 100% 对齐，绝不发生下标偏移）。
pub fn partitioned_menu_presets(
    quality: &QualityState,
    primary_limit: usize,
) -> (Vec<IndexedDisplayPreset>, Vec<IndexedDisplayPreset>) {
    let all = menu_presets(quality);
    if all.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let (cur_w, cur_h) = if quality.display_width > 0 && quality.display_height > 0 {
        (quality.display_width, quality.display_height)
    } else {
        (quality.width, quality.height)
    };
    let fps = if quality.fps > 0 { quality.fps } else { 60 };
    let codec = quality
        .codec
        .as_deref()
        .and_then(StreamCodec::parse_lossy)
        .unwrap_or(StreamCodec::H264);
    let (primary, secondary) =
        partition_presets_for_menu(&all, cur_w, cur_h, fps, codec, primary_limit);

    let mut used = vec![false; all.len()];
    let mut map_group = |group: Vec<DisplayPreset>| -> Vec<(usize, DisplayPreset)> {
        let mut out = Vec::with_capacity(group.len());
        for p in group {
            let idx = all
                .iter()
                .enumerate()
                .position(|(i, cand)| {
                    !used[i]
                        && cand.width == p.width
                        && cand.height == p.height
                        && cand.is_hidpi == p.is_hidpi
                        && cand.is_native == p.is_native
                })
                .or_else(|| {
                    all.iter().enumerate().position(|(i, cand)| {
                        !used[i] && cand.width == p.width && cand.height == p.height
                    })
                });
            if let Some(i) = idx {
                used[i] = true;
                out.push((i + 1, p));
            }
        }
        out
    };
    let primary_indexed = map_group(primary);
    let secondary_indexed = map_group(secondary);
    (primary_indexed, secondary_indexed)
}

/// 判定当前画质状态是否适合展示「一键切换 HEVC（跑满高刷）」升级入口。
pub fn can_one_click_enable_hevc(quality: &QualityState, watch_only: bool) -> bool {
    if watch_only || !quality.advisory.can_enable_hevc {
        return false;
    }
    let active_codec = quality.codec.as_deref().and_then(StreamCodec::parse_lossy);
    if matches!(active_codec, Some(StreamCodec::Hevc | StreamCodec::Av1)) {
        return false;
    }
    if let Some(snap) = quality.codec_choice.as_ref() {
        if matches!(
            snap.switch_state,
            rc_client_core::session_bridge::CodecChoiceUiState::PendingHost
                | rc_client_core::session_bridge::CodecChoiceUiState::PendingFrame
                | rc_client_core::session_bridge::CodecChoiceUiState::Unavailable
        ) {
            return false;
        }
        let hevc_selectable = snap
            .options
            .iter()
            .find(|o| o.codec == StreamCodec::Hevc)
            .is_some_and(|o| o.selectable);
        return hevc_selectable;
    }
    quality.client_supports_hevc
        && quality
            .supported_codecs
            .iter()
            .any(|c| c.eq_ignore_ascii_case("hevc"))
}

/// 结合 Compute-BWE 算力降档原因与 core 权威 `HighRefreshAdvisory` 生成提示语。
pub fn adaptive_advisory_notice(quality: &QualityState) -> Option<String> {
    if let Some(reason) = quality.adaptive_reason.as_deref().filter(|s| !s.is_empty()) {
        if reason == "encode_overload_fps" {
            return Some(match quality.requested_fps.filter(|&rf| rf > quality.fps) {
                Some(rf) => format!(
                    "被控端编码算力吃紧，帧率已自适应调整：{} fps → {} fps",
                    rf, quality.fps
                ),
                None => format!("被控端编码算力吃紧，帧率已自适应调整至 {} fps", quality.fps),
            });
        }
        if reason == "encode_overload_res" {
            return Some(match (quality.requested_width, quality.requested_height) {
                (Some(rw), Some(rh)) => format!(
                    "被控端编码算力吃紧，流分辨率已自适应调整：{}×{} → {}×{}",
                    rw, rh, quality.width, quality.height
                ),
                _ => format!(
                    "被控端编码算力吃紧，流分辨率已自适应调整至 {}×{}",
                    quality.width, quality.height
                ),
            });
        }
    }
    match quality.advisory.level {
        HighRefreshLevel::SuggestHevc => {
            Some("当前 H.264 超出高刷甜点，切换 HEVC 可跑满高刷帧率".to_string())
        }
        HighRefreshLevel::AboveSweetSpot => Some(
            match (
                quality.advisory.recommended_width,
                quality.advisory.recommended_height,
            ) {
                (Some(rw), Some(rh)) => format!(
                    "当前 H.264 在此分辨率高刷下受硬编限制，建议切换至 {rw}×{rh} 以跑满帧率"
                ),
                _ => "当前 H.264 在此分辨率高刷下受硬编限制，追求满帧建议降低分辨率".to_string(),
            },
        ),
        HighRefreshLevel::Optimal => None,
    }
}

pub use super::session_privacy::{
    build_privacy_after_unlock_config, normalize_privacy_mode, normalize_privacy_preset,
    privacy_preset_index, privacy_shield_indicator, should_auto_apply_saved_host_mute,
    should_auto_apply_saved_privacy, PRIVACY_CUSTOM_IMAGE_MAX_BYTES, PRIVACY_PRESETS,
    PRIVACY_PRESET_CAPTIONS, PRIVACY_PRESET_GRADIENTS,
};

/// 系统快捷键例外项定义：开启全局转发时，勾选的键组仍保留在本地响应。
pub struct ShortcutExceptionItem {
    pub id: &'static str,
    pub label: &'static str,
    pub key_display: &'static str,
    pub normalized_match: &'static str,
}

/// Windows 控制端可配置保留在本地的系统快捷键目录。
pub const SHORTCUT_CATALOG: [ShortcutExceptionItem; 8] = [
    ShortcutExceptionItem {
        id: "alt+tab",
        label: "切换本机应用窗口",
        key_display: "Alt + Tab",
        normalized_match: "alt+tab",
    },
    ShortcutExceptionItem {
        id: "win+tab",
        label: "任务视图 / 虚拟桌面",
        key_display: "Win + Tab",
        normalized_match: "meta+tab",
    },
    ShortcutExceptionItem {
        id: "win+d",
        label: "显示或隐藏本机桌面",
        key_display: "Win + D",
        normalized_match: "meta+keyd",
    },
    ShortcutExceptionItem {
        id: "win+l",
        label: "锁定当前本机桌面",
        key_display: "Win + L",
        normalized_match: "meta+keyl",
    },
    ShortcutExceptionItem {
        id: "alt+f4",
        label: "关闭当前焦点窗口",
        key_display: "Alt + F4",
        normalized_match: "alt+f4",
    },
    ShortcutExceptionItem {
        id: "win+r",
        label: "打开本机运行框",
        key_display: "Win + R",
        normalized_match: "meta+keyr",
    },
    ShortcutExceptionItem {
        id: "ctrl+shift+escape",
        label: "打开本机任务管理器",
        key_display: "Ctrl + Shift + Esc",
        normalized_match: "ctrl+shift+escape",
    },
    ShortcutExceptionItem {
        id: "win+space",
        label: "切换本机输入法",
        key_display: "Win + Space",
        normalized_match: "meta+space",
    },
];

/// 将前端组合键签名（如当前修饰位 + DOM 键码）标准化为与 `SHORTCUT_CATALOG` 匹配的文本。
pub fn normalize_shortcut_signature(modifiers: u8, dom_code: &str) -> String {
    let mut parts = Vec::new();
    if modifiers & 1 != 0 {
        parts.push("ctrl");
    }
    if modifiers & 2 != 0 {
        parts.push("shift");
    }
    if modifiers & 4 != 0 {
        parts.push("alt");
    }
    if modifiers & 8 != 0 {
        parts.push("meta");
    }
    let key_lower = dom_code.trim().to_ascii_lowercase();
    if !matches!(
        key_lower.as_str(),
        "controlleft"
            | "controlright"
            | "shiftleft"
            | "shiftright"
            | "altleft"
            | "altright"
            | "metaleft"
            | "metaright"
    ) {
        parts.push(key_lower.as_str());
    }
    parts.join("+")
}

/// 外设子菜单中的常用快捷组合键定义（按目标操作系统切换提示与编码序列）。
pub const QUICK_COMBOS: [(&str, &str, &str, &[&str]); 5] = [
    ("win_run", "打开运行 / 搜索", "Win+R", &["MetaLeft", "KeyR"]),
    ("alt_tab", "切换远端应用", "Alt+Tab", &["AltLeft", "Tab"]),
    (
        "task_mgr",
        "远端任务管理器",
        "Ctrl+Shift+Esc",
        &["ControlLeft", "ShiftLeft", "Escape"],
    ),
    ("alt_f4", "关闭远端当前窗口", "Alt+F4", &["AltLeft", "F4"]),
    ("win_lock", "锁定远端桌面", "Win+L", &["MetaLeft", "KeyL"]),
];

/// 按顺序生成按下并在逆序释放的一组键盘事件，用于快捷发送远端组合键。
pub fn build_combo_key_sequence(dom_keys: &[&str]) -> Vec<rc_input::InputEvent> {
    let mut events = Vec::new();
    let mut pressed_stack: Vec<(u16, u8)> = Vec::new();
    let mut modifiers: u8 = 0;
    for &dom in dom_keys {
        let Some(scancode) = input_bridge::scancode_for(dom) else {
            continue;
        };
        let mod_bit = match dom {
            "ControlLeft" | "ControlRight" => 1,
            "ShiftLeft" | "ShiftRight" => 2,
            "AltLeft" | "AltRight" => 4,
            "MetaLeft" | "MetaRight" => 8,
            _ => 0,
        };
        modifiers |= mod_bit;
        events.push(rc_input::InputEvent::Key {
            scancode,
            pressed: true,
            modifiers,
        });
        pressed_stack.push((scancode, mod_bit));
    }
    for (scancode, mod_bit) in pressed_stack.into_iter().rev() {
        modifiers &= !mod_bit;
        events.push(rc_input::InputEvent::Key {
            scancode,
            pressed: false,
            modifiers,
        });
    }
    events
}

/// 连接阶段中文文案。
pub fn connect_phase_text(phase: &rc_client_core::session_bridge::ConnectPhase) -> String {
    use rc_client_core::session_bridge::ConnectPhase as P;
    match phase {
        P::EndpointCreating => "正在创建连接端点…".to_string(),
        P::Connecting => "正在握手…".to_string(),
        P::AwaitingWelcome => "等待对端裁定参数…".to_string(),
        P::FirstFramePending => "等待首帧…".to_string(),
    }
}

/// 未锁屏采集挂起（如 DXGI 瞬态重建 / 切换显示模式）在控制端展示遮罩前的防抖时长。
/// 锁屏挂起（`locked == true`）立即展示；未锁屏瞬态挂起在 1 秒内恢复则完全不打扰用户。
pub const UNLOCKED_SUSPEND_HINT_DEBOUNCE: std::time::Duration =
    std::time::Duration::from_millis(1_000);

/// 控制端在收到未锁屏挂起后，若跨过 1 秒在途帧窗口且连续 2 个间隔 `>= 500 ms` 的 HUD 周期
/// 持续观测到活跃视频帧，自动兜底清除过期挂起提示（防止老被控端或极端队列积压导致恢复通知丢失后提示永久残留）。
pub const STALE_SUSPEND_HINT_CLEAR_AFTER: std::time::Duration =
    std::time::Duration::from_millis(2_000);

/// 两次计入过期提示自愈的活跃 HUD 最小时间间隔（防止路径切换等突发双 HUD 在同一统计窗口内重复计数）。
pub const MIN_HUD_SELF_HEAL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// 被控端画面挂起（没有画面可收）时给用户的提示；画面正常时为 `None`。
///
/// 只在采集挂起时提示：Windows 被控端锁屏后采不到安全桌面，画面真的停了；macOS 被控端
/// 锁屏期间仍会送锁屏画面、可以直接键鼠解锁，不该拿提示把画面盖住。
/// 未锁屏时的采集挂起可能源于熄屏唤醒、DXGI 访问丢失重建或显示模式切换，因此使用准确中性的
/// 恢复提示，不把亮屏下的采集重建误报成「屏幕已熄灭」。
pub fn host_screen_hint(locked: bool, capture_suspended: bool) -> Option<&'static str> {
    if !capture_suspended {
        return None;
    }
    Some(if locked {
        "远端电脑已锁屏，画面已暂停，解锁后自动恢复"
    } else {
        "远端画面已暂停，正在恢复…"
    })
}

/// 控制端远端画面挂起提示状态机（单线程 UI 持有，零锁、零定时器、纯逻辑可测）。
///
/// - 锁屏挂起（`locked && capture_suspended`）：0 ms 即时提示；
/// - 未锁屏挂起（`!locked && capture_suspended`）：满 [`UNLOCKED_SUSPEND_HINT_DEBOUNCE`]（1 秒）
///   才展示提示，彻底避免短时 DXGI/显示模式重建引发遮罩闪烁；
/// - 过期提示自愈：未锁屏挂起满 1 秒后（与锁屏切回未锁屏后的独立宽限起点对齐），若连续 2 个
///   间隔 `>= 500 ms` 的 HUD 周期观测到 `fps >= 1.0` 且总时长 `>= 2 秒`，自动清除过期挂起态，
///   防止恢复通知丢失导致提示残留。
#[derive(Debug, Clone, Default)]
pub struct HostScreenHintTracker {
    locked: bool,
    capture_suspended: bool,
    no_display_output: bool,
    no_display_hint: Option<String>,
    suspended_since: Option<std::time::Instant>,
    hud_heal_grace_since: Option<std::time::Instant>,
    last_active_hud_at: Option<std::time::Instant>,
    post_grace_active_hud_ticks: u32,
}

impl HostScreenHintTracker {
    /// 清空状态（新会话、重连中、切纯工具、热升级前、取消连接、会话结束时调用）。
    pub fn reset(&mut self) {
        self.locked = false;
        self.capture_suspended = false;
        self.no_display_output = false;
        self.no_display_hint = None;
        self.suspended_since = None;
        self.hud_heal_grace_since = None;
        self.last_active_hud_at = None;
        self.post_grace_active_hud_ticks = 0;
    }

    /// 消费一条来自被控端的 `HostScreenState` 状态更新（仅单测兼容入口）。
    #[cfg(test)]
    pub fn on_host_screen_state(
        &mut self,
        locked: bool,
        capture_suspended: bool,
        now: std::time::Instant,
    ) {
        self.on_host_screen_state_detailed(locked, capture_suspended, false, None, now);
    }

    /// 消费一条完整的 `HostScreenState` 更新（含无显示输出状态与引导文案）。
    pub fn on_host_screen_state_detailed(
        &mut self,
        locked: bool,
        capture_suspended: bool,
        no_display_output: bool,
        no_display_hint: Option<&str>,
        now: std::time::Instant,
    ) {
        let was_no_display = self.no_display_output;
        self.no_display_output = no_display_output;
        self.no_display_hint = if no_display_output {
            no_display_hint
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        } else {
            None
        };
        if no_display_output {
            self.locked = locked;
            self.capture_suspended = true;
            self.suspended_since = Some(now);
            self.hud_heal_grace_since = None;
            self.last_active_hud_at = None;
            self.post_grace_active_hud_ticks = 0;
            return;
        }
        if !capture_suspended {
            self.locked = locked;
            self.capture_suspended = false;
            self.suspended_since = None;
            self.hud_heal_grace_since = None;
            self.last_active_hud_at = None;
            self.post_grace_active_hud_ticks = 0;
            return;
        }
        if !self.capture_suspended || self.suspended_since.is_none() || was_no_display {
            self.suspended_since = Some(now);
            self.hud_heal_grace_since = Some(now);
            self.last_active_hud_at = None;
            self.post_grace_active_hud_ticks = 0;
        } else if self.locked != locked {
            // 锁屏态切换（如解锁瞬间 `true -> false` 仍短暂挂起）：清零历史 HUD 计数并刷新自愈宽限起点，
            // 保留 `suspended_since` 避免遮罩文案切换瞬间闪烁。
            self.post_grace_active_hud_ticks = 0;
            self.last_active_hud_at = None;
            if self.locked && !locked {
                self.hud_heal_grace_since = Some(now);
            }
        }
        self.locked = locked;
        self.capture_suspended = true;
    }

    /// 消费一条 HUD 快照：仅用于未锁屏挂起提示的过期自愈兜底（无显示输出态不自愈）。
    pub fn on_hud(&mut self, fps: f64, now: std::time::Instant) {
        if !self.capture_suspended || self.locked || self.no_display_output {
            self.post_grace_active_hud_ticks = 0;
            self.last_active_hud_at = None;
            return;
        }
        let Some(since) = self.hud_heal_grace_since.or(self.suspended_since) else {
            return;
        };
        let elapsed = now.saturating_duration_since(since);
        if elapsed < UNLOCKED_SUSPEND_HINT_DEBOUNCE {
            // 前 1 秒可能包含挂起前已在途的旧视频帧，不计入恢复证明。
            return;
        }
        if fps.is_finite() && fps >= 1.0 {
            if self.last_active_hud_at.is_some_and(|prev| {
                now.saturating_duration_since(prev) < MIN_HUD_SELF_HEAL_INTERVAL
            }) {
                // 过滤路径切换等场景 500 ms 内突发到达的重复 HUD，防止同一统计窗口重复计数。
                return;
            }
            self.last_active_hud_at = Some(now);
            self.post_grace_active_hud_ticks = self.post_grace_active_hud_ticks.saturating_add(1);
            if elapsed >= STALE_SUSPEND_HINT_CLEAR_AFTER && self.post_grace_active_hud_ticks >= 2 {
                self.capture_suspended = false;
                self.suspended_since = None;
                self.hud_heal_grace_since = None;
                self.last_active_hud_at = None;
                self.post_grace_active_hud_ticks = 0;
            }
        } else {
            self.post_grace_active_hud_ticks = 0;
            self.last_active_hud_at = None;
        }
    }

    /// 返回当前时刻应当展示的遮罩文案（防抖未满或未挂起时返回 `None`）。
    pub fn active_hint(&self, now: std::time::Instant) -> Option<&str> {
        if self.no_display_output {
            return Some(
                self.no_display_hint
                    .as_deref()
                    .unwrap_or("被控端当前没有可用的显示输出，请打开显示器或安装虚拟显示器驱动"),
            );
        }
        if !self.capture_suspended {
            return None;
        }
        if self.locked {
            return host_screen_hint(true, true);
        }
        let elapsed = self
            .suspended_since
            .map(|at| now.saturating_duration_since(at))
            .unwrap_or_default();
        if elapsed >= UNLOCKED_SUSPEND_HINT_DEBOUNCE {
            host_screen_hint(false, true)
        } else {
            None
        }
    }
}

/// 被控端的桌面远程解锁能力快照（core v0.2.63 `SessionUpdate::HostScreenState` 摘要）。
///
/// 仅在被控端具备锁屏输入权限（macOS 已授权辅助功能 / Windows 已运行 `rc-daemon` 桌面辅助器）
/// 且为本人自控、非观看模式、非登录前界面时 `supports == true`；解锁提交本身由 core 二次校验。
#[derive(Debug, Clone)]
pub struct HostUnlockCaps {
    /// 被控端是否支持远程密码解锁物理桌面。
    pub supports: bool,
    /// 被控端是否处于登录前界面（如 macOS 登录窗口）：此时严禁注入任何凭据。
    pub login_window: bool,
    /// 被控端系统登录用户名（预填解锁卡片用）。
    pub username: Option<String>,
}

/// 输入几何：窗口（stage）坐标 → 归一化 0–65535（黑边补偿）。
pub fn normalize_in_video(
    x: f64,
    y: f64,
    stage_w: f64,
    stage_h: f64,
    video: Option<(u32, u32)>,
) -> (u16, u16) {
    input_bridge::normalize_pointer_in_video(x, y, stage_w, stage_h, video)
}

/// Windows 的滚轮增量（`PointerWheelChanged.MouseWheelDelta`）做成界面滚轮事件，交给
/// core 的会话级滚轮累加器（[`SessionHandle::send_ui_input`]）。
///
/// Windows 的滚轮增量以 1/120 行为单位：传统滚轮一格是 ±120，精密触控板给出的是
/// ±12、±24 这样的小增量。这里按「行」上报（`delta_mode = 1`），由 core 攒够一整行才发
/// 一条 `MouseWheel`：小增量不会丢，滚动距离由对端按它自己的行高决定。直接把增量
/// 四舍五入成行数的话，触控板的滚动在远端几乎不动（小增量全变成 0）。
///
/// 方向：Windows 向上滚为正，DOM `deltaY` 向下滚为正，所以取反。
pub fn wheel_event(delta: i32) -> UiInputEvent {
    UiInputEvent::MouseWheel {
        delta_y_px: -f64::from(delta) / 120.0,
        line_height_px: 0.0,
        delta_x_px: 0.0,
        delta_mode: 1,
    }
}

/// 连接 `target` 之前要不要先问「是否接管」：它正被别的设备控制着。
///
/// `controllers` 是服务端推送的活跃控制端名单；`self_device_id` 是本机的设备码。名单里
/// 只有自己（上次的会话异常退出、名单还没清）不算：直接连就行。
pub fn takeover_needed(
    controllers: &[ActiveControllerSummary],
    self_device_id: Option<&str>,
) -> bool {
    !controllers.is_empty()
        && controllers
            .iter()
            .any(|controller| Some(controller.controller_device_id.as_str()) != self_device_id)
}

/// 连接失败的原因是不是「目标设备正在被控制」（没带接管去连一台正被控制的设备）。
pub fn is_target_in_session(message: &str) -> bool {
    let ui = rc_client_core::ui_error::classify_signal_error(
        message,
        rc_client_core::ui_error::ErrorPlatform::Windows,
    );
    ui.code == rc_client_core::ui_error::codes::SIGNAL_TARGET_IN_SESSION
}

/// 活跃控制端在界面上的说法：「LUOXIAO-LT（本账号 · 远程控制）、OFFICE-PC（协助 · 仅观看）」。
///
/// 设备列表的提示、接管确认框、设备信息弹窗共用。
pub fn controller_list_text(controllers: &[ActiveControllerSummary]) -> String {
    controllers
        .iter()
        .map(|controller| {
            let name = if controller.controller_device_name.trim().is_empty() {
                if controller.controller_device_id.trim().is_empty() {
                    "未知设备"
                } else {
                    controller.controller_device_id.trim()
                }
            } else {
                controller.controller_device_name.trim()
            };
            format!(
                "{name}（{} · {}）",
                if controller.is_owner {
                    "本账号"
                } else {
                    "协助"
                },
                rc_appcore::host::controller_mode_label(&controller.mode)
            )
        })
        .collect::<Vec<_>>()
        .join("、")
}

/// 设备信息弹窗里的内存：「31.8 GB」；不足 1 GB 按 MB；没上报显示「—」。
pub fn memory_text(total_memory_mb: u64) -> String {
    if total_memory_mb == 0 {
        "—".to_string()
    } else if total_memory_mb < 1024 {
        format!("{total_memory_mb} MB")
    } else {
        format!("{:.1} GB", total_memory_mb as f64 / 1024.0)
    }
}

/// 「操作系统 + 版本号」：`windows` + `10.0.26300.10075` → `windows 10.0.26300.10075`；
/// 缺哪个就只显示另一个，都没有显示「—」。
pub fn os_text(os: &str, os_version: &str) -> String {
    let (os, os_version) = (os.trim(), os_version.trim());
    match (os.is_empty(), os_version.is_empty()) {
        (true, true) => "—".to_string(),
        (true, false) => os_version.to_string(),
        (false, true) => os.to_string(),
        (false, false) => format!("{os} {os_version}"),
    }
}

/// 「应用版本 + 架构」：都没有显示「—」。
pub fn app_version_text(app_version: &str, arch: &str) -> String {
    let text = format!("{} {}", app_version.trim(), arch.trim())
        .trim()
        .to_string();
    if text.is_empty() {
        "—".to_string()
    } else {
        text
    }
}

/// 会话句柄装饰：统一断开 / 重连语义（App 直接持有 [`SessionHandle`]）。
pub fn disconnect(handle: &SessionHandle) {
    handle.send(rc_client_core::session_bridge::SessionCommand::Disconnect);
}

/// 非阻塞/有界等待中止会话：消费 [`SessionHandle`]，给会话线程至多 80ms 优雅发出
/// `LockScreen` / `Bye(Normal)`，超时后强制中断套接字并交由后台回收线程收尾，绝不卡死 UI 线程。
pub fn disconnect_and_detach(handle: SessionHandle) {
    handle.detach_and_abort(std::time::Duration::from_millis(80));
}

/// 等待会话线程退出（阻塞；调用方在 UI 线程应使用短超时轮询替代）。
#[allow(dead_code)]
pub fn join_session(handle: SessionHandle) {
    handle.join();
}

/// 会话桥连通性冒烟：构造 → 默认配置检查（纯逻辑，不触网）。
#[cfg(test)]
mod tests {
    use super::*;

    fn preset(width: u32, height: u32, label: &str) -> DisplayPreset {
        DisplayPreset {
            width,
            height,
            label: label.to_string(),
            is_native: false,
            is_hidpi: false,
        }
    }

    #[test]
    fn host_screen_hint_only_when_capture_is_suspended() {
        assert_eq!(
            host_screen_hint(true, true),
            Some("远端电脑已锁屏，画面已暂停，解锁后自动恢复")
        );
        assert_eq!(
            host_screen_hint(false, true),
            Some("远端画面已暂停，正在恢复…")
        );
        // 锁屏但画面还在送（macOS 被控端）：不盖住画面
        assert_eq!(host_screen_hint(true, false), None);
        assert_eq!(host_screen_hint(false, false), None);
    }

    #[test]
    fn host_screen_hint_tracker_debounces_unlocked_and_self_heals_on_active_hud() {
        let mut tracker = HostScreenHintTracker::default();
        let t0 = std::time::Instant::now();

        // 1) 未锁屏瞬态挂起：1 秒内不显示，恢复后清空
        tracker.on_host_screen_state(false, true, t0);
        assert_eq!(tracker.active_hint(t0), None);
        assert_eq!(
            tracker.active_hint(t0 + std::time::Duration::from_millis(999)),
            None
        );
        tracker.on_host_screen_state(false, false, t0 + std::time::Duration::from_millis(600));
        assert_eq!(
            tracker.active_hint(t0 + std::time::Duration::from_millis(1_500)),
            None
        );

        // 2) 未锁屏持续挂起满 1 秒后显示中性恢复提示
        let t1 = t0 + std::time::Duration::from_secs(2);
        tracker.on_host_screen_state(false, true, t1);
        assert_eq!(
            tracker.active_hint(t1 + std::time::Duration::from_millis(1_000)),
            Some("远端画面已暂停，正在恢复…")
        );
        // 前 1 秒内到来的在途帧 HUD（fps > 0）不计入恢复自愈
        tracker.on_hud(60.0, t1 + std::time::Duration::from_millis(500));
        assert_eq!(
            tracker.active_hint(t1 + std::time::Duration::from_millis(1_200)),
            Some("远端画面已暂停，正在恢复…")
        );
        // 满 1 秒后的第 1 次活跃 HUD 尚不足以清除，第 2 次（且满 2 秒）自动自愈清除
        tracker.on_hud(30.0, t1 + std::time::Duration::from_millis(1_200));
        assert_eq!(
            tracker.active_hint(t1 + std::time::Duration::from_millis(1_500)),
            Some("远端画面已暂停，正在恢复…")
        );
        tracker.on_hud(30.0, t1 + std::time::Duration::from_millis(2_200));
        assert_eq!(
            tracker.active_hint(t1 + std::time::Duration::from_millis(2_200)),
            None
        );

        // 3) 锁屏挂起 0 ms 立即展示，且不被 HUD 误清
        let t2 = t1 + std::time::Duration::from_secs(5);
        tracker.on_host_screen_state(true, true, t2);
        assert_eq!(
            tracker.active_hint(t2),
            Some("远端电脑已锁屏，画面已暂停，解锁后自动恢复")
        );
        tracker.on_hud(60.0, t2 + std::time::Duration::from_millis(1_500));
        tracker.on_hud(60.0, t2 + std::time::Duration::from_millis(2_500));
        assert_eq!(
            tracker.active_hint(t2 + std::time::Duration::from_millis(2_500)),
            Some("远端电脑已锁屏，画面已暂停，解锁后自动恢复")
        );

        // 4) 锁屏切换为未锁屏挂起（true -> false）：刷新自愈宽限起点，不跳过 1 秒在途窗
        let t3 = t2 + std::time::Duration::from_secs(10);
        tracker.on_host_screen_state(false, true, t3);
        assert_eq!(tracker.active_hint(t3), Some("远端画面已暂停，正在恢复…"));
        tracker.on_hud(60.0, t3 + std::time::Duration::from_millis(500));
        tracker.on_hud(60.0, t3 + std::time::Duration::from_millis(1_100));
        // 500 ms 内突发双 HUD（如路径切换）不得重复计次
        tracker.on_hud(60.0, t3 + std::time::Duration::from_millis(1_300));
        assert_eq!(
            tracker.active_hint(t3 + std::time::Duration::from_millis(1_300)),
            Some("远端画面已暂停，正在恢复…")
        );
        // 异常浮点与低帧率归零连续计数
        tracker.on_hud(f64::NAN, t3 + std::time::Duration::from_millis(1_900));
        tracker.on_hud(f64::INFINITY, t3 + std::time::Duration::from_millis(2_000));
        tracker.on_hud(0.99, t3 + std::time::Duration::from_millis(2_100));
        tracker.on_hud(30.0, t3 + std::time::Duration::from_millis(2_200));
        assert_eq!(
            tracker.active_hint(t3 + std::time::Duration::from_millis(2_200)),
            Some("远端画面已暂停，正在恢复…")
        );
        // 间隔 >= 500 ms 的第 2 次活跃 HUD 触发自愈清除
        tracker.on_hud(30.0, t3 + std::time::Duration::from_millis(2_800));
        assert_eq!(
            tracker.active_hint(t3 + std::time::Duration::from_millis(2_800)),
            None
        );

        // 5) 自愈清除后再次收到未锁屏挂起必须重新走 1 秒防抖
        let t4 = t3 + std::time::Duration::from_secs(4);
        tracker.on_host_screen_state(false, true, t4);
        assert_eq!(
            tracker.active_hint(t4 + std::time::Duration::from_millis(500)),
            None
        );
        assert_eq!(
            tracker.active_hint(t4 + std::time::Duration::from_millis(1_000)),
            Some("远端画面已暂停，正在恢复…")
        );

        // 6) 重置清零
        tracker.reset();
        assert_eq!(
            tracker.active_hint(t4 + std::time::Duration::from_millis(3_000)),
            None
        );
    }

    #[test]
    fn stream_request_clamping() {
        let state = QualityState {
            presets: vec![
                preset(1920, 1080, "1920×1080"),
                preset(1280, 720, "1280×720"),
            ],
            width: 1920,
            height: 1080,
            fps: 60,
            max_fps: 120,
            ..Default::default()
        };
        // 命中预设 + 合法帧率
        assert_eq!(
            clamp_stream_request(1280, 720, 60, &state),
            Some((1280, 720, 60))
        );
        // 0 = 保持当前
        assert_eq!(clamp_stream_request(0, 0, 0, &state), Some((0, 0, 0)));
        // 当前尺寸本身合法
        assert_eq!(
            clamp_stream_request(1920, 1080, 120, &state),
            Some((1920, 1080, 120))
        );
        // 越界尺寸（ios 踩坑：不得下发）
        assert_eq!(clamp_stream_request(2560, 1440, 60, &state), None);
        // 帧率超 max_fps
        assert_eq!(clamp_stream_request(0, 0, 240, &state), None);
        // 长宽不匹配（512×1080 不在预设）
        assert_eq!(clamp_stream_request(512, 1080, 60, &state), None);
    }

    #[test]
    fn fps_candidates_filter_by_max() {
        assert_eq!(fps_candidates(240), vec![30, 60, 90, 120, 144, 240]);
        assert_eq!(fps_candidates(165), vec![30, 60, 90, 120, 144, 165]);
        assert_eq!(fps_candidates(75), vec![30, 60, 75]);
        assert_eq!(fps_candidates(60), vec![30, 60]);
        assert_eq!(fps_candidates(0), vec![30, 60, 90, 120, 144]); // 未上报 → 默认五档
    }

    #[test]
    fn bitrate_presets_map() {
        assert_eq!(bitrate_preset_to_bps("4m"), 4_000_000);
        assert_eq!(bitrate_preset_to_bps("8m"), 8_000_000);
        assert_eq!(bitrate_preset_to_bps("14m"), 14_000_000);
        assert_eq!(bitrate_preset_to_bps("30m"), 30_000_000);
        assert_eq!(bitrate_preset_to_bps("60m"), 60_000_000);
        assert_eq!(bitrate_preset_to_bps("100m"), 100_000_000);
        assert_eq!(bitrate_preset_to_bps("150m"), 150_000_000);
        // 自适应与不认识的档位：起步码率就是 core 的默认码率。core v0.2.12 把它从 30 Mbps
        // 回调到 14 Mbps（配合编码端的真实时间戳与 1.5× 突发上限），这里跟着 core 走、不另写死
        assert_eq!(bitrate_preset_to_bps("auto"), auto_start_bitrate_bps());
        assert_eq!(bitrate_preset_to_bps("unknown"), auto_start_bitrate_bps());
        assert_eq!(auto_start_bitrate_bps(), 14_000_000);
    }

    #[test]
    fn auto_bitrate_follows_stream_pixels_and_frame_rate() {
        // Retina 2× 流
        assert_eq!(recommended_auto_bitrate(3024, 1964, 60), 16_000_000);
        assert_eq!(recommended_auto_bitrate(3024, 1964, 90), 24_000_000);
        assert_eq!(recommended_auto_bitrate(3024, 1964, 120), 36_000_000);
        // 4K60 落在 450M–700M 档
        assert_eq!(recommended_auto_bitrate(3840, 2160, 60), 24_000_000);
        // 1080p60 不够 150M：10 Mbps；1440p60（221M）落在 150M–300M 档：14 Mbps
        assert_eq!(recommended_auto_bitrate(1920, 1080, 60), 10_000_000);
        assert_eq!(recommended_auto_bitrate(2560, 1440, 60), 14_000_000);
        // 1080p144 是 298.6M，差一点不到 300M：14 Mbps；1080p150（311M）进 300M–450M 档：16 Mbps
        assert_eq!(recommended_auto_bitrate(1920, 1080, 144), 14_000_000);
        assert_eq!(recommended_auto_bitrate(1920, 1080, 150), 16_000_000);
    }

    fn sample_quality() -> QualityState {
        QualityState {
            presets: vec![preset(3840, 2160, "4K"), preset(1920, 1080, "1080P")],
            width: 1920,
            height: 1080,
            fps: 60,
            max_fps: 120,
            codec: Some("h264".to_string()),
            supported_codecs: vec!["hevc".to_string(), "h264".to_string()],
            mouse_mode: Some("remote".to_string()),
            displays: vec![(1, "显示器 1".to_string()), (2, "显示器 2".to_string())],
            active_display_id: 2,
            ..Default::default()
        }
    }

    /// 14" MacBook Pro：逻辑 `1512×982 (HiDPI)`，视频流物理 `3024×1964@60`。
    fn retina_quality() -> QualityState {
        QualityState {
            presets: vec![
                DisplayPreset {
                    width: 1512,
                    height: 982,
                    label: "1512×982 (HiDPI)".into(),
                    is_native: true,
                    is_hidpi: true,
                },
                DisplayPreset {
                    width: 1512,
                    height: 982,
                    label: "1512×982".into(),
                    is_native: false,
                    is_hidpi: false,
                },
                preset(1280, 832, "1280×832"),
            ],
            width: 3024,
            height: 1964,
            fps: 60,
            max_fps: 120,
            native_width: 1512,
            native_height: 982,
            display_width: 1512,
            display_height: 982,
            display_hidpi: true,
            ..Default::default()
        }
    }

    #[test]
    fn setting_groups_follow_the_effective_values() {
        let groups = setting_groups(&sample_quality(), &[30, 60, 120], "14m", false);
        let group = |setting| {
            groups
                .iter()
                .find(|g| g.setting == setting)
                .expect("组存在")
        };
        assert_eq!(
            group(StreamSetting::Resolution).options,
            ["跟随当前", "4K", "1080P"]
        );
        assert_eq!(group(StreamSetting::Resolution).selected, 2);
        assert_eq!(
            group(StreamSetting::Fps).options,
            ["跟随当前", "30 fps", "60 fps", "120 fps"]
        );
        assert_eq!(group(StreamSetting::Fps).selected, 2);
        assert_eq!(
            group(StreamSetting::Bitrate).options,
            [
                "自适应",
                "流畅 4 Mbps",
                "8 Mbps",
                "14 Mbps",
                "30 Mbps",
                "60 Mbps",
                "100 Mbps",
                "150 Mbps"
            ]
        );
        assert_eq!(group(StreamSetting::Bitrate).selected, 3);
        assert_eq!(
            group(StreamSetting::Codec).options,
            ["跟随当前", "HEVC", "H.264"]
        );
        assert_eq!(group(StreamSetting::Codec).selected, 2);
        assert_eq!(
            group(StreamSetting::Mouse).options,
            ["智能跟踪", "远程光标", "本地光标"]
        );
        assert_eq!(group(StreamSetting::Mouse).selected, 1);
        assert_eq!(
            group(StreamSetting::Display).options,
            ["显示器 1", "显示器 2"]
        );
        assert_eq!(group(StreamSetting::Display).selected, 1);
        // 对端没上报编解码：只剩「自动」且不可选
        let state = QualityState {
            supported_codecs: Vec::new(),
            ..sample_quality()
        };
        let codec = setting_groups(&state, &[60], "auto", false)
            .into_iter()
            .find(|g| g.setting == StreamSetting::Codec)
            .expect("编解码组");
        assert_eq!(codec.options, ["自动"]);
        assert!(!codec.enabled);
    }

    #[test]
    fn retina_menu_highlights_the_logical_hidpi_preset_not_the_stream_pixels() {
        // 预设是逻辑档位、流是物理像素：拿流去比永远对不上，必须按 display_* 匹配
        let quality = retina_quality();
        let groups = setting_groups(&quality, &[30, 60, 120], "auto", false);
        let resolution = groups
            .iter()
            .find(|g| g.setting == StreamSetting::Resolution)
            .expect("分辨率组");
        // 同一尺寸有 HiDPI 与非 HiDPI 两档：勾在 HiDPI 那一档，且不补「当前档位」
        assert_eq!(resolution.options.len(), 4, "{:?}", resolution.options);
        assert_eq!(resolution.selected, 1);
        // 旧被控端（不报逻辑档位）：退回流尺寸匹配
        let legacy = QualityState {
            presets: vec![preset(1920, 1080, "1920×1080")],
            width: 1920,
            height: 1080,
            ..Default::default()
        };
        assert_eq!(legacy.matched_preset_index(), Some(0));
        // 旧被控端 + HiDPI 标记为假：同尺寸两档时勾普通档
        let plain = QualityState {
            display_hidpi: false,
            ..retina_quality()
        };
        assert_eq!(plain.matched_preset_index(), Some(1));
    }

    fn remote_cursor(shape_id: u64, visible: bool) -> RemoteCursor {
        RemoteCursor {
            visible,
            has_custom_shape: shape_id != 0,
            shape_id,
            width: 0,
            height: 0,
            hotspot_x: 0,
            hotspot_y: 0,
            scale_pct: 0,
            rgba_b64: None,
        }
    }

    #[test]
    fn cursor_policy_follows_the_mouse_mode_like_macos() {
        let shape = remote_cursor(77, true);
        // 远程光标：本地藏起来（光标在画面里），不看远端状态
        assert_eq!(
            cursor_policy(Some("remote"), Some(&shape), true),
            CursorPolicy::Hidden
        );
        // 智能跟踪：控制中、远端可见、有自定义形状 → 远端的形状
        assert_eq!(
            cursor_policy(Some("smart"), Some(&shape), true),
            CursorPolicy::RemoteShape {
                shape_id: 77,
                scale_pct: 0,
            }
        );
        // 远端把光标藏了（打字时程序会这样）、或者没有自定义形状：退回系统默认——
        // 不能把本地的光标也藏没了，不然用户找不到自己的指针
        assert_eq!(
            cursor_policy(Some("smart"), Some(&remote_cursor(77, false)), true),
            CursorPolicy::Default
        );
        assert_eq!(
            cursor_policy(Some("smart"), Some(&remote_cursor(0, true)), true),
            CursorPolicy::Default
        );
        // 旧版被控端没推过形状
        assert_eq!(
            cursor_policy(Some("smart"), None, true),
            CursorPolicy::Default
        );
        // 仅观看 / 还没连上：「智能跟踪」一律系统默认（和 macOS 一致）；「远程光标」照样藏——
        // 那时光标在画面里，不藏的话会同时看到两个
        assert_eq!(
            cursor_policy(Some("smart"), Some(&shape), false),
            CursorPolicy::Default
        );
        assert_eq!(
            cursor_policy(Some("remote"), Some(&shape), false),
            CursorPolicy::Hidden
        );
        // 本地光标 / 没上报模式
        assert_eq!(
            cursor_policy(Some("local"), Some(&shape), true),
            CursorPolicy::Default
        );
        assert_eq!(
            cursor_policy(None, Some(&shape), true),
            CursorPolicy::Default
        );
    }

    #[test]
    fn remote_cursor_comes_from_its_update_with_the_bitmap_as_bgra() {
        let update = SessionUpdate::CursorShapeState {
            visible: true,
            has_custom_shape: true,
            shape_id: 9,
            width: 2,
            height: 1,
            hotspot_x: 1,
            hotspot_y: 0,
            scale_pct: 200,
            rgba_b64: Some(rc_client_core::display_ctrl::base64_encode(&[
                255, 0, 0, 255, 0, 255, 0, 128,
            ])),
        };
        let cursor = RemoteCursor::from_update(&update).expect("光标形状状态");
        assert_eq!(cursor.shape_id, 9);
        assert_eq!(cursor.scale_pct, 200);
        let image = cursor.image().expect("位图");
        assert_eq!(
            (image.width, image.height, image.hotspot_x, image.hotspot_y),
            (2, 1, 1, 0)
        );
        // 线上传的是 RGBA，系统光标要 BGRA；alpha 原样
        assert_eq!(image.bgra, vec![0, 0, 255, 255, 0, 255, 0, 128]);
        // 形状没变的那次更新不带位图
        assert!(remote_cursor(9, true).image().is_none());
        // 长度对不上 / 解不出来：不要
        let mut broken = remote_cursor(9, true);
        broken.width = 2;
        broken.height = 1;
        broken.rgba_b64 = Some(rc_client_core::display_ctrl::base64_encode(&[1, 2, 3]));
        assert!(broken.image().is_none());
        broken.rgba_b64 = Some("不是 base64！".into());
        assert!(broken.image().is_none());
        // 别的更新里取不到
        assert!(RemoteCursor::from_update(&SessionUpdate::MouseModeState {
            mode: "smart".into()
        })
        .is_none());
    }

    #[test]
    fn remote_cursor_scales_bitmap_across_dpi() {
        let update = SessionUpdate::CursorShapeState {
            visible: true,
            has_custom_shape: true,
            shape_id: 11,
            width: 4,
            height: 4,
            hotspot_x: 2,
            hotspot_y: 2,
            scale_pct: 200,
            rgba_b64: Some(rc_client_core::display_ctrl::base64_encode(&[255; 64])),
        };
        let cursor = RemoteCursor::from_update(&update).expect("光标形状状态");
        let scaled = cursor.scaled_image(100).expect("缩放位图");
        assert_eq!((scaled.width, scaled.height), (2, 2));
        assert_eq!((scaled.hotspot_x, scaled.hotspot_y), (1, 1));
    }

    #[test]
    fn watch_only_sessions_cannot_change_the_mouse_mode() {
        let quality = sample_quality();
        let group = |watch_only| {
            setting_groups(&quality, &[60], "auto", watch_only)
                .into_iter()
                .find(|g| g.setting == StreamSetting::Mouse)
                .expect("鼠标模式组")
        };
        assert!(group(false).enabled);
        assert!(!group(true).enabled, "仅观看：不给改被控端的鼠标模式");
        // 其余各组照常可调（看的人也能选分辨率 / 帧率 / 码率）
        for g in setting_groups(&quality, &[60], "auto", true) {
            if g.setting != StreamSetting::Mouse {
                assert!(g.enabled, "{:?}", g.setting);
            }
        }
    }

    #[test]
    fn bitrate_menu_lists_the_smooth_4m_tier_right_after_auto() {
        let groups = setting_groups(&sample_quality(), &[60], "4m", false);
        let bitrate = groups
            .iter()
            .find(|g| g.setting == StreamSetting::Bitrate)
            .expect("码率组");
        assert_eq!(bitrate.options[1], "流畅 4 Mbps");
        assert_eq!(bitrate.selected, 1);
        assert_eq!(BITRATE_PRESETS.len(), bitrate.options.len());
    }

    #[test]
    fn current_mode_is_added_to_the_menu_when_no_preset_matches() {
        // 切到一个预设之外的档位（比如被控端自动选的）：补一项当前档位在最前面
        let quality = QualityState {
            display_width: 1728,
            display_height: 1117,
            width: 3456,
            height: 2234,
            ..retina_quality()
        };
        let groups = setting_groups(&quality, &[30, 60], "auto", false);
        let resolution = groups
            .iter()
            .find(|g| g.setting == StreamSetting::Resolution)
            .expect("分辨率组");
        assert_eq!(
            resolution.options,
            [
                "跟随当前",
                "1728 × 1117 (HiDPI)",
                "1512×982 (HiDPI)",
                "1512×982",
                "1280×832"
            ]
        );
        assert_eq!(resolution.selected, 1);
    }

    #[test]
    fn stream_requests_follow_menu_indexes() {
        let state = sample_quality();
        let options = [30u32, 60, 120];
        // 分辨率：目标档位 + 当前帧率
        assert_eq!(resolution_request(1, &state), Some((3840, 2160, 60)));
        assert_eq!(resolution_request(2, &state), Some((1920, 1080, 60)));
        assert_eq!(resolution_request(0, &state), None);
        // 帧率：只切帧率，宽高必须是 0（否则会关掉 Retina 自动物理直出）
        assert_eq!(fps_request(3, &options), Some((0, 0, 120)));
        assert_eq!(fps_request(0, &options), None);
        // 与生效值一致 → 不下发
        assert!(stream_request_unchanged((0, 0, 0), &state));
        assert!(stream_request_unchanged((1920, 1080, 0), &state));
        assert!(stream_request_unchanged((1920, 1080, 60), &state));
        assert!(!stream_request_unchanged((3840, 2160, 0), &state));
        assert!(!stream_request_unchanged((0, 0, 120), &state));
        // Retina：切回 HiDPI 档（逻辑 1512×982）与当前一致；物理像素不是合法请求
        let retina = retina_quality();
        assert_eq!(resolution_request(1, &retina), Some((1512, 982, 60)));
        assert!(stream_request_unchanged((1512, 982, 60), &retina));
        assert!(stream_request_unchanged((0, 0, 60), &retina));
        assert!(clamp_stream_request(3024, 1964, 60, &retina).is_none());
    }

    #[test]
    fn session_summary_uses_short_names() {
        assert_eq!(
            session_summary(1920, 1080, 60, "P2P 直连", false),
            "1080p · 60 fps · P2P 直连"
        );
        assert_eq!(
            session_summary(3840, 2160, 30, "", true),
            "4K · 30 fps · 仅观看"
        );
        assert_eq!(
            session_summary(1920, 1200, 60, "", false),
            "1920×1200 · 60 fps"
        );
    }

    #[test]
    fn view_state_transitions() {
        let idle = SessionView::Idle;
        let connecting = SessionUpdate::Connecting {
            phase: rc_client_core::session_bridge::ConnectPhase::Connecting,
            watch_only: false,
        };
        assert_eq!(
            view_state_of(&connecting, &idle),
            SessionView::Connecting("正在握手…".to_string())
        );
        let ended = SessionUpdate::Ended {
            recoverable: false,
            ui_error: None,
            reason: "对端断开".to_string(),
        };
        assert_eq!(
            view_state_of(&ended, &SessionView::Connecting("x".into())),
            SessionView::Ended("对端断开".to_string())
        );
        // HUD 等未纳入视图的事件不改变状态。
        let current = SessionView::Negotiated {
            width: 1920,
            height: 1080,
            fps: 60,
            backend: "fake".into(),
            transport: "TCP Relay".into(),
            mtls_active: true,
            watch_only: false,
            local_ip: None,
            remote_ip: None,
            peer_cert_fingerprint: None,
        };
        assert_eq!(
            view_state_of(&ended, &current),
            SessionView::Ended("对端断开".to_string())
        );
    }

    #[test]
    fn hud_formats_two_lines() {
        use rc_client_core::hud::HudSnapshot;
        let s = HudSnapshot {
            elapsed: "00:11:05".into(),
            transport: "UDP LAN",
            fps: 60.0,
            bitrate_kbps: 14_200.0,
            rtt_ms: Some(4.5),
            frame_ms: Some(12.34),
            loss_pct: 0.12,
            resolution: "1920x1080".into(),
            display_width: 0,
            display_height: 0,
            display_hidpi: false,
            resolution_label: String::new(),
        };
        let text = format_hud(&s);
        let (l1, l2) = text.split_once('\n').expect("两行");
        assert_eq!(l1, "00:11:05 · UDP LAN · 1920x1080");
        assert_eq!(
            l2,
            "60.0 fps · 14.2 Mbps · RTT 4.5 ms · 帧 12.3 ms · 丢包 0.1%"
        );
        // Retina：core 给的 resolution_label 同时写出逻辑档位与流像素
        let retina = HudSnapshot {
            resolution_label: "1512×982 HiDPI (3024x1964)".into(),
            ..s.clone()
        };
        assert!(format_hud(&retina).contains("1512×982 HiDPI (3024x1964)"));
        // 低码率走 kbps；无样本字段显示占位符
        let empty = HudSnapshot {
            bitrate_kbps: 850.0,
            rtt_ms: None,
            frame_ms: None,
            ..s
        };
        let text2 = format_hud(&empty);
        assert!(text2.contains("850 kbps"), "{text2}");
        assert!(text2.contains("RTT —"), "{text2}");
        assert!(text2.contains("帧 —"), "{text2}");
    }

    /// 把 `delta` 做成滚轮事件，经 core 的累加器后得到的垂直滚动行数。
    fn wheel_lines(acc: &mut input_bridge::WheelAccumulator, delta: i32) -> Vec<i16> {
        let UiInputEvent::MouseWheel {
            delta_y_px,
            line_height_px,
            delta_x_px,
            delta_mode,
        } = wheel_event(delta)
        else {
            panic!("应当是滚轮事件");
        };
        acc.push_wheel(delta_x_px, delta_y_px, line_height_px, delta_mode, true)
            .into_iter()
            .map(|event| match event {
                rc_input::InputEvent::MouseWheel { delta, horizontal } => {
                    assert!(!horizontal, "Windows 的界面滚轮只有垂直方向");
                    delta
                }
                other => panic!("行模式不该产出别的事件：{other:?}"),
            })
            .collect()
    }

    #[test]
    fn wheel_event_is_reported_in_lines_with_dom_direction() {
        let UiInputEvent::MouseWheel {
            delta_y_px,
            delta_mode,
            delta_x_px,
            line_height_px,
        } = wheel_event(120)
        else {
            panic!("应当是滚轮事件");
        };
        assert_eq!(delta_mode, 1, "按行上报");
        assert_eq!(delta_y_px, -1.0, "Windows 向上滚为正 → DOM 向下为正");
        assert_eq!(delta_x_px, 0.0);
        assert_eq!(line_height_px, 0.0, "行模式不需要行高");
        assert!(matches!(
            wheel_event(-120),
            UiInputEvent::MouseWheel { delta_y_px, .. } if delta_y_px == 1.0
        ));
    }

    #[test]
    fn wheel_deltas_add_up_to_whole_lines() {
        let mut acc = input_bridge::WheelAccumulator::new();
        // 传统滚轮一格：立刻是向上 1 行
        assert_eq!(wheel_lines(&mut acc, 120), [1]);
        assert_eq!(wheel_lines(&mut acc, -120), [-1]);
        // 精密触控板的增量远小于一格：四舍五入成行数会全变成 0。按行交给 core 的累加器，
        // 十次 +12 凑出向上 1 行，中间一次都不丢、也不提前输出
        let mut lines = Vec::new();
        for _ in 0..10 {
            lines.extend(wheel_lines(&mut acc, 12));
        }
        assert_eq!(lines, [1]);
        // 凑满一行后余数清零，不带着尾巴影响下一次
        assert_eq!(wheel_lines(&mut acc, 120), [1]);
    }

    #[test]
    fn takeover_is_asked_only_when_someone_else_controls_the_target() {
        let controller = |id: &str| ActiveControllerSummary {
            session_id: "s-1".into(),
            controller_device_id: id.into(),
            controller_device_name: String::new(),
            controller_os: "windows".into(),
            is_owner: false,
            mode: "remote_control".into(),
            connected_at_ms: 0,
        };
        // 没人控制：不用问
        assert!(!takeover_needed(&[], Some("111111111")));
        assert!(!takeover_needed(&[], None));
        // 别人在控制：要问
        assert!(takeover_needed(
            &[controller("222222222")],
            Some("111111111")
        ));
        // 名单里只有自己（上次的会话异常退出后名单还没清）：直接连
        assert!(!takeover_needed(
            &[controller("111111111")],
            Some("111111111")
        ));
        // 还不知道自己的设备码：只要有人在控制就问
        assert!(takeover_needed(&[controller("111111111")], None));
    }

    #[test]
    fn target_in_session_is_recognized_from_the_connect_failure() {
        assert!(is_target_in_session(
            "服务器拒绝请求 (target_in_session)：目标设备正在被控制"
        ));
        assert!(is_target_in_session("HostBusyControlled"));
        assert!(!is_target_in_session("peer_offline：设备不在线"));
        assert!(!is_target_in_session("等待服务器下发连接凭据超时"));
    }

    #[test]
    fn controller_list_names_each_controller_and_its_relation() {
        let controller = |name: &str, id: &str, owner: bool, mode: &str| ActiveControllerSummary {
            session_id: "s-1".into(),
            controller_device_id: id.into(),
            controller_device_name: name.into(),
            controller_os: String::new(),
            is_owner: owner,
            mode: mode.into(),
            connected_at_ms: 0,
        };
        assert_eq!(controller_list_text(&[]), "");
        assert_eq!(
            controller_list_text(&[controller(
                "LUOXIAO-LT",
                "766745052",
                true,
                "remote_control"
            )]),
            "LUOXIAO-LT（本账号 · 远程控制）"
        );
        // 没报设备名的退到设备码；只观看 / 只工具各有说法
        assert_eq!(
            controller_list_text(&[
                controller("LUOXIAO-LT", "766745052", true, "remote_control"),
                controller("", "123456789", false, "watch_only"),
            ]),
            "LUOXIAO-LT（本账号 · 远程控制）、123456789（协助 · 仅观看）"
        );
        // 设备名、设备码、模式都没有：仍然说得出「有设备在控制」
        assert_eq!(
            controller_list_text(&[controller("  ", "", false, "")]),
            "未知设备（协助 · 远程控制）"
        );
        assert_eq!(
            controller_list_text(&[controller("OFFICE-PC", "123456789", false, "tools")]),
            "OFFICE-PC（协助 · 仅工具）"
        );
    }

    #[test]
    fn device_info_texts_handle_missing_fields() {
        assert_eq!(memory_text(0), "—");
        assert_eq!(memory_text(512), "512 MB");
        assert_eq!(memory_text(32605), "31.8 GB");
        assert_eq!(memory_text(16384), "16.0 GB");
        assert_eq!(
            os_text("windows", "10.0.26300.10075"),
            "windows 10.0.26300.10075"
        );
        assert_eq!(os_text("windows", ""), "windows");
        assert_eq!(os_text("", "15.3"), "15.3");
        assert_eq!(os_text("  ", "  "), "—");
        assert_eq!(app_version_text("0.1.0", "x86_64"), "0.1.0 x86_64");
        assert_eq!(app_version_text("0.1.0", ""), "0.1.0");
        assert_eq!(app_version_text("", ""), "—");
    }

    #[test]
    fn normalize_maps_center_to_mid() {
        // 视口满铺 stage：中心 → 32767（65535/2 截断）。
        let (x, y) = normalize_in_video(500.0, 250.0, 1000.0, 500.0, None);
        assert!((32766..=32769).contains(&x), "x={x}");
        assert!((32766..=32769).contains(&y), "y={y}");
    }

    #[test]
    fn data_url_image_decodes_and_saves_snapshot() {
        let b64 = rc_client_core::display_ctrl::base64_encode(b"\xff\xd8\xff\xe0test");
        let url = format!("data:image/jpeg;base64,{b64}");
        assert_eq!(
            parse_data_url_image(&url).as_deref(),
            Some(&b"\xff\xd8\xff\xe0test"[..])
        );
        assert!(parse_data_url_image("data:text/plain;base64,QQ==").is_none());
        assert!(parse_data_url_image("not-a-data-url").is_none());

        let temp =
            std::env::temp_dir().join(format!("rc-win-wallpaper-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        let mut prefs = app_prefs::AppPrefs::default();
        let saved = save_device_wallpaper_snapshot(
            &mut prefs,
            "419450905",
            Some("办公台式机"),
            &url,
            &temp,
        )
        .expect("壁纸快照应写入成功");
        assert!(temp.join(&saved).is_file());
        let snap = prefs
            .device_snapshots
            .get("419450905")
            .expect("device snapshot entry");
        assert_eq!(snap.wallpaper_file.as_deref(), Some(saved.as_str()));
        assert_eq!(snap.name, "办公台式机");
        // 后续名称为空时不得清空既有设备名
        let _ = save_device_wallpaper_snapshot(&mut prefs, "419450905", Some("   "), &url, &temp);
        assert_eq!(
            prefs.device_snapshots.get("419450905").unwrap().name,
            "办公台式机"
        );
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn resolve_connect_stream_prefs_reads_fps_and_initial_mouse_mode() {
        let mut prefs = app_prefs::AppPrefs {
            fps: 120,
            mouse_mode: "remote".to_string(),
            ..Default::default()
        };
        assert_eq!(
            resolve_connect_stream_prefs(&prefs, false),
            (120, Some("remote".to_string()))
        );
        // 观看模式下不下发 initial_mouse_mode
        assert_eq!(resolve_connect_stream_prefs(&prefs, true), (120, None));
        // smart 模式省略 initial_mouse_mode（与 core 线缆契约一致）
        prefs.mouse_mode = "smart".to_string();
        assert_eq!(resolve_connect_stream_prefs(&prefs, false), (120, None));
        // 越界 fps 回落默认值 60
        prefs.fps = 0;
        prefs.mouse_mode = "local".to_string();
        assert_eq!(
            resolve_connect_stream_prefs(&prefs, false),
            (app_prefs::DEFAULT_FPS, Some("local".to_string()))
        );
    }

    #[test]
    fn signal_level_and_network_popover_model_match_thresholds() {
        assert_eq!(
            compute_signal_level(false, false, None, None),
            NetworkSignalLevel::Offline
        );
        assert_eq!(
            compute_signal_level(false, true, Some(10.0), Some(0.0)),
            NetworkSignalLevel::Poor
        );
        assert_eq!(
            compute_signal_level(true, false, Some(22.0), Some(0.2)),
            NetworkSignalLevel::Good
        );
        assert_eq!(
            compute_signal_level(true, false, Some(45.0), Some(0.0)),
            NetworkSignalLevel::Warn
        );
        assert_eq!(
            compute_signal_level(true, false, Some(120.0), Some(0.5)),
            NetworkSignalLevel::Poor
        );

        let view = SessionView::Negotiated {
            width: 3024,
            height: 1964,
            fps: 120,
            backend: "mf+d3d11".into(),
            transport: "UDP LAN".into(),
            mtls_active: true,
            watch_only: false,
            local_ip: Some("192.168.1.10".into()),
            remote_ip: Some("192.168.1.20".into()),
            peer_cert_fingerprint: Some("ABCD".into()),
        };
        let hud = HudSnapshot {
            elapsed: "00:05:10".into(),
            transport: "UDP LAN",
            fps: 120.0,
            bitrate_kbps: 24_000.0,
            rtt_ms: Some(4.2),
            frame_ms: Some(8.3),
            loss_pct: 0.0,
            resolution: "3024x1964".into(),
            resolution_label: "1512×982 HiDPI (3024×1964)".into(),
            display_width: 1512,
            display_height: 982,
            display_hidpi: true,
        };
        let q = QualityState {
            codec: Some("hevc".into()),
            capture_backend: Some("DXGI".into()),
            encoder_hardware: Some(true),
            adaptive_reason: Some("encode_overload_fps".into()),
            requested_fps: Some(120),
            fps: 90,
            ..Default::default()
        };
        let model = build_network_popover_model(&view, Some(&hud), &q, None, true);
        assert_eq!(model.level, NetworkSignalLevel::Good);
        assert_eq!(model.channel_text, "UDP 局域网直连");
        // 未收到 codec_choice_v1 实测硬件证据前，严禁拿裸 "mf+d3d11" 字符串伪报硬解
        assert_eq!(model.hw_codec_text, "硬编/--");
        assert_eq!(model.codec_mode_text, "H265");
        assert_eq!(model.capture_text, "DXGI");
        let rich = format_hud_rich(&hud, Some("hevc"));
        assert!(rich.contains("1512×982 HiDPI · 3024×1964 · H265"));
        let notice = adaptive_advisory_notice(&q).expect("应生成算力降帧提示");
        assert!(notice.contains("120 fps → 90 fps"));
        assert_eq!(fps_option_label(144, 144), "144 fps · 屏幕原生");
        let seq = build_combo_key_sequence(&["ControlLeft", "ShiftLeft", "Escape"]);
        assert_eq!(seq.len(), 6);
        assert_eq!(
            normalize_shortcut_signature(1 | 2, "Escape"),
            "ctrl+shift+escape"
        );
        // 直连展示 IP 两行；中继（TCP Relay）按隐私策略收起（win#33 对齐 macOS v0.2.63）
        assert!(model.show_ip_rows);
    }

    #[test]
    fn network_popover_hides_ip_rows_on_relay_and_shows_on_direct() {
        let q = QualityState::default();
        let view_for = |transport: &str| SessionView::Negotiated {
            width: 1920,
            height: 1080,
            fps: 60,
            backend: "mf+d3d11".into(),
            transport: transport.into(),
            mtls_active: true,
            watch_only: false,
            local_ip: Some("192.168.1.10".into()),
            remote_ip: Some("192.168.1.20".into()),
            peer_cert_fingerprint: None,
        };
        let relay = build_network_popover_model(&view_for("TCP Relay"), None, &q, None, true);
        assert!(!relay.show_ip_rows, "中继时应收起 IP 两行");
        for direct in ["UDP P2P", "TCP P2P", "UDP LAN"] {
            let model = build_network_popover_model(&view_for(direct), None, &q, None, true);
            assert!(model.show_ip_rows, "{direct} 是直连，应展示 IP 两行");
        }
    }

    #[test]
    fn menu_presets_inserts_unlisted_current_resolution_and_aligns_selection() {
        let q = QualityState {
            presets: vec![preset(1920, 1080, "1920 × 1080")],
            width: 1600,
            height: 900,
            ..Default::default()
        };
        let list = menu_presets(&q);
        assert_eq!(list.len(), 2);
        assert_eq!((list[0].width, list[0].height), (1600, 900));
        let groups = setting_groups(&q, &[60], "auto", false);
        let res = groups
            .iter()
            .find(|g| g.setting == StreamSetting::Resolution)
            .expect("分辨率组");
        assert_eq!(res.selected, 1);
    }

    #[test]
    fn partitioned_menu_presets_preserves_original_indices_and_splits_secondary() {
        let presets = vec![
            DisplayPreset {
                width: 3840,
                height: 2160,
                label: "3840 × 2160".into(),
                is_native: false,
                is_hidpi: false,
            },
            DisplayPreset {
                width: 3024,
                height: 1964,
                label: "3024 × 1964".into(),
                is_native: false,
                is_hidpi: false,
            },
            DisplayPreset {
                width: 2560,
                height: 1600,
                label: "2560 × 1600".into(),
                is_native: false,
                is_hidpi: false,
            },
            DisplayPreset {
                width: 1920,
                height: 1200,
                label: "1920 × 1200".into(),
                is_native: false,
                is_hidpi: false,
            },
            DisplayPreset {
                width: 1512,
                height: 982,
                label: "1512 × 982 (HiDPI)".into(),
                is_native: true,
                is_hidpi: true,
            },
            DisplayPreset {
                width: 1440,
                height: 900,
                label: "1440 × 900".into(),
                is_native: false,
                is_hidpi: false,
            },
            DisplayPreset {
                width: 1280,
                height: 800,
                label: "1280 × 800".into(),
                is_native: false,
                is_hidpi: false,
            },
        ];
        let q = QualityState {
            presets,
            width: 3024,
            height: 1964,
            display_width: 1512,
            display_height: 982,
            display_hidpi: true,
            fps: 120,
            codec: Some("hevc".into()),
            ..Default::default()
        };
        let (primary, secondary) = partitioned_menu_presets(&q, 5);
        assert_eq!(primary.len(), 5);
        assert_eq!(secondary.len(), 2);
        // 每个分组条目的 1-based 下标必须精确命中 resolution_request
        for (idx, p) in primary.iter().chain(secondary.iter()) {
            let req = resolution_request(*idx, &q).expect("indexed resolution request");
            assert_eq!((req.0, req.1), (p.width, p.height));
        }
    }

    #[test]
    fn advisory_notice_and_one_click_hevc_use_core_advisory() {
        let mut q = QualityState {
            codec: Some("h264".into()),
            supported_codecs: vec!["hevc".into(), "h264".into()],
            client_supports_hevc: true,
            advisory: HighRefreshAdvisory {
                level: HighRefreshLevel::SuggestHevc,
                reason: rc_client_core::display_ctrl::HighRefreshReason::H264SuggestHevc,
                can_enable_hevc: true,
                recommended_width: Some(2560),
                recommended_height: Some(1440),
            },
            ..Default::default()
        };
        assert!(can_one_click_enable_hevc(&q, false));
        // 观看模式下禁止展示一键切换 HEVC
        assert!(!can_one_click_enable_hevc(&q, true));
        let msg = adaptive_advisory_notice(&q).expect("suggest hevc notice");
        assert!(msg.contains("HEVC"), "{msg}");

        // codec_choice == None 且本机不支持 HEVC 硬解时不得误展示
        q.client_supports_hevc = false;
        assert!(!can_one_click_enable_hevc(&q, false));
        q.client_supports_hevc = true;

        // codec_choice 处于 PendingFrame（含 Auto 模式）或 Unavailable 时不得展示
        q.codec_choice = Some(rc_client_core::session_bridge::CodecChoiceSnapshot {
            v1_active: true,
            desired_mode: rc_client_core::display_ctrl::CodecChoiceMode::Auto,
            desired_codec: None,
            host_actual_codec: StreamCodec::Hevc,
            client_rendered_codec: Some(StreamCodec::H264),
            host_backend: Some("mf".into()),
            client_backend: Some("mf".into()),
            host_acceleration: rc_pipeline::CodecAccelerationEvidence::VerifiedHardware,
            client_acceleration: rc_pipeline::CodecAccelerationEvidence::VerifiedHardware,
            switch_state: rc_client_core::session_bridge::CodecChoiceUiState::PendingFrame,
            last_reason: rc_pipeline::CodecRestrictionReason::None,
            probing: false,
            options: vec![rc_client_core::session_bridge::CodecOptionStatus {
                codec: StreamCodec::Hevc,
                selectable: true,
                recommended: true,
                can_retry: false,
                host_support: rc_pipeline::CodecSupportState::Supported,
                client_support: rc_pipeline::CodecSupportState::Supported,
                host_acceleration: rc_pipeline::CodecAccelerationEvidence::VerifiedHardware,
                client_acceleration: rc_pipeline::CodecAccelerationEvidence::VerifiedHardware,
                reason: rc_pipeline::CodecRestrictionReason::None,
            }],
        });
        assert!(!can_one_click_enable_hevc(&q, false));
        q.codec_choice.as_mut().unwrap().switch_state =
            rc_client_core::session_bridge::CodecChoiceUiState::Unavailable;
        assert!(!can_one_click_enable_hevc(&q, false));
        q.codec_choice.as_mut().unwrap().switch_state =
            rc_client_core::session_bridge::CodecChoiceUiState::Idle;
        assert!(can_one_click_enable_hevc(&q, false));
        q.codec_choice = None;

        // 已经切到 HEVC 后不再展示一键切换入口
        q.codec = Some("hevc".into());
        assert!(!can_one_click_enable_hevc(&q, false));

        // AboveSweetSpot 带推荐分辨率时直接展示目标宽高
        q.codec = Some("h264".into());
        q.advisory = HighRefreshAdvisory {
            level: HighRefreshLevel::AboveSweetSpot,
            reason: rc_client_core::display_ctrl::HighRefreshReason::H264NoHevc,
            can_enable_hevc: false,
            recommended_width: Some(1920),
            recommended_height: Some(1080),
        };
        assert!(!can_one_click_enable_hevc(&q, false));
        let msg = adaptive_advisory_notice(&q).expect("above sweet spot notice");
        assert!(msg.contains("1920×1080"), "{msg}");
    }

    #[test]
    fn network_popover_tracks_live_hud_transport_and_distinguishes_never_connected() {
        let view = SessionView::Negotiated {
            width: 1920,
            height: 1080,
            fps: 60,
            backend: "MF".into(),
            transport: "TCP Relay".into(),
            mtls_active: true,
            watch_only: false,
            local_ip: Some("192.168.1.10".into()),
            remote_ip: Some("192.168.1.20".into()),
            peer_cert_fingerprint: Some("ABCD".into()),
        };
        let hud = HudSnapshot {
            elapsed: "00:00:10".into(),
            transport: "TCP P2P",
            fps: 60.0,
            bitrate_kbps: 10_000.0,
            rtt_ms: Some(12.0),
            frame_ms: Some(4.0),
            loss_pct: 0.0,
            resolution: "1920x1080".into(),
            resolution_label: String::new(),
            display_width: 1920,
            display_height: 1080,
            display_hidpi: false,
        };
        let q = QualityState::default();
        let live = build_network_popover_model(&view, Some(&hud), &q, None, true);
        assert_eq!(live.channel_text, "TCP P2P");
        assert_eq!(live.self_nat_text, "--");

        let ended = SessionView::Ended("连接超时".into());
        let never = build_network_popover_model(&ended, None, &q, None, false);
        assert_eq!(never.level, NetworkSignalLevel::Offline);
        let dropped = build_network_popover_model(&ended, None, &q, None, true);
        assert_eq!(dropped.level, NetworkSignalLevel::Poor);
    }

    #[test]
    fn network_diagnostics_does_not_override_view_and_formats_summaries() {
        use rc_client_core::session_bridge::{NetworkDiagnostics, NetworkStageTiming};

        let active_view = SessionView::Negotiated {
            width: 1920,
            height: 1080,
            fps: 60,
            backend: "MF".into(),
            transport: "UDP P2P".into(),
            mtls_active: true,
            watch_only: false,
            local_ip: Some("10.0.0.2".into()),
            remote_ip: Some("10.0.0.3".into()),
            peer_cert_fingerprint: None,
        };
        let diag = NetworkDiagnostics {
            self_nat_type: "apdm_seq".into(),
            self_nat_port_delta: Some(4),
            self_nat_filtering: Some("address_port_dependent".into()),
            peer_nat_type: "cone_verified".into(),
            peer_nat_port_delta: Some(0),
            peer_nat_filtering: Some("endpoint_independent".into()),
            active_transport: Some("TCP Relay".into()),
            stages: vec![
                NetworkStageTiming {
                    stage: "lan".into(),
                    outcome: "failed".into(),
                    elapsed_ms: 120,
                    detail: None,
                },
                NetworkStageTiming {
                    stage: "relay".into(),
                    outcome: "ok".into(),
                    elapsed_ms: 85,
                    detail: None,
                },
            ],
            direct_fail_reasons: vec![
                "对端开启端口受限过滤且双端打洞窗口超时未收包导致无法直连".into(),
                "UPnP 未映射".into(),
            ],
        };
        assert_eq!(
            view_state_of(
                &SessionUpdate::NetworkDiagnostics(diag.clone()),
                &active_view
            ),
            active_view
        );
        assert_eq!(
            format_nat_summary("apdm_seq", Some(4), Some("address_port_dependent")),
            "顺序对称 Δ+4 · 过滤: 端口受限"
        );
        assert_eq!(
            format_nat_summary("cone_verified", Some(0), Some("endpoint_independent")),
            "已验证锥形 · 过滤: 端点独立"
        );
        assert_eq!(format_nat_summary("", None, Some("unknown")), "--");
        assert_eq!(
            format_nat_summary("", None, Some("port_independent")),
            "未知 · 过滤: 非端口受限"
        );

        let model = build_network_popover_model(
            &active_view,
            None,
            &QualityState::default(),
            Some(&diag),
            true,
        );
        assert_eq!(model.self_nat_text, "顺序对称 Δ+4 · 过滤: 端口受限");
        assert_eq!(model.peer_nat_text, "已验证锥形 · 过滤: 端点独立");
        assert_eq!(
            model.direct_diag_text,
            "对端开启端口受限过滤且双端打洞窗口超时未收… 等2项"
        );
        assert_eq!(
            model.direct_diag_tooltip,
            "对端开启端口受限过滤且双端打洞窗口超时未收包导致无法直连；UPnP 未映射"
        );

        let p2p_ok = NetworkDiagnostics {
            active_transport: Some("UDP P2P".into()),
            stages: vec![
                NetworkStageTiming {
                    stage: "signal".into(),
                    outcome: "ok".into(),
                    elapsed_ms: 40,
                    detail: None,
                },
                NetworkStageTiming {
                    stage: "lan".into(),
                    outcome: "skipped".into(),
                    elapsed_ms: 0,
                    detail: None,
                },
                NetworkStageTiming {
                    stage: "udp_p2p".into(),
                    outcome: "ok".into(),
                    elapsed_ms: 155,
                    detail: None,
                },
            ],
            direct_fail_reasons: vec!["某条历史干扰原因".into()],
            ..Default::default()
        };
        let (ok_text, ok_tip) = format_direct_diag_summary(&p2p_ok);
        assert_eq!(ok_text, "UDP P2P 155ms");
        assert_eq!(ok_tip, "信令 40ms → LAN 0ms(跳过) → UDP P2P 155ms");
    }

    #[test]
    fn collect_lan_direct_candidates_merges_dual_stack_and_skips_when_forced_relay() {
        let v4: std::net::SocketAddr = "192.168.1.10:9901".parse().unwrap();
        let v6: std::net::SocketAddr = "[fd00::10]:9901".parse().unwrap();
        let params = ConnectParams {
            password: None,
            watch_only: false,
            bitrate_bps: 4_000_000,
            fps: 60,
            initial_mouse_mode: None,
            lan_direct: Some(v4.to_string()),
            lan_direct_addrs: vec![v4, v6],
            signal_client: None,
            signaling_proxy: None,
            self_device_id: None,
            self_device_name: None,
            still_refinement_enabled: false,
            codec_selection_pref: CodecSelectionPref::Auto,
            connection_mode: ConnectionMode::Auto,
            tools_only: false,
        };
        assert_eq!(super::collect_lan_direct_candidates(&params), vec![v4, v6]);

        let relay_params = ConnectParams {
            connection_mode: ConnectionMode::TcpRelay,
            ..params
        };
        assert!(super::collect_lan_direct_candidates(&relay_params).is_empty());
    }

    #[test]
    fn window_mode_updates_do_not_override_view() {
        use rc_client_core::display_ctrl::WindowModeCapabilities;
        use rc_client_core::session_bridge::WindowDropUpdateEvent;

        let connecting = SessionView::Connecting("连接中".into());
        let negotiated = SessionView::Negotiated {
            width: 1920,
            height: 1080,
            fps: 60,
            backend: "MF".into(),
            transport: "UDP P2P".into(),
            mtls_active: true,
            watch_only: false,
            local_ip: None,
            remote_ip: None,
            peer_cert_fingerprint: None,
        };
        let updates = vec![
            SessionUpdate::WindowModeCapabilities(WindowModeCapabilities::default()),
            SessionUpdate::WindowAppsList { apps: vec![] },
            SessionUpdate::WindowAppIcons { icons: vec![] },
            SessionUpdate::WindowLiveIcon {
                window_id: 1,
                app_id: "app".into(),
                live_icon_hash: "h".into(),
                mime: "image/png".into(),
                png_base64: String::new(),
            },
            SessionUpdate::WindowOpenResult {
                app_id: "app".into(),
                ok: true,
                error: None,
                windows: vec![],
            },
            SessionUpdate::WindowTopology {
                revision: 1,
                windows: vec![],
            },
            SessionUpdate::WindowNotification {
                app_id: "app".into(),
                window_id: None,
                title: "t".into(),
                subtitle: None,
                body: "b".into(),
                fingerprint: "fp".into(),
                timestamp_ms: 0,
            },
            SessionUpdate::WindowBadge {
                app_id: "app".into(),
                badge_label: None,
                count: None,
            },
            SessionUpdate::WindowDropEvent(WindowDropUpdateEvent::TransferCancelled {
                blob_id: 1,
                reason: "cancel".into(),
            }),
        ];
        for view in [&connecting, &negotiated] {
            for update in &updates {
                assert_eq!(view_state_of(update, view), *view);
            }
        }
    }

    #[test]
    fn view_state_updates_resolution_and_fps_on_display_config() {
        let make_display_config =
            |width: u32, height: u32, fps: u32| SessionUpdate::DisplayConfig {
                width,
                height,
                fps,
                native_width: 1440,
                native_height: 810,
                max_fps: 60,
                presets: vec![],
                codec: Some("h264".into()),
                supported_codecs: vec!["h264".into()],
                client_supports_hevc: false,
                advisory: Default::default(),
                display_width: 1440,
                display_height: 810,
                display_hidpi: true,
                adaptive_reason: None,
                requested_width: None,
                requested_height: None,
                requested_fps: None,
                capture_backend: Some("SCK".into()),
                encoder_hardware: Some(true),
                refinement_caps: None,
            };

        let negotiated = SessionView::Negotiated {
            width: 1440,
            height: 810,
            fps: 60,
            backend: "MF".into(),
            transport: "UDP LAN".into(),
            mtls_active: true,
            watch_only: false,
            local_ip: None,
            remote_ip: None,
            peer_cert_fingerprint: None,
        };

        let updated = view_state_of(&make_display_config(1920, 1080, 60), &negotiated);
        assert_eq!(
            updated,
            SessionView::Negotiated {
                width: 1920,
                height: 1080,
                fps: 60,
                backend: "MF".into(),
                transport: "UDP LAN".into(),
                mtls_active: true,
                watch_only: false,
                local_ip: None,
                remote_ip: None,
                peer_cert_fingerprint: None,
            }
        );

        let partial = view_state_of(&make_display_config(0, 0, 30), &updated);
        assert_eq!(
            partial,
            SessionView::Negotiated {
                width: 1920,
                height: 1080,
                fps: 30,
                backend: "MF".into(),
                transport: "UDP LAN".into(),
                mtls_active: true,
                watch_only: false,
                local_ip: None,
                remote_ip: None,
                peer_cert_fingerprint: None,
            }
        );

        let connecting = SessionView::Connecting("连接中".into());
        assert_eq!(
            view_state_of(&make_display_config(1920, 1080, 60), &connecting),
            connecting
        );
    }

    fn test_auth_manager(tag: &str) -> (AuthSessionManager, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("rc-win-sess-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cert = rc_client_core::cert_manager::CertManager::load_or_init(dir.clone())
            .expect("证书初始化失败");
        let cfg = rc_client_core::server_config::ServerConfig {
            enabled: false,
            server_host: String::new(),
            signal_port: 21116,
            relay_port: 21117,
            api_port: 21118,
            use_https: true,
            ca_fingerprint_sha256: None,
            ca_cert_pem: None,
            server_auth_pubkey_hex: None,
            device_key: String::new(),
            cached_device_id: None,
        };
        let mgr = AuthSessionManager::new(cfg, dir.join("auth.json"), std::sync::Arc::new(cert));
        (mgr, dir)
    }

    #[test]
    fn build_session_config_rejects_non_nine_digit_target_with_validation_error() {
        let (mgr, dir) = test_auth_manager("invalid-target");
        let params = ConnectParams {
            password: None,
            watch_only: false,
            bitrate_bps: 4_000_000,
            fps: 60,
            initial_mouse_mode: None,
            lan_direct: None,
            lan_direct_addrs: Vec::new(),
            signal_client: None,
            signaling_proxy: None,
            self_device_id: None,
            self_device_name: None,
            still_refinement_enabled: false,
            codec_selection_pref: CodecSelectionPref::Auto,
            connection_mode: ConnectionMode::Auto,
            tools_only: false,
        };
        let grant: ConnectGrant = serde_json::from_str(
            r#"{
                "session_id": "s-1",
                "relay_addr": "127.0.0.1:21117",
                "relay_token": "tok",
                "target_id": "192.168.1.10:9901",
                "peer_public_addr": null,
                "peer_lan_addrs": [],
                "local_udp_port": null,
                "owner_grant": null,
                "is_owner_connection": false
            }"#,
        )
        .expect("测试 ConnectGrant 构造失败");
        let err =
            super::build_session_config(&mgr, grant, &params).expect_err("非 9 位目标应被拒绝");
        let expected = rc_appcore::auth_text::ui_error_text(
            &rc_appcore::auth_text::validation_ui_error("仅支持通过 9 位设备码建立 mTLS 加密连接"),
        );
        assert_eq!(err, expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_mtls_returns_pki_cert_missing_text_when_ca_or_cert_absent() {
        let (mgr, dir) = test_auth_manager("missing-cert");
        let err = rc_appcore::host::build_mtls(&mgr).expect_err("缺证必须失败");
        let expected = rc_appcore::auth_text::ui_error_text(
            &rc_appcore::auth_text::pki_cert_missing_ui_error("服务器 CA 尚未锚定"),
        );
        assert_eq!(err, expected);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
