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

use rc_client_core::app_prefs;
use rc_client_core::auth_client::AuthSessionManager;
use rc_client_core::display_ctrl::DisplayPreset;
use rc_client_core::input_bridge::{self, UiInputEvent};
use rc_client_core::relay_transport::SessionMtlsBundle;
use rc_client_core::session_bridge::{SessionHandle, SessionUpdate, UiSessionConfig};
use rc_client_core::signal_client::{ActiveControllerSummary, ConnectGrant, SignalClientHandle};
use rc_session::auth::OwnerTicketSigner;

/// 连接参数（UI → 后台线程的纯值包）。
#[derive(Debug, Clone)]
pub struct ConnectParams {
    /// 可选会话密码。
    pub password: Option<String>,
    /// 仅观看。
    pub watch_only: bool,
    /// 请求码率（bps）。
    pub bitrate_bps: u32,
    /// 请求帧率。
    pub fps: u32,
    /// LAN 直连候选地址（可选加速）。
    pub lan_direct: Option<String>,
    /// 信令客户端句柄（core v0.2.6+：P2P → 中继降级时用它重新申请中继）。
    pub signal_client: Option<std::sync::Arc<SignalClientHandle>>,
    /// 是否开启端到端 mTLS / E2EE 加密（设置页「默认开启加密连接」）。
    pub encrypt_connection: bool,
    /// 本端作为控制端的身份（core v0.2.8：被控端展示「谁在控制」）：设备码与设备名。
    /// 没拿到设备码（信令还没连上）时为 `None`，不上报。
    pub self_device_id: Option<String>,
    /// 本端设备名（计算机名）。
    pub self_device_name: Option<String>,
    /// 「静止画面无损文字锐化」（设置页开关，core v0.2.17）。
    pub still_refinement_enabled: bool,
}

