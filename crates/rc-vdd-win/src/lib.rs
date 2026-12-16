//! RabbitControl Windows 虚拟显示器引擎（零改 `rabbitcontrol-core`、零自签驱动）。
//!
//! # 架构与并发不变量
//! - **驱动解耦**：首选对接微软 WHQL 已签名 Parsec VDD（`ParsecDriverClient`，100ms 自休眠心跳 +
//!   内核级 ~1s 断连自毁防幽灵屏），未来可平滑扩展其他 `IddCx` 驱动后端；
//! - **单点仲裁防双心跳冲突（P1-4）**：支持注册可选的守护服务委托代理（[`VddDaemonProxy`]），
//!   当 `rc-daemon` 可达时全部插拔/心跳均由 Session 0 `rc-daemon` 单点托管，仅在无服务便携态下
//!   按权限尝试本地直连；
//! - **零死锁锁序**：控制串行锁 `OP_LOCK` 仅保护低频创建/销毁，驱动句柄锁仅在单次有界 IOCTL 持有，
//!   内存台账锁 `registry` 永远是纯内存微秒级叶子锁，严禁跨锁嵌套或持锁 I/O；
//! - **防探测风暴**：[`is_available_fast`] 内置 5 秒只读状态缓存，创建/销毁/安装时主动失效。

#![deny(missing_docs)]
#![deny(unsafe_code)]

pub mod installer;
pub mod parsec_ioctl;
pub mod registry;
pub mod topology_plan;
pub mod types;
pub mod win_display;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::parsec_ioctl::ParsecDriverClient;
use crate::types::{
    clamp_virtual_request_size, VddDriverState, VddStatusSnapshot, VirtualDisplayRecord,
    MAX_VIRTUAL_DISPLAYS,
};

/// 快速状态探测结果缓存 TTL（5 秒，防止控制面高频刷新形成 SetupAPI / 管道探测风暴）。
const STATUS_CACHE_TTL: Duration = Duration::from_secs(5);

/// 可选的守护服务单点代理接口（由 Stage 2 接入 `rc-daemon` 命名管道实现）。
pub trait VddDaemonProxy: Send + Sync {
    /// 查询守护服务侧的虚拟显示器驱动状态；
    /// 仅当守护服务未运行时返回 `None` 以允许便携回退；守护服务在跑但单次通信异常时返回 `Some(Err(..))` 防误缓存本地错误。
    fn probe_status(&self) -> Option<Result<VddStatusSnapshot, String>>;

    /// 请守护服务单点分配并插入一块驱动虚拟屏，返回 `(driver_slot, serial)`；
    /// 返回 `None` 表示守护服务不可达，交由调用方决定是否回退本地直连。
    fn plug_slot(&self) -> Option<Result<(u32, u32), String>>;

    /// 请守护服务拔除指定槽位；返回 `None` 表示守护服务不可达。
    fn unplug_slot(&self, slot: u32) -> Option<Result<(), String>>;

    /// 请守护服务批量拔除归属本调用方的全部槽位；返回 `None` 表示守护服务不可达。
    fn unplug_all_owned(&self) -> Option<Result<(), String>>;
}

static DAEMON_PROXY: OnceLock<Arc<dyn VddDaemonProxy>> = OnceLock::new();
static LOCAL_DRIVER: OnceLock<ParsecDriverClient> = OnceLock::new();
static OP_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static STATUS_CACHE: OnceLock<Mutex<Option<(Instant, VddStatusSnapshot)>>> = OnceLock::new();
static STATUS_CACHE_GEN: AtomicU64 = AtomicU64::new(1);

fn local_driver() -> &'static ParsecDriverClient {
    LOCAL_DRIVER.get_or_init(ParsecDriverClient::new)
}

fn op_lock() -> &'static Mutex<()> {
    OP_LOCK.get_or_init(|| Mutex::new(()))
}

fn status_cache_lock() -> &'static Mutex<Option<(Instant, VddStatusSnapshot)>> {
    STATUS_CACHE.get_or_init(|| Mutex::new(None))
}

