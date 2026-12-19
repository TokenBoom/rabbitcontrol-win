//! 信令运行时：登录后拉起/重建信令长连接，代计数器防异步竞态。
//!
//! 主界面与后台被控进程共用同一份实现：同一设备同一时刻只能有一条信令
//! 连接（服务端以新连接顶掉旧连接），所以两个进程必须让位 / 接管，而不是各连一条。
//!
//! 语义对齐 iOS `RuntimeService`：`sync` 收口「停旧 → 重建」，每次调用
//! 递增代计数器；后台结果落地前必须校验代数一致，避免旧信令的事件
//! 窜入新会话。GUI-free：不引用任何 windows 类型，可单测。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rc_client_core::auth_client::AuthSessionManager;
use rc_client_core::lan_discovery::LanDiscoveryHandle;
use rc_client_core::server_config::ServerStatusSnapshot;
use rc_client_core::signal_client::{
    ActiveControllerSummary, ConnectGrant, DeviceStatusEvent, DeviceWolCapabilityEvent,
    RelayIncoming, SignalClientHandle, SignalClientOptions, TokenProvider, TokenRefresher,
};

use crate::auth_text;
use crate::daemon_ipc::{self, DaemonAuthError};

/// 单次 `poll` 排空得到的事件集合。
#[derive(Debug, Default)]
pub struct RuntimeEvents {
    /// 最新信令状态快照（若有变化）。
    pub status: Option<ServerStatusSnapshot>,
    /// 账号设备在线状态变化。
    pub device_events: Vec<DeviceStatusEvent>,
    /// 被服务端踢下线的原因（改密/解绑/吊销等），触发回登录页。
    pub kicked_reason: Option<String>,
    /// M5：入站中继会话请求（本端作为被控端），App 决定 offer 给 host 或快速拒绝。
    pub host_incoming: Vec<RelayIncoming>,
    /// 同账号设备「正在被谁控制」的名单变化（设备码 → 活跃控制端；空名单 = 已无人控制）。
    pub control_states: Vec<(String, Vec<ActiveControllerSummary>)>,
    /// 同账号设备远程唤醒（WoL）能力实时变化事件。
    pub wol_events: Vec<DeviceWolCapabilityEvent>,
}

struct Inner {
    signal: Option<Arc<SignalClientHandle>>,
    lan: Option<Arc<LanDiscoveryHandle>>,
    lan_advertising: Option<(u16, bool)>,
    lan_device_id: Option<String>,
    token_hooks: Option<(TokenProvider, TokenRefresher)>,
}

/// 信令运行时句柄。
pub struct SignalRuntime {
    manager: Arc<AuthSessionManager>,
    inner: Mutex<Inner>,
    generation: AtomicU64,
    /// 单原子打包的 `(wol_seq << 1) | (wol_enabled as u64)`，彻底杜绝双原子读写撕裂。
    wol_state: Arc<AtomicU64>,
    /// 独立于 `inner` 的串行化锁：保护 `signal.set_mac_addr` / `signal.set_wol_enabled` 写序，
    /// 绝不与 `inner` 嵌套，也不阻塞 `poll()`。
    wol_apply_lock: Arc<Mutex<()>>,
    wol_refresh_inflight: Arc<AtomicBool>,
}

fn decode_wol_state(packed: u64) -> (u64, bool) {
    (packed >> 1, (packed & 1) != 0)
}

fn bump_wol_state(cell: &AtomicU64, enabled: bool) -> u64 {
    let mut cur = cell.load(Ordering::Acquire);
    loop {
        let next_seq = (cur >> 1).wrapping_add(1);
        let next = (next_seq << 1) | u64::from(enabled);
        match cell.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return next,
            Err(observed) => cur = observed,
        }
    }
}

/// 停掉一个交出去过的信令句柄。
///
/// 句柄可能还被在途的会话 / 被控配置引用着：先请求后台线程立刻收尾（共享引用也管用，
/// 否则旧连接会多活一会儿，触发服务端的重复登录顶号），本运行时独占时再原地等它退出；
/// 仍有别人引用时，由最后一个引用释放时的 `Drop` 完成清理。
fn retire_signal(signal: Option<Arc<SignalClientHandle>>) {
    let Some(signal) = signal else {
        return;
    };
    signal.request_stop();
    if let Ok(mut sole) = Arc::try_unwrap(signal) {
        sole.stop();
    }
}

