//! Windows 后台服务代理模式下的跨进程 [`SessionSignalingProxy`] 实现（零 `unsafe`）。
//!
//! 当 `rc-ui` 通过 `rc-host-agent` 维护信令长连接（`UiSessionConfig.signal_client == None`）时，
//! 本代理经命名管道转发：
//! - `is_proxy_active`（300ms 短超时查询，失败回退检查本机生效出站代理）；
//! - `probe_tcp_external_addr` 与 `exchange_tcp_punch_coord`（在调用线程以 25ms 切片 + `CancelIoEx`
//!   等待响应，零额外线程、零悬空句柄）；
//! - `request_relay`（运行期 P2P→Relay 降级令牌续签，完整还原 `local_udp_outbound_interface`）；
//! - `send_connect_cancel`（有界并发 `<= 8` 的非阻塞单次尽力投递，绝不阻塞退出路径且绝不重试）。

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use rc_client_core::debug_log::P2pFailCause;
use rc_client_core::net_iface::LocalInterface;
use rc_client_core::proxy;
use rc_client_core::session_bridge::SessionSignalingProxy;
use rc_client_core::signal_client::{ConnectGrant, TcpPunchCoordIncoming};
use rc_client_core::tcp_p2p::{TcpProbeError, TcpProbeOutcome};

use crate::agent_ipc::{self, ConnectGrantReply, LocalInterfaceDto, Request};

const PROXY_ACTIVE_QUERY_TIMEOUT_MS: u32 = 300;
const CANCEL_CONNECT_IPC_TIMEOUT_MS: u32 = 250;
const MAX_INFLIGHT_CANCEL_IPC: usize = 8;
const MAX_TCP_PROBE_IPC_MS: u64 = 4_000;
const MAX_TCP_COORD_IPC_MS: u64 = 5_000;
const MAX_RELAY_RENEW_IPC_MS: u64 = 10_000;

/// 为代理续签分配高段独立请求 ID（与 `rc-ui` 的小整数 `request_id` 空间不冲突）。
static NEXT_PROXY_REQ_ID: AtomicU64 = AtomicU64::new(0x4000_0000_0000_0001);
static INFLIGHT_CANCEL_IPC: AtomicUsize = AtomicUsize::new(0);