/// 注册守护服务单点代理（进程启动阶段调用一次；注册后所有虚拟屏插拔优先由 `rc-daemon` 单点托管）。
pub fn register_daemon_proxy(proxy: Arc<dyn VddDaemonProxy>) -> bool {
    let ok = DAEMON_PROXY.set(proxy).is_ok();
    invalidate_status_cache();
    ok
}

/// 主动失效驱动状态缓存（递增代次防止并发旧探测乱序回填）。
pub fn invalidate_status_cache() {
    STATUS_CACHE_GEN.fetch_add(1, Ordering::AcqRel);
    *status_cache_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
}

/// 实时探测当前虚拟显示器驱动与通道状态（优先走已注册的 `rc-daemon` 代理，未运行则探测本机）。
pub fn probe_status() -> VddStatusSnapshot {
    let start_gen = STATUS_CACHE_GEN.load(Ordering::Acquire);
    let (snap, cacheable) = if let Some(proxy) = DAEMON_PROXY.get() {
        match proxy.probe_status() {
            Some(Ok(mut daemon_snap)) => {
                daemon_snap.via_daemon = true;
                (daemon_snap, true)
            }
            Some(Err(err)) => (
                VddStatusSnapshot {
                    state: VddDriverState::Unavailable,
                    backend: "parsec-vdd".to_string(),
                    driver_version: None,
                    via_daemon: true,
                    driver_installed: false,
                    active_count: registry::count(),
                    detail: Some(format!("守护服务通信暂时异常：{err}")),
                },
                false,
            ),
            None => (probe_local_snapshot(), true),
        }
    } else {
        (probe_local_snapshot(), true)
    };
    if cacheable {
        let mut cache = status_cache_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if STATUS_CACHE_GEN.load(Ordering::Acquire) == start_gen {
            *cache = Some((Instant::now(), snap.clone()));
        }
    }
    snap
}

fn probe_local_snapshot() -> VddStatusSnapshot {
    let res = installer::probe_local_driver();
    VddStatusSnapshot {
        state: res.state,
        backend: "parsec-vdd".to_string(),
        driver_version: res.version,
        via_daemon: false,
        driver_installed: res.state != VddDriverState::NotInstalled,
        active_count: registry::count(),
        detail: res.detail,
    }
}

/// 带 5 秒缓存的快速状态查询（适合 `supports_window_virtual_display` 等频繁调用点，零风暴）。
pub fn cached_status() -> VddStatusSnapshot {
    {
        let guard = status_cache_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((at, ref snap)) = *guard {
            if at.elapsed() < STATUS_CACHE_TTL {
                return snap.clone();
            }
        }
    }
    probe_status()
}

/// 快速判断当前是否可创建虚拟显示器（带 5 秒缓存）。
#[must_use]
pub fn is_available_fast() -> bool {
    cached_status().is_ready()
}