impl SignalRuntime {
    /// 基于认证运行时构建信令运行时。
    pub fn new(manager: Arc<AuthSessionManager>) -> Self {
        Self {
            manager,
            inner: Mutex::new(Inner {
                signal: None,
                lan: None,
                lan_advertising: None,
                lan_device_id: None,
                token_hooks: None,
            }),
            generation: AtomicU64::new(0),
            wol_state: Arc::new(AtomicU64::new(0)),
            wol_apply_lock: Arc::new(Mutex::new(())),
            wol_refresh_inflight: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 设置/清除自定义令牌提供器与刷新器（用于服务纳管态 / 登录前代理走 `rc-daemon` 单点托管）。
    pub fn set_token_hooks(&self, hooks: Option<(TokenProvider, TokenRefresher)>) {
        self.inner.lock().expect("信令运行时锁").token_hooks = hooks;
    }

    /// 构造基于 `rc-daemon` 单点托管的 `(TokenProvider, TokenRefresher)`。
    ///
    /// - 每次成功取回 `SanitizedAuthSession` 时自动注入 `manager` 内存态（`refresh_token=""`）供 mTLS / `OwnerTicket` 读取；
    /// - `HandoffInProgress` / `Stopping` / `Network` 统一返回瞬态错误文案（绝不误触 Core 重登归类）；
    /// - `ReloginRequired` 回调 `on_relogin` 通知宿主状态机。
    pub fn build_daemon_token_hooks(
        manager: Arc<AuthSessionManager>,
        on_relogin: Arc<dyn Fn(String) + Send + Sync>,
        on_meta: Arc<dyn Fn(Option<String>, u64) + Send + Sync>,
    ) -> (TokenProvider, TokenRefresher) {
        let fetch = Arc::new(move |failed: Option<&str>| -> Result<String, String> {
            match daemon_ipc::ensure_access_token(failed) {
                Ok(sanitized) => {
                    let token = sanitized.access_token.clone();
                    let serial = sanitized.cert_serial_hex.clone();
                    let epoch = sanitized.auth_epoch;
                    // 仅在仍处于登录态时原地更新内存令牌，避免已退役信令线程在登出后复活会话
                    let _ = manager.apply_external_session_if_logged_in(
                        sanitized.into_memory_stored_session(),
                    );
                    on_meta(serial, epoch);
                    Ok(token)
                }
                Err(DaemonAuthError::ReloginRequired(msg)) => {
                    on_relogin(msg.clone());
                    Err(msg)
                }
                Err(err) => Err(err.to_string()),
            }
        });
        let f_prov = Arc::clone(&fetch);
        let provider: TokenProvider = Arc::new(move || f_prov(None));
        let refresher: TokenRefresher = Arc::new(move |stale| fetch(Some(stale)));
        (provider, refresher)
    }

    /// 当前代数（后台回投事件时据此校验是否仍为最新）。
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// 登录/恢复会话后同步：停掉旧信令与 LAN 发现，按当前服务器配置重建。
    ///
    /// `allow_remote_assist` 是用户保存的「允许他人远程协助」门控：建客户端时
    /// 就带上，注册帧第一次上报的就是对的——不必等连上以后再补发一次
    /// （那时 [`Self::set_allow_remote_assist`] 才发得出去，补发失败还会被
    /// 当成用户操作的失败弹出来）。
    ///
    /// 返回新代数；服务器未配置时同样成功（信令保持 Disabled 态、不启动
    /// 局域网发现，`snapshot` 可探测到）。
    pub fn sync(&self, allow_remote_assist: bool) -> Result<u64, String> {
        self.sync_with_options(allow_remote_assist, true, true)
    }

    /// 按完整的被控总开关与端口映射偏好重建信令客户端与局域网发现（默认关闭 WoL 上报）。
    pub fn sync_with_options(
        &self,
        allow_remote_assist: bool,
        allow_remote_control: bool,
        upnp_enabled: bool,
    ) -> Result<u64, String> {
        self.sync_with_full_options(
            allow_remote_assist,
            allow_remote_control,
            upnp_enabled,
            false,
        )
    }

    /// 按完整被控总开关、端口映射与 WoL 隐私偏好重建信令客户端与局域网发现。
    ///
    /// 当 `allow_wol == false` 时，不在本侧探测网卡并在信令刚建立时立刻清空缓存 MAC，防止首次心跳/注册携带 MAC。
    pub fn sync_with_full_options(
        &self,
        allow_remote_assist: bool,
        allow_remote_control: bool,
        upnp_enabled: bool,
        allow_wol: bool,
    ) -> Result<u64, String> {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let expected_packed = bump_wol_state(&self.wol_state, allow_wol);
        let initial_mac = if allow_wol {
            rc_client_core::platform::primary_mac_address()
        } else {
            None
        };
        let cfg = self.manager.server_config();
        // 与 core 信令客户端判定「启用」的条件一致：不满足时信令本就不建连。
        let server_configured =
            cfg.enabled && !cfg.server_host.trim().is_empty() && cfg.signal_port != 0;
        let custom_hooks = self.inner.lock().expect("信令运行时锁").token_hooks.clone();
        let (token_provider, token_refresher) = match custom_hooks {
            Some(pair) => pair,
            None => {
                let manager = Arc::clone(&self.manager);
                let provider: TokenProvider = Arc::new(move || {
                    manager
                        .ensure_valid_access_token()
                        .map_err(auth_text::format_auth_error)
                });
                let manager_refresh = Arc::clone(&self.manager);
                let refresher: TokenRefresher = Arc::new(move |stale| {
                    manager_refresh
                        .refresh_after_unauthorized(stale)
                        .map_err(auth_text::format_auth_error)
                });
                (provider, refresher)
            }
        };
        let device_pubkey = Some(self.manager.cert_manager().device_pubkey_hex());

        // 此刻被控服务还没监听：默认端口被占用时 core 会回退到临时端口，把 9901 报出去等于给
        // 对端一个没人监听的地址。注册帧里先不报局域网候选，等被控端真正监听后由
        // `set_lan_advertising` 把实际端口补进广播。
        let lan_addrs = Vec::new();
        let (prev_signal, prev_lan) = {
            let mut inner = self.inner.lock().expect("信令运行时锁");
            (inner.signal.take(), inner.lan.take())
        };
        if let Some(lan) = prev_lan {
            lan.set_advertising(None);
        }
        retire_signal(prev_signal);

        let signal = Arc::new(SignalClientHandle::spawn_with_options(
            cfg,
            auth_text::local_hostname(),
            lan_addrs,
            SignalClientOptions {
                token_provider: Some(token_provider),
                token_refresher: Some(token_refresher),
                device_pubkey,
                allow_remote_assist,
                allow_remote_control: Some(allow_remote_control),
                dynamic_lan_discovery: true,
                upnp_enabled,
            },
            |_| {},
        ));
        // 无论期间是否发生并发 `set_wol_enabled`，都先按单原子最新 `(seq, enabled)` 在 `wol_apply_lock`
        // 下立即覆写初始 MAC 与开关，杜绝 `SharedState::new` 默认探测的 MAC 在 `allow_wol == false` 时泄漏。
        let apply_initial_wol = |sig: &SignalClientHandle, init_mac: &Option<String>| {
            let _apply = self
                .wol_apply_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let cur_packed = self.wol_state.load(Ordering::Acquire);
            let (_cur_seq, cur_enabled) = decode_wol_state(cur_packed);
            if cur_packed == expected_packed {
                let _ = sig.set_mac_addr(init_mac.clone());
                let _ = sig.set_wol_enabled(allow_wol);
            } else if !cur_enabled {
                let _ = sig.set_mac_addr(None);
                let _ = sig.set_wol_enabled(false);
            } else {
                let mac = init_mac
                    .clone()
                    .or_else(rc_client_core::platform::primary_mac_address);
                let _ = sig.set_mac_addr(mac);
                let _ = sig.set_wol_enabled(true);
            }
        };
        apply_initial_wol(&signal, &initial_mac);
        let mut inner = self.inner.lock().expect("信令运行时锁");
        // 期间有人调过 `stop()`（登出）：刚建好的信令不能装回去，否则登出后信令仍然在线。
        // 代数已变就把它退掉，交给 `stop()` 之后的那次 sync 重建。
        if self.generation.load(Ordering::SeqCst) != generation {
            drop(inner);
            retire_signal(Some(signal));
            return Ok(generation);
        }
        inner.signal = Some(Arc::clone(&signal));
        // 局域网发现只在服务器已配置时启动。发现线程一起来就绑定 UDP 发现端口，
        // 避免无服务端配置时无谓触发防火墙告警弹窗。
        if server_configured {
            // 随机实例 ID 每进程唯一即可（对端按实例 ID 去重展示）。
            let instance_id: u64 = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let lan = Arc::new(LanDiscoveryHandle::spawn(
                instance_id,
                auth_text::local_hostname(),
            ));
            let initial_device_id = inner
                .lan_device_id
                .clone()
                .or_else(|| self.manager.server_config().cached_device_id);
            lan.set_local_device_id(initial_device_id.clone());
            inner.lan_device_id = initial_device_id;
            if let Some(target) = inner.lan_advertising {
                lan.set_advertising(Some(target));
            }
            inner.lan = Some(lan);
        }
        drop(inner);
        // 释放 `inner` 后再次对齐最新 WoL 状态，封死 `apply_initial_wol` 到 `inner.signal = Some(...)` 窗口内并发切换。
        if self.wol_state.load(Ordering::Acquire) != expected_packed {
            apply_initial_wol(&signal, &initial_mac);
        }
        Ok(generation)
    }

    /// 登出：递增代数并停止信令与 LAN 发现。
    pub fn stop(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let _ = bump_wol_state(&self.wol_state, false);
        let (prev_signal, prev_lan) = {
            let mut inner = self.inner.lock().expect("信令运行时锁");
            inner.lan_advertising = None;
            inner.lan_device_id = None;
            (inner.signal.take(), inner.lan.take())
        };
        if let Some(lan) = prev_lan {
            lan.set_advertising(None);
        }
        retire_signal(prev_signal);
    }

    /// 当前信令客户端句柄（未启动时返回 None）。
    ///
    /// 交给会话 / 被控配置（core v0.2.6+ 的 `signal_client`）：会话运行期 P2P → 中继降级时用它
    /// 重新申请中继，被控端中继 → P2P 复探时用它刷新 STUN 映射并复用 UDP 端口。
    pub fn signal_client(&self) -> Option<Arc<SignalClientHandle>> {
        self.inner.lock().expect("信令运行时锁").signal.clone()
    }

    /// 当前信令状态快照（未启动时返回 None）。
    // M2 状态条升级时消费；当前仅供单测。
    #[allow(dead_code)]
    pub fn snapshot(&self) -> Option<ServerStatusSnapshot> {
        self.inner
            .lock()
            .expect("信令运行时锁")
            .signal
            .as_ref()
            .map(|signal| signal.status())
    }

    /// 排空全部待处理事件。
    pub fn poll(&self) -> RuntimeEvents {
        // 阻塞型请求（连接 / 远程开机）在后台线程持有同一把锁。此时跳过本轮
        // 轮询，而不是让 UI 线程等锁——事件都在有界队列里，下一轮再取。
        let Ok(inner) = self.inner.try_lock() else {
            return RuntimeEvents::default();
        };
        let mut events = RuntimeEvents::default();
        if let Some(signal) = inner.signal.as_ref() {
            while let Some(status) = signal.try_recv_status() {
                events.status = Some(status);
            }
            while let Some(event) = signal.try_recv_device_status() {
                events.device_events.push(event);
            }
            if let Some(reason) = signal.try_recv_kicked_reason() {
                events.kicked_reason = Some(reason);
            }
            // M5：入站中继连入排空（被控端桥接）
            while let Some(incoming) = signal.try_recv_incoming() {
                events.host_incoming.push(incoming);
            }
            // 同账号设备的被控名单变化（设备列表据此显示「正在被谁控制」）
            events.control_states = signal.drain_control_state_events();
            // 同账号设备的 WoL 远程唤醒能力实时变化
            while let Some(wol_ev) = signal.try_recv_device_wol_status() {
                events.wol_events.push(wol_ev);
            }
        }
        events
    }

    /// 返回当前信令连接缓存的同账号设备 WoL 能力快照；锁忙返回 `None`（绝不以空表冒充），未启动信令返回 `Some(empty)`。
    pub fn device_wol_capable_snapshot(&self) -> Option<HashMap<String, bool>> {
        let inner = self.inner.try_lock().ok()?;
        Some(
            inner
                .signal
                .as_ref()
                .map(|signal| signal.device_wol_capable_snapshot())
                .unwrap_or_default(),
        )
    }

    /// 实时切换「允许他人远程协助」门控。
    ///
    /// 门控先记进信令客户端、再尝试发 `UpdateAssistState`：信令还没连上时发送
    /// 会失败，但值已经存下，重连后的注册帧会带上它——调用方在离线时可以
    /// 忽略这个错误。
    pub fn set_allow_remote_assist(&self, allow: bool) -> Result<(), String> {
        let inner = self.inner.lock().expect("信令运行时锁");
        match inner.signal.as_ref() {
            Some(signal) => signal.set_allow_remote_assist(allow),
            None => Err("信令未运行，请先登录".into()),
        }
    }

    /// 实时开关「远程唤醒本机」的上报（Wake-on-LAN）。
    ///
    /// 并发与隐私不变量：
    /// - 以单调 `wol_seq` 防止并发切换乱序回写；
    /// - `enabled == false` 时不探测网卡且清空 MAC（`set_mac_addr(None)`）；
    /// - 仅短锁克隆 `Arc<SignalClientHandle>`，在锁外执行网卡枚举与 TLS 写帧，绝不阻塞 `poll()`。
    pub fn set_wol_enabled(&self, enabled: bool) -> Result<(), String> {
        let expected_packed = bump_wol_state(&self.wol_state, enabled);
        let probed_mac = if enabled {
            rc_client_core::platform::primary_mac_address()
        } else {
            None
        };
        if self.wol_state.load(Ordering::Acquire) != expected_packed {
            return Ok(());
        }
        let signal = self.inner.lock().expect("信令运行时锁").signal.clone();
        let Some(signal) = signal else {
            return Ok(());
        };
        let _apply = self
            .wol_apply_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.wol_state.load(Ordering::Acquire) != expected_packed {
            return Ok(());
        }
        let _ = signal.set_mac_addr(probed_mac);
        signal.set_wol_enabled(enabled)
    }

    /// 信令重新连上后刷新「远程开机」用的网卡地址（开关不动；全程在 `inner` 锁外执行探测与网络写帧）。
    pub fn refresh_wol_address(&self) -> Result<(), String> {
        let expected_packed = self.wol_state.load(Ordering::Acquire);
        let (_seq, enabled) = decode_wol_state(expected_packed);
        let probed_mac = if enabled {
            rc_client_core::platform::primary_mac_address()
        } else {
            None
        };
        if self.wol_state.load(Ordering::Acquire) != expected_packed {
            return Ok(());
        }
        let signal = self.inner.lock().expect("信令运行时锁").signal.clone();
        let Some(signal) = signal else {
            return Ok(());
        };
        let _apply = self
            .wol_apply_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.wol_state.load(Ordering::Acquire) != expected_packed {
            return Ok(());
        }
        signal.set_mac_addr(probed_mac)
    }

    /// 异步单飞刷新 WoL 网卡地址（供 `Engine::tick_active` 与 UI 线程在重连时调用，绝不阻塞锁或 UI）。
    pub fn refresh_wol_address_async(&self) {
        let expected_packed = self.wol_state.load(Ordering::Acquire);
        let (_seq, enabled) = decode_wol_state(expected_packed);
        if !enabled {
            // 关闭状态下 MAC 已被清为 None，无需派生后台线程。
            return;
        }
        let signal = self.inner.lock().expect("信令运行时锁").signal.clone();
        let Some(signal) = signal else {
            return;
        };
        if self
            .wol_refresh_inflight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let inflight = Arc::clone(&self.wol_refresh_inflight);
        let wol_state = Arc::clone(&self.wol_state);
        let wol_apply_lock = Arc::clone(&self.wol_apply_lock);
        let spawn_res = std::thread::Builder::new()
            .name("rc-wol-refresh".to_string())
            .spawn(move || {
                struct ClearFlag(Arc<AtomicBool>);
                impl Drop for ClearFlag {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _guard = ClearFlag(inflight);
                let probed_mac = rc_client_core::platform::primary_mac_address();
                let _apply = wol_apply_lock.lock().unwrap_or_else(|e| e.into_inner());
                if wol_state.load(Ordering::Acquire) != expected_packed {
                    return;
                }
                let _ = signal.set_mac_addr(probed_mac);
            });
        if spawn_res.is_err() {
            self.wol_refresh_inflight.store(false, Ordering::Release);
        }
    }

    /// 发起 9 位码连接请求（阻塞，调用方须在工作线程执行）。
    ///
    /// `takeover`：目标正在被别的设备控制时，同账号可以接管（现有的控制端会被断开）。
    /// 不带接管去连一台正被控制的设备，服务端会以「目标设备正在被控制」拒绝——界面据此
    /// 问用户要不要接管，再带着 `takeover` 重来。
    pub fn request_connect(
        &self,
        target_id: &str,
        timeout: Duration,
        takeover: bool,
    ) -> Result<ConnectGrant, String> {
        let signal = self
            .inner
            .lock()
            .expect("信令运行时锁")
            .signal
            .clone()
            .ok_or_else(|| "信令未运行，请先登录".to_string())?;
        signal.request_connect_with_takeover(target_id, timeout, takeover)
    }

    /// 携带连接路由模式发起连接凭据请求（`tcp_relay` 走纯中继分配）。
    pub fn request_connect_with_mode(
        &self,
        target_id: &str,
        timeout: Duration,
        takeover: bool,
        mode: rc_client_core::app_prefs::ConnectionMode,
    ) -> Result<ConnectGrant, String> {
        let never_cancel = AtomicBool::new(false);
        self.request_connect_with_mode_cancellable(
            target_id,
            timeout,
            takeover,
            mode,
            &never_cancel,
        )
    }

    /// 携带取消标志的连接凭据请求：若等待前或拿到凭据后发现已取消，则主动发送 `ConnectCancel`。
    pub fn request_connect_with_mode_cancellable(
        &self,
        target_id: &str,
        timeout: Duration,
        takeover: bool,
        mode: rc_client_core::app_prefs::ConnectionMode,
        cancel: &AtomicBool,
    ) -> Result<ConnectGrant, String> {
        if cancel.load(Ordering::Acquire) {
            return Err("已取消连接".into());
        }
        let signal = {
            let inner = self.inner.lock().expect("信令运行时锁");
            inner
                .signal
                .as_ref()
                .cloned()
                .ok_or_else(|| "信令未运行，请先登录".to_string())?
        };
        let result = if mode == rc_client_core::app_prefs::ConnectionMode::TcpRelay {
            signal.request_relay_with_takeover(target_id, timeout, takeover)
        } else {
            signal.request_connect_with_options(target_id, timeout, takeover, Some(mode.as_str()))
        };
        if cancel.load(Ordering::Acquire) {
            if let Ok(grant) = &result {
                signal.send_connect_cancel(&grant.session_id, Some(target_id.to_string()));
            }
            return Err("已取消连接".into());
        }
        result
    }

    /// 实时切换是否允许本机作为同账号被控端接受远控。
    pub fn set_allow_remote_control(&self, allow: bool) -> Result<(), String> {
        let inner = self.inner.lock().expect("信令运行时锁");
        match inner.signal.as_ref() {
            Some(signal) => signal.set_allow_remote_control(allow),
            None => Err("信令未运行，请先登录".into()),
        }
    }

    /// 动态开启或关闭 UPnP / NAT-PMP / PCP 自动端口映射。
    pub fn set_upnp_enabled(&self, enabled: bool) {
        let inner = self.inner.lock().expect("信令运行时锁");
        if let Some(signal) = inner.signal.as_ref() {
            signal.set_upnp_enabled(enabled);
        }
    }

    /// 查询当前 UPnP / NAT-PMP / PCP 自动端口映射状态快照（短锁克隆句柄后于锁外查询，零嵌套持锁）。
    pub fn upnp_status(&self) -> Option<rc_client_core::upnp::UpnpStatus> {
        let signal = self.inner.lock().expect("信令运行时锁").signal.clone();
        signal.map(|s| s.upnp_status())
    }

    /// 请求同账号的一台设备断开远程控制（`controller` / `session` 都为 `None` = 断开全部）。
    ///
    /// 只负责把请求发出去：结果以服务端随后推送的被控名单为准（那台设备的名单清空）。
    /// 只能对自己的设备这样做，服务端对跨账号的请求回 `forbidden`。
    pub fn force_disconnect(
        &self,
        target_id: &str,
        controller: Option<&str>,
        session: Option<&str>,
    ) -> Result<(), String> {
        let signal = self
            .inner
            .lock()
            .expect("信令运行时锁")
            .signal
            .clone()
            .ok_or_else(|| "信令未运行，请先登录".to_string())?;
        // 失败只可能是本地原因（设备码格式、信令没连上），原因原样返回
        signal.force_disconnect_device(target_id, controller, session)
    }

    /// 向服务端发起远程开机请求（阻塞 ≤ `timeout`，调用方须在工作线程执行）。
    ///
    /// 本机没有目标设备的 MAC 地址：唤醒包由同账号在线设备或服务端转发，
    /// 这里只负责拿回结果。成功返回提示文案，失败返回原因。
    pub fn request_wol(&self, target_id: &str, timeout: Duration) -> Result<String, String> {
        let signal = self
            .inner
            .lock()
            .expect("信令运行时锁")
            .signal
            .clone()
            .ok_or_else(|| "信令未运行，请先登录".to_string())?;
        let ack = signal
            .request_wol(target_id, timeout)
            .map_err(|e| auth_text::ui_error_text(&e))?;
        if !ack.ok {
            let from_catalog = ack.ui_error.as_ref().map(auth_text::ui_error_text);
            let from_server = (!ack.message.trim().is_empty()).then(|| ack.message.clone());
            return Err(from_catalog
                .or(from_server)
                .unwrap_or_else(|| "服务端拒绝了唤醒请求".to_string()));
        }
        Ok(wol_success_text(&ack.method))
    }

    /// 把出站代理应用到正在运行的信令客户端并立即重连以切换通道。
    ///
    /// 信令未运行时返回 `Err`（此时只需进程级配置，登录时自然生效）。
    pub fn set_proxy(&self, proxy: rc_client_core::proxy::ProxyConfig) -> Result<(), String> {
        let inner = self.inner.lock().expect("信令运行时锁");
        let Some(signal) = inner.signal.as_ref() else {
            return Err("信令未运行".into());
        };
        signal.set_proxy_config(Some(proxy));
        signal.trigger_reconnect("proxy config changed");
        Ok(())
    }

    /// 设置局域网 mDNS / 信标广播目标（`Some((port, requires_password))` 开启，`None` 停止广播）。
    pub fn set_lan_advertising(&self, target: Option<(u16, bool)>) {
        let lan = {
            let mut inner = self.inner.lock().expect("信令运行时锁");
            inner.lan_advertising = target;
            inner.lan.clone()
        };
        if let Some(lan) = lan {
            lan.set_advertising(target);
        }
    }

    /// 同步本机设备码至局域网发现实例，供 mDNS TXT 与多播信标携带。
    pub fn set_lan_local_device_id(&self, device_id: Option<String>) {
        let lan = {
            let mut inner = self.inner.lock().expect("信令运行时锁");
            inner.lan_device_id = device_id.clone();
            inner.lan.clone()
        };
        if let Some(lan) = lan {
            lan.set_local_device_id(device_id);
        }
    }

    /// 按 9 位设备码查询局域网直连候选地址列表（双栈多地址排序）。
    pub fn lookup_lan_addrs(&self, device_id: &str) -> Vec<SocketAddr> {
        let lan = self.inner.lock().expect("信令运行时锁").lan.clone();
        lan.map(|lan| lan.lookup_lan_addrs(device_id))
            .unwrap_or_default()
    }

    /// 切网后清空局域网缓存并重新探测网卡与 mDNS 记录。
    pub fn clear_and_refresh_lan(&self) {
        let lan = self.inner.lock().expect("信令运行时锁").lan.clone();
        if let Some(lan) = lan {
            lan.clear_and_refresh();
        }
    }

    /// LAN 发现的对端快照（直连加速候选）。
    pub fn lan_peers(&self) -> Vec<rc_client_core::lan_discovery::LanPeer> {
        self.inner
            .lock()
            .expect("信令运行时锁")
            .lan
            .as_ref()
            .map(|lan| lan.peers())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rc_client_core::cert_manager::CertManager;
    use rc_client_core::server_config::ServerConfig;

    // 约定：这里的单测不得打开任何监听套接字。`cargo test` 的测试程序放在
    // 带哈希的路径下，依赖一变路径就变，而 Windows 防火墙对每个新路径的程序
    // 第一次监听端口都会弹一次「允许入站连接」确认——一个绑定 UDP 的单测
    // 等于让每次改动都弹一次窗。

    /// 在临时目录构造认证运行时（服务器未配置），保证单测不触碰真实用户配置。
    fn test_runtime(tag: &str) -> (SignalRuntime, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("rc-win-runtime-{tag}-{}", std::process::id()));
        let cert = CertManager::load_or_init(dir.clone()).expect("证书初始化失败");
        let cfg = ServerConfig {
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
        let manager = Arc::new(AuthSessionManager::new(
            cfg,
            dir.join("auth.json"),
            Arc::new(cert),
        ));
        (SignalRuntime::new(manager), dir)
    }

    #[test]
    fn sync_and_stop_advance_generation() {
        let (runtime, dir) = test_runtime("gen");
        let gen0 = runtime.generation();
        let gen1 = runtime.sync(true).expect("sync 失败");
        assert_eq!(gen1, gen0 + 1);
        assert!(runtime.snapshot().is_some());
        // 服务器未配置：信令已建但保持 Disabled，且不得启动局域网发现
        // （它会绑定 UDP 监听，见 `sync` 的说明）
        {
            let inner = runtime.inner.lock().expect("信令运行时锁");
            assert!(inner.signal.is_some());
            assert!(inner.lan.is_none(), "服务器未配置时不应启动局域网发现");
        }
        assert!(runtime.lan_peers().is_empty());
        runtime.stop();
        assert_eq!(runtime.generation(), gen1 + 1);
        assert!(runtime.snapshot().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_between_sync_phases_leaves_no_signal_running() {
        let (runtime, dir) = test_runtime("stop-race");
        // 复现竞态窗口：sync 已取出旧句柄、新句柄尚未装回时 stop() 插进来
        runtime.sync(true).expect("sync 失败");
        {
            let mut inner = runtime.inner.lock().expect("信令运行时锁");
            let _ = inner.signal.take();
        }
        runtime.stop();
        assert!(
            runtime.snapshot().is_none(),
            "stop 之后不得留下仍在运行的信令"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn poll_returns_empty_before_signal_run() {
        let (runtime, dir) = test_runtime("poll");
        let events = runtime.poll();
        assert!(events.status.is_none());
        assert!(events.device_events.is_empty());
        assert!(events.kicked_reason.is_none());
        assert!(events.host_incoming.is_empty());
        assert!(events.control_states.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn force_disconnect_requires_running_signal() {
        let (runtime, dir) = test_runtime("force-disconnect");
        assert!(runtime.force_disconnect("123456789", None, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn assist_gate_requires_running_signal() {
        let (runtime, dir) = test_runtime("assist");
        assert!(runtime.set_allow_remote_assist(false).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wol_gate_is_a_noop_without_a_running_signal() {
        let (runtime, dir) = test_runtime("wol");
        // 信令没起（登录前 / 登出后）：不该报错
        assert!(runtime.set_wol_enabled(true).is_ok());
        assert!(runtime.set_wol_enabled(false).is_ok());
        assert!(runtime.refresh_wol_address().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wol_gate_before_the_signal_connects_fails_to_send_but_stores() {
        let (runtime, dir) = test_runtime("wol-offline");
        runtime.sync(true).expect("sync 失败");
        // 服务器未配置：发送一定失败——这是「还没连上」的正常情况，值已经记下，
        // 调用方据此忽略错误（与「允许他人远程协助」门控同一口径）
        assert!(runtime.set_wol_enabled(true).is_err());
        assert!(runtime.set_wol_enabled(false).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lan_peers_empty_when_stopped() {
        let (runtime, dir) = test_runtime("lan");
        assert!(runtime.lan_peers().is_empty());
        assert!(runtime.lookup_lan_addrs("419450905").is_empty());
        runtime.set_lan_local_device_id(Some("419450905".to_string()));
        runtime.set_lan_advertising(Some((9901, true)));
        runtime.clear_and_refresh_lan();
        assert!(runtime.lookup_lan_addrs("419450905").is_empty());
        runtime.stop();
        let inner = runtime.inner.lock().expect("信令运行时锁");
        assert!(inner.lan_advertising.is_none());
        assert!(inner.lan_device_id.is_none());
        drop(inner);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelled_connect_aborts_immediately_before_signaling() {
        let (runtime, dir) = test_runtime("cancel-connect");
        let cancel = super::AtomicBool::new(true);
        let err = runtime
            .request_connect_with_mode_cancellable(
                "419450905",
                Duration::from_secs(1),
                false,
                rc_client_core::app_prefs::ConnectionMode::Auto,
                &cancel,
            )
            .expect_err("预取消令牌应立即中止请求");
        assert!(err.contains("已取消连接"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// 远程开机请求等待服务端确认的上限。
pub const WOL_TIMEOUT: Duration = Duration::from_secs(15);

/// 远程开机成功文案（按服务端报告的唤醒方式）。
pub fn wol_success_text(method: &str) -> String {
    let how = match method {
        "already_online" => return "设备已在线，无需唤醒".to_string(),
        "lan_peer" => "已通过局域网内的同账号设备发送唤醒包",
        "server" => "服务端已转发唤醒请求",
        _ => "唤醒请求已发送",
    };
    format!("{how}，等待设备上线…")
}

#[cfg(test)]
mod wol_text_tests {
    use super::wol_success_text;

    #[test]
    fn success_text_follows_method() {
        assert_eq!(wol_success_text("already_online"), "设备已在线，无需唤醒");
        assert!(wol_success_text("lan_peer").starts_with("已通过局域网"));
        assert!(wol_success_text("server").contains("服务端"));
        assert_eq!(wol_success_text(""), "唤醒请求已发送，等待设备上线…");
    }
}