struct CancelInflightGuard;
impl Drop for CancelInflightGuard {
    fn drop(&mut self) {
        INFLIGHT_CANCEL_IPC.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_reserve_cancel_ipc_slot() -> Option<CancelInflightGuard> {
    let mut cur = INFLIGHT_CANCEL_IPC.load(Ordering::Acquire);
    loop {
        if cur >= MAX_INFLIGHT_CANCEL_IPC {
            return None;
        }
        match INFLIGHT_CANCEL_IPC.compare_exchange_weak(
            cur,
            cur + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Some(CancelInflightGuard),
            Err(observed) => cur = observed,
        }
    }
}

fn duration_to_clamped_ms(timeout: Duration, min_ms: u64, max_ms: u64) -> u64 {
    u64::try_from(timeout.as_millis())
        .unwrap_or(u64::MAX)
        .clamp(min_ms, max_ms)
}

/// 通过 `rc-host-agent` 本地命名管道代理信令能力的跨进程桥接实现。
#[derive(Clone, Debug)]
pub struct WinAgentIpcSignalingProxy {
    pipe_override: Option<String>,
}

impl WinAgentIpcSignalingProxy {
    /// 构造默认指向当前会话 `rc-host-agent` 命名管道的代理句柄。
    pub fn default_agent() -> Self {
        Self {
            pipe_override: None,
        }
    }

    /// 构造指向显式命名管道路径的代理句柄（供集成测试直连独立 `ipc_server::serve_named`）。
    pub fn with_pipe(pipe: impl Into<String>) -> Self {
        Self {
            pipe_override: Some(pipe.into()),
        }
    }

    fn resolve_pipe(&self) -> String {
        self.pipe_override
            .clone()
            .unwrap_or_else(agent_ipc::pipe_name)
    }
}

impl SessionSignalingProxy for WinAgentIpcSignalingProxy {
    fn is_proxy_active(&self) -> bool {
        let pipe = self.resolve_pipe();
        match agent_ipc::call_pipe_typed(
            &pipe,
            &Request::GetSignalProxyActive,
            PROXY_ACTIVE_QUERY_TIMEOUT_MS,
        ) {
            Ok(resp) if resp.ok => resp.get::<bool>("active").unwrap_or(false),
            _ => proxy::resolve_effective_proxy(&proxy::active_proxy_config())
                .ok()
                .flatten()
                .is_some(),
        }
    }

    fn probe_tcp_external_addr(
        &self,
        outbound_iface: Option<&LocalInterface>,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<TcpProbeOutcome, TcpProbeError> {
        if cancel.load(Ordering::Acquire) {
            return Err(TcpProbeError {
                cause: P2pFailCause::CancelledByUser,
                message: "TcpProbe 已取消".to_string(),
            });
        }
        if timeout.is_zero() {
            return Err(TcpProbeError {
                cause: P2pFailCause::TcpProbeFailed,
                message: "TcpProbe 预算耗尽".to_string(),
            });
        }
        let timeout_ms = duration_to_clamped_ms(timeout, 200, MAX_TCP_PROBE_IPC_MS);
        let ipc_timeout_ms = (timeout_ms as u32).saturating_add(600);
        let req = Request::ProbeTcpExternalAddr {
            outbound_iface: outbound_iface.map(LocalInterfaceDto::from),
            timeout_ms,
        };
        let pipe = self.resolve_pipe();
        match agent_ipc::call_pipe_typed_cancellable(&pipe, &req, ipc_timeout_ms, cancel) {
            Ok(resp) if resp.ok => {
                if let Some(outcome) = resp.get::<TcpProbeOutcome>("outcome") {
                    Ok(outcome)
                } else if let Some(err) = resp.get::<TcpProbeError>("probe_error") {
                    Err(err)
                } else {
                    Err(TcpProbeError {
                        cause: P2pFailCause::TcpProbeFailed,
                        message: "后台服务返回空 TcpProbe 应答".to_string(),
                    })
                }
            }
            Ok(resp) => Err(TcpProbeError {
                cause: if cancel.load(Ordering::Acquire) {
                    P2pFailCause::CancelledByUser
                } else {
                    P2pFailCause::TcpProbeFailed
                },
                message: resp
                    .error
                    .unwrap_or_else(|| "后台服务 TcpProbe 探测失败".to_string()),
            }),
            Err(err) => Err(TcpProbeError {
                cause: if cancel.load(Ordering::Acquire) {
                    P2pFailCause::CancelledByUser
                } else {
                    P2pFailCause::TcpProbeFailed
                },
                message: err.to_string(),
            }),
        }
    }

    fn exchange_tcp_punch_coord(
        &self,
        target_id: &str,
        session_id: &str,
        public_tcp_addrs: Vec<String>,
        lan_tcp_addrs: Vec<String>,
        nonce: Option<&str>,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<TcpPunchCoordIncoming, String> {
        if cancel.load(Ordering::Acquire) {
            return Err("TCP P2P 协调已取消".to_string());
        }
        if timeout.is_zero() {
            return Err("等待服务端 tcp_punch_coord 超时".to_string());
        }
        let timeout_ms = duration_to_clamped_ms(timeout, 200, MAX_TCP_COORD_IPC_MS);
        let ipc_timeout_ms = (timeout_ms as u32).saturating_add(800);
        let req = Request::ExchangeTcpPunchCoord {
            target_id: target_id.to_string(),
            session_id: session_id.to_string(),
            public_tcp_addrs,
            lan_tcp_addrs,
            nonce: nonce.map(str::to_string),
            timeout_ms,
        };
        let pipe = self.resolve_pipe();
        let resp = agent_ipc::call_pipe_typed_cancellable(&pipe, &req, ipc_timeout_ms, cancel)
            .map_err(|e| e.to_string())?;
        if !resp.ok {
            return Err(resp
                .error
                .unwrap_or_else(|| "后台服务 TCP 打洞协调失败".to_string()));
        }
        resp.get::<TcpPunchCoordIncoming>("coord")
            .ok_or_else(|| "后台服务返回异常 TCP 打洞协调应答".to_string())
    }

    fn request_relay(&self, target_id: &str, timeout: Duration) -> Result<ConnectGrant, String> {
        if timeout.is_zero() {
            return Err("续签中继令牌超时".to_string());
        }
        let timeout_ms = duration_to_clamped_ms(timeout, 500, MAX_RELAY_RENEW_IPC_MS);
        let ipc_timeout_ms = (timeout_ms as u32).saturating_add(2_000);
        let request_id = NEXT_PROXY_REQ_ID.fetch_add(1, Ordering::Relaxed);
        let req = Request::RequestConnect {
            request_id,
            target_id: target_id.to_string(),
            timeout_ms,
            takeover: false,
            connection_mode: "tcp_relay".to_string(),
        };
        let pipe = self.resolve_pipe();
        let resp =
            agent_ipc::call_pipe_typed(&pipe, &req, ipc_timeout_ms).map_err(|e| e.to_string())?;
        if !resp.ok {
            return Err(resp
                .error
                .unwrap_or_else(|| "后台服务续签中继令牌失败".to_string()));
        }
        resp.get::<ConnectGrantReply>("reply")
            .map(ConnectGrantReply::into_grant)
            .ok_or_else(|| "后台服务返回异常中继续签应答".to_string())
    }

    fn send_connect_cancel(&self, session_id: &str, target_id: Option<String>) {
        let sid = session_id.trim();
        if sid.is_empty() {
            return;
        }
        let Some(slot_guard) = try_reserve_cancel_ipc_slot() else {
            return;
        };
        let pipe = self.resolve_pipe();
        let req = Request::SendConnectCancel {
            session_id: sid.to_string(),
            target_id: target_id.unwrap_or_default().trim().to_string(),
        };
        let _ = std::thread::Builder::new()
            .name("rc-win-sig-cancel-ipc".to_string())
            .spawn(move || {
                let _guard = slot_guard;
                let _ = agent_ipc::call_pipe_typed(&pipe, &req, CANCEL_CONNECT_IPC_TIMEOUT_MS);
            });
    }
}