/// 创建一块新的虚拟显示器，自动完成扩展排布、目标分辨率与 200% DPI 激活（含两级回退与失败原子拔屏）。
///
/// - `width` / `height`：期望逻辑尺寸（自动钳制至 `640..=3840` × `480..=2160` 偶数）；
/// - `hidpi`：是否启用 2× HiDPI（`true` 时优先激活 2× 物理模式 + 200% DPI，失败回退 1× @ 100%）。
pub fn create_virtual_display(
    width: u32,
    height: u32,
    hidpi: bool,
) -> Result<VirtualDisplayRecord, String> {
    let _op_guard = op_lock().lock().unwrap_or_else(|e| e.into_inner());
    if registry::is_at_capacity() {
        return Err(format!("最多同时创建 {MAX_VIRTUAL_DISPLAYS} 个虚拟显示器"));
    }

    let (req_w, req_h) = clamp_virtual_request_size(width, height);
    let before_devices = win_display::enumerate_display_devices();
    let before_available_ccd = win_display::snapshot_available_ccd_devices();

    // 优先通过 rc-daemon 单点插槽；若无守护服务则便携回退本地驱动句柄。
    let (driver_slot, serial, via_daemon) = if let Some(proxy) = DAEMON_PROXY.get() {
        match proxy.plug_slot() {
            Some(Ok((slot, ser))) => (slot, ser, true),
            Some(Err(err)) => {
                invalidate_status_cache();
                return Err(err);
            }
            None => {
                let slot = local_driver().add_display()?;
                (slot, registry::allocate_serial(), false)
            }
        }
    } else {
        let slot = local_driver().add_display()?;
        (slot, registry::allocate_serial(), false)
    };

    let activated = match win_display::wait_and_configure_new_virtual_display(
        &before_devices,
        &before_available_ccd,
        req_w,
        req_h,
        hidpi,
    ) {
        Ok(mon) => mon,
        Err(err) => {
            // 配置失败必须立即原子拔除刚插入的槽位，杜绝幽灵虚拟屏残留。
            tracing::warn!(
                slot = driver_slot,
                via_daemon,
                "[rc-vdd-win] 虚拟屏配置失败，立即回滚拔除槽位：{err}"
            );
            rollback_slot(driver_slot, via_daemon);
            invalidate_status_cache();
            return Err(err);
        }
    };

    let rec = VirtualDisplayRecord {
        display_id: activated.display_id,
        serial,
        driver_slot,
        device_name: activated.device_name,
        name: format!("虚拟显示屏 {serial}"),
        origin_x: activated.origin_x,
        origin_y: activated.origin_y,
        physical_width: activated.physical_width,
        physical_height: activated.physical_height,
        logical_width: activated.logical_width,
        logical_height: activated.logical_height,
        hidpi_effective: activated.hidpi_effective,
        scale_pct: activated.scale_pct,
        refresh_hz: activated.refresh_hz,
        is_main: activated.is_main,
        via_daemon,
    };
    registry::upsert(rec.clone());
    invalidate_status_cache();
    tracing::info!(
        display_id = rec.display_id,
        slot = rec.driver_slot,
        device = %rec.device_name,
        phys = %format_args!("{}x{}", rec.physical_width, rec.physical_height),
        logical = %format_args!("{}x{}", rec.logical_width, rec.logical_height),
        scale_pct = rec.scale_pct,
        refresh_hz = rec.refresh_hz,
        via_daemon,
        "[rc-vdd-win] 虚拟显示器已就绪"
    );
    Ok(rec)
}

fn rollback_slot(slot: u32, via_daemon: bool) {
    if via_daemon {
        if let Some(proxy) = DAEMON_PROXY.get() {
            let _ = proxy.unplug_slot(slot);
            return;
        }
    }
    let _ = local_driver().remove_display(slot);
}

/// 销毁本进程持有的指定 `display_id` 虚拟显示器；若存在并成功拔除返回 `true`。
pub fn destroy_virtual_display(display_id: u32) -> bool {
    let _op_guard = op_lock().lock().unwrap_or_else(|e| e.into_inner());
    let Some(removed) = registry::remove_by_display_id(display_id) else {
        return false;
    };
    if removed.via_daemon {
        if let Some(proxy) = DAEMON_PROXY.get() {
            if let Some(Err(err)) = proxy.unplug_slot(removed.driver_slot) {
                tracing::warn!(
                    display_id,
                    slot = removed.driver_slot,
                    "[rc-vdd-win] 经守护服务拔除虚拟屏失败：{err}"
                );
            }
        }
    } else if let Err(err) = local_driver().remove_display(removed.driver_slot) {
        tracing::warn!(
            display_id,
            slot = removed.driver_slot,
            "[rc-vdd-win] 本地拔除虚拟屏失败：{err}"
        );
    }
    invalidate_status_cache();
    true
}