/// `request_connect` 阻塞上限。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// 组装 `UiSessionConfig`：凭据 + mTLS 束 + Owner 免密签名器。
///
/// 语义对齐 iOS `SessionService.open`：
/// - `encrypt_connection` 跟随设置页「默认开启加密连接」（服务端中继本身强制客户端证书，
///   所以无论开关如何都要有设备证书）；
/// - `mtls_config` 由设备证书 + 锚定 CA + 本账号 user_id 组装，
///   `expected_peer_device_id` 留空由会话桥按 `grant.target_id` 填充；
/// - `grant.owner_grant` 存在时构造 OwnerTicket 签名器（同账号免密）。
pub fn build_session_config(
    manager: &AuthSessionManager,
    grant: ConnectGrant,
    params: &ConnectParams,
) -> Result<UiSessionConfig, String> {
    let cfg = manager.server_config();
    let session = manager.current_session();
    let ca_cert_pem = cfg
        .ca_cert_pem
        .clone()
        .ok_or_else(|| "服务器 CA 尚未锚定，请先在设置里重新探测保存".to_string())?;
    let cert_manager = manager.cert_manager();
    let (cert_pem, _) = cert_manager
        .load_device_cert()
        .ok_or_else(|| "本机设备证书缺失，请重新登录以重新签发".to_string())?;
    let key_pem = cert_manager.tls_key_pem()?;
    let local_user_id = session
        .as_ref()
        .map(|s| s.user_id.clone())
        .ok_or_else(|| "登录会话缺失，请重新登录".to_string())?;

    let mtls_config = SessionMtlsBundle {
        ca_cert_pem,
        cert_pem,
        key_pem,
        local_user_id,
        expected_peer_device_id: None,
        expected_peer_user_id: None,
    };

    let owner_signer = grant
        .owner_grant
        .clone()
        .map(|grant| cert_manager.create_owner_ticket_signer(grant))
        .transpose()?
        .map(|signer| std::sync::Arc::new(signer) as std::sync::Arc<dyn OwnerTicketSigner>);

    let target_device_id = grant.target_id.clone();
    Ok(UiSessionConfig {
        signal_client: params.signal_client.clone(),
        target_device_id: Some(target_device_id),
        connect_addr: grant
            .peer_public_addr
            .clone()
            .and_then(|addr| addr.parse().ok())
            .unwrap_or_else(|| std::net::SocketAddr::from(([127, 0, 0, 1], 9901))),
        relay_grant: Some(grant),
        password: params.password.clone(),
        watch_only: params.watch_only,
        width: 0,
        height: 0,
        fps: params.fps,
        bitrate_bps: params.bitrate_bps,
        prefer_hardware: true,
        // 真后端里再选一次：解码走不走显卡（core v0.2.16 把它和「用不用真后端」拆开了）。
        // 这台机器解码走不走显卡是能力探测实测出来的，能走就用。
        prefer_hardware_decode: true,
        // M3.4：rc-clipboard-win 已实装，默认开启（运行时经 SetClipboardEnabled 开关）
        clipboard_enabled: true,
        connection_mode: Default::default(),
        tools_only: false,
        // 远端声音：rc-audio-win 的播放器早就实装了，这里却一直停在「等它落地」——控制端从来没
        // 播过远端的声音。静音是会话状态条上的开关（SetAudioMuted），偏好记在 ui-prefs.json。
        audio_enabled: true,
        encrypt_connection: params.encrypt_connection,
        mtls_config: Some(mtls_config),
        owner_grant: None,
        owner_signer,
        lan_direct_addr: params
            .lan_direct
            .as_deref()
            .and_then(|addr| addr.parse().ok()),
        force_relay: false,
        self_device_id: params.self_device_id.clone(),
        self_device_name: params.self_device_name.clone(),
        // `None` 时 core 默认填 `std::env::consts::OS`（即 "windows"）
        self_os: None,
        still_refinement_enabled: params.still_refinement_enabled,
    })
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
    /// 已协商（后端标签 / 传输方式 / 分辨率）。
    Negotiated {
        width: u32,
        height: u32,
        fps: u32,
        backend: String,
        transport: String,
        mtls_active: bool,
        watch_only: bool,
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
            ..
        } => SessionView::Negotiated {
            width: *width,
            height: *height,
            fps: *fps,
            backend: backend.clone(),
            transport: transport.clone(),
            mtls_active: *mtls_active,
            watch_only: *watch_only,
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
    /// 当前生效鼠标模式（`"smart"` / `"remote"` / `"local"`；未上报时 `None`）。
    pub mouse_mode: Option<String>,
    /// 可用显示器列表 `(display_id, 展示名)`（M3.8）。
    pub displays: Vec<(u32, String)>,
    /// 当前采集的显示器 ID。
    pub active_display_id: u32,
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
        if rgba.len() != expected || rgba.chunks_exact(4).all(|px| px[3] == 0) {
            return None;
        }
        let bgra: Vec<u8> = rgba
            .chunks_exact(4)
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
fn menu_presets(quality: &QualityState) -> Vec<DisplayPreset> {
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

/// 按被控端 max_fps 生成帧率候选（30 / 60 / 90 / 120 / 144 / 240 过滤）。
pub fn fps_candidates(max_fps: u32) -> Vec<u32> {
    [30u32, 60, 90, 120, 144, 240]
        .into_iter()
        .filter(|v| max_fps == 0 || *v <= max_fps)
        .collect()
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

impl StreamSetting {
    /// 菜单里的标题。
    pub fn title(self) -> &'static str {
        match self {
            Self::Resolution => "分辨率",
            Self::Fps => "帧率",
            Self::Bitrate => "码率",
            Self::Codec => "编解码",
            Self::Mouse => "鼠标",
            Self::Display => "显示器",
        }
    }

    /// 菜单里的图标（Segoe MDL2 Assets 码点）。
    pub fn icon(self) -> &'static str {
        match self {
            Self::Resolution => "\u{E772}",
            Self::Fps => "\u{E916}",
            Self::Bitrate => "\u{E945}",
            Self::Codec => "\u{E714}",
            Self::Mouse => "\u{E962}",
            Self::Display => "\u{E7F4}",
        }
    }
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
pub fn format_hud(s: &rc_client_core::hud::HudSnapshot) -> String {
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

/// 被控端画面挂起（没有画面可收）时给用户的提示；画面正常时为 `None`。
///
/// 只在采集挂起时提示：Windows 被控端锁屏后采不到安全桌面，画面真的停了；macOS 被控端
/// 锁屏期间仍会送锁屏画面、可以直接键鼠解锁，不该拿提示把画面盖住。
pub fn host_screen_hint(locked: bool, capture_suspended: bool) -> Option<&'static str> {
    if !capture_suspended {
        return None;
    }
    Some(if locked {
        "远端电脑已锁屏，画面已暂停，解锁后自动恢复"
    } else {
        "远端屏幕已熄灭，正在唤醒…"
    })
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

/// 复用检查：会话桥 spawn 必须拿到 `ConnectGrant`，此处确保字段语义
/// 未漂移（编译期断言级别轻量检查）。
#[allow(dead_code)]
fn grant_is_relay_capable(grant: &ConnectGrant) -> bool {
    !grant.relay_addr.is_empty()
}

/// 会话句柄装饰：统一断开 / 重连语义（App 直接持有 [`SessionHandle`]）。
pub fn disconnect(handle: &SessionHandle) {
    handle.send(rc_client_core::session_bridge::SessionCommand::Disconnect);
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
            Some("远端屏幕已熄灭，正在唤醒…")
        );
        // 锁屏但画面还在送（macOS 被控端）：不盖住画面
        assert_eq!(host_screen_hint(true, false), None);
        assert_eq!(host_screen_hint(false, false), None);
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
        assert_eq!(fps_candidates(60), vec![30, 60]);
        assert_eq!(fps_candidates(0), vec![30, 60, 90, 120, 144, 240]); // 未上报 → 全量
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
            CursorPolicy::RemoteShape { shape_id: 77 }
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
            rgba_b64: Some(rc_client_core::display_ctrl::base64_encode(&[
                255, 0, 0, 255, 0, 255, 0, 128,
            ])),
        };
        let cursor = RemoteCursor::from_update(&update).expect("光标形状状态");
        assert_eq!(cursor.shape_id, 9);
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
}