/// 销毁本进程持有的全部虚拟显示器（幂等，会话退出/顶替/进程清理必调）。
pub fn destroy_all_virtual_displays() {
    let _op_guard = op_lock().lock().unwrap_or_else(|e| e.into_inner());
    let all = registry::take_all();
    let has_daemon_slots = all.iter().any(|r| r.via_daemon);
    let local_slots: Vec<u32> = all
        .iter()
        .filter(|r| !r.via_daemon)
        .map(|r| r.driver_slot)
        .collect();
    if has_daemon_slots {
        if let Some(proxy) = DAEMON_PROXY.get() {
            if let Some(Err(err)) = proxy.unplug_all_owned() {
                tracing::warn!("[rc-vdd-win] 经守护服务清空虚拟屏失败：{err}");
            }
        }
    }
    if !local_slots.is_empty() {
        local_driver().remove_displays_and_reset(&local_slots);
    }
    if !all.is_empty() {
        invalidate_status_cache();
    }
}

/// 强制清空本进程全部虚拟屏（含守护槽位）并无条件关闭可能残留的本地驱动句柄（供卸载驱动前清理）。
pub fn force_release_local_driver() {
    let _op_guard = op_lock().lock().unwrap_or_else(|e| e.into_inner());
    let all = registry::take_all();
    let has_daemon_slots = all.iter().any(|r| r.via_daemon);
    let local_slots: Vec<u32> = all
        .iter()
        .filter(|r| !r.via_daemon)
        .map(|r| r.driver_slot)
        .collect();
    if has_daemon_slots {
        if let Some(proxy) = DAEMON_PROXY.get() {
            if let Some(Err(err)) = proxy.unplug_all_owned() {
                tracing::warn!("[rc-vdd-win] 强制释放阶段经守护服务清空虚拟屏失败：{err}");
            }
        }
    }
    local_driver().remove_displays_and_reset(&local_slots);
    invalidate_status_cache();
}

/// 查询当前本进程托管的全部虚拟显示器快照（纯内存微秒级只读，零 I/O）。
pub fn list_managed_displays() -> Vec<VirtualDisplayRecord> {
    registry::snapshot()
}

/// 实时将 `core` 下发给输入注入器的 `(origin_x, origin_y, width, height)` 校正为物理像素尺寸（P0-2）：
/// - 仅当 `(origin_x, origin_y)` 命中本进程持有的在线 2× HiDPI 虚拟屏实时位置且 `(width, height)`
///   与该虚拟屏逻辑尺寸吻合时，返回真实物理像素 `(phys_w, phys_h)`；
/// - 所有物理屏与 1× 虚拟屏均原样透传（返回 `None`）。
pub fn resolve_injector_physical_bounds(
    origin_x: f64,
    origin_y: f64,
    width: u32,
    height: u32,
) -> Option<(u32, u32)> {
    let managed = registry::snapshot();
    if managed.is_empty() {
        return None;
    }
    for rec in managed {
        if let Some((cur_ox, cur_oy, cur_pw, cur_ph, _)) =
            win_display::query_current_mode(&rec.device_name)
        {
            let cur_scale = win_display::query_monitor_scale_pct(cur_ox, cur_oy, cur_pw, cur_ph);
            let cur_main = win_display::is_device_primary(&rec.device_name);
            registry::refresh_geometry_by_device(
                &rec.device_name,
                f64::from(cur_ox),
                f64::from(cur_oy),
                cur_pw & !1,
                cur_ph & !1,
                cur_scale,
                cur_main,
            );
            if let Some(fresh) = registry::get_by_device_name(&rec.device_name) {
                if let Some(phys) =
                    fresh.resolve_physical_bounds_for_logical(origin_x, origin_y, width, height)
                {
                    return Some(phys);
                }
            }
        } else if let Some(phys) =
            rec.resolve_physical_bounds_for_logical(origin_x, origin_y, width, height)
        {
            return Some(phys);
        }
    }
    None
}

/// 检查当前驱动状态是否属于「未安装」以便前端展示一键安装引导。
#[must_use]
pub fn needs_driver_install(snap: &VddStatusSnapshot) -> bool {
    snap.state == VddDriverState::NotInstalled
}
