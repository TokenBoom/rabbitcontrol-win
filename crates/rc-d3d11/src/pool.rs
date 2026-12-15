//! 多卡弱引用 D3D11 设备池与双方向（编码 / 解码）会话级代际锁定。
//!
//! # 锁纪律与防死锁不变量
//!
//! 1. **全叶锁、零嵌套**：`DEVICE_POOL`、`ENCODE_PREF`、`DECODE_PREF`、`ENCODE_PIN`、`DECODE_PIN`
//!    彼此完全独立，任意调用路径同一时刻最多持有其中一把锁，从结构上杜绝循环等待死锁。
//! 2. **零锁内 I/O 与 COM 析构**：绝不在持锁期间调用 `D3D11CreateDevice`、DXGI 枚举、
//!    `GetDeviceRemovedReason` 或释放 `Arc<SharedDevice>`（COM `Release` 一律在解锁后执行）。
//! 3. **弱引用不阻断独显休眠**：`DEVICE_POOL` 仅持有 `Weak<SharedDevice>`；当会话结束或切回核显后，
//!    旧卡引用计数归零自动释放 `ID3D11Device`，笔记本独显立即恢复 D3cold 休眠。
//! 4. **代际防乱序**：`DecodePinSlot` / `EncodePinSlot` 携带单调 `gen` 编号，旧会话延迟 `Drop`
//!    绝不误清已被新会话接管的锁定设备。

#![allow(unsafe_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use crate::probe::{
    list_hardware_adapters, match_adapter_index, probe_adapter_info_by_luid, AdapterSelector,
};
use crate::{AdapterInfo, DeviceKind, SharedDevice};

/// 单调递增的会话锁定代际号（0 保留为无效值）。
static NEXT_PIN_GEN: AtomicU64 = AtomicU64::new(1);

fn next_pin_gen() -> u64 {
    NEXT_PIN_GEN.fetch_add(1, Ordering::Relaxed)
}

/// 显卡偏好更新结果（供上层判断是否需要清能力快照与重探）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuTargetChange {
    /// 持久化选择器是否发生变化。
    pub selector_changed: bool,
    /// 当前解析到的生效目标适配器 LUID（0 = 无硬件卡/回退 WARP）。
    pub resolved_luid: u64,
    /// 上一次解析的目标适配器 LUID（0 = 无）。
    pub previous_luid: u64,
}

impl GpuTargetChange {
    /// 实际生效的目标硬件卡是否发生了切换。
    pub fn effective_gpu_changed(&self) -> bool {
        self.resolved_luid != self.previous_luid
    }
}

/// 单持有者代际锁定槽（控制端主桌面会话使用）。
pub(crate) struct DecodePinSlot<T> {
    inner: Mutex<Option<(u64, T)>>,
}

impl<T: Clone> DecodePinSlot<T> {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    pub(crate) fn current(&self) -> Option<T> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(_, v)| v.clone())
    }

    /// 锁定新的会话设备；返回 `(代际号, 被替换下来的旧值)`（旧值由调用方在锁外释放）。
    pub(crate) fn pin(&self, value: T) -> (u64, Option<T>) {
        let gen = next_pin_gen();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let prev = guard.replace((gen, value)).map(|(_, old)| old);
        (gen, prev)
    }

    /// 仅当当前代际与 `gen` 一致时才清空，返回取出的值由调用方在锁外释放。
    pub(crate) fn unpin(&self, gen: u64) -> Option<T> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|(cur, _)| *cur == gen) {
            guard.take().map(|(_, v)| v)
        } else {
            None
        }
    }
}

/// 引用计数代际锁定槽（被控端主桌面 + 多路窗口采集共享同一编码卡）。
pub(crate) struct EncodePinSlot<T> {
    inner: Mutex<Option<(u64, usize, T)>>,
}

impl<T: Clone> EncodePinSlot<T> {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }

    pub(crate) fn current(&self) -> Option<T> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(_, _, v)| v.clone())
    }

    /// 若当前已有活跃编码会话则直接增加引用计数并返回；否则返回 `None` 交由调用方在锁外创建设备。
    pub(crate) fn try_acquire_existing(&self) -> Option<(u64, T)> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((gen, refs, val)) = guard.as_mut() {
            if *refs > 0 {
                *refs += 1;
                return Some((*gen, val.clone()));
            }
        }
        None
    }

    /// 在锁外创建好候选设备后原子入槽：若并发线程已抢先入槽则复用胜出者，把多余候选返回给调用方在锁外释放。
    pub(crate) fn install_or_join(&self, candidate: T) -> (u64, T, Option<T>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((gen, refs, val)) = guard.as_mut() {
            if *refs > 0 {
                *refs += 1;
                return (*gen, val.clone(), Some(candidate));
            }
        }
        let gen = next_pin_gen();
        let chosen = candidate.clone();
        *guard = Some((gen, 1, candidate));
        (gen, chosen, None)
    }

    /// 归还一次引用；仅当 `gen` 匹配且引用归零时清空槽位，把设备移出锁外释放。
    pub(crate) fn release(&self, gen: u64) -> Option<T> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let should_clear = if let Some((cur_gen, refs, _)) = guard.as_mut() {
            if *cur_gen != gen {
                return None;
            }
            *refs = refs.saturating_sub(1);
            *refs == 0
        } else {
            return None;
        };
        if should_clear {
            guard.take().map(|(_, _, v)| v)
        } else {
            None
        }
    }
}

/// 控制端会话级解码设备锁定守卫（RAII：Drop 时按代际释放，绝不误清后续新会话）。
pub struct DecodeDevicePinGuard {
    gen: u64,
    device: Arc<SharedDevice>,
}

impl DecodeDevicePinGuard {
    /// 被本会话锁定的解码 D3D11 设备。
    pub fn device(&self) -> &Arc<SharedDevice> {
        &self.device
    }
}

impl Drop for DecodeDevicePinGuard {
    fn drop(&mut self) {
        let removed = decode_pin_slot().unpin(self.gen);
        drop(removed);
    }
}

/// 被控端会话级编码设备锁定守卫（RAII：支持主桌面 + 多路窗口并发共享同一编码卡，全归零后释放）。
pub struct EncodeDevicePinGuard {
    gen: u64,
    device: Arc<SharedDevice>,
}

impl EncodeDevicePinGuard {
    /// 被当前活跃被控会话锁定的编码 D3D11 设备。
    pub fn device(&self) -> &Arc<SharedDevice> {
        &self.device
    }
}

impl Drop for EncodeDevicePinGuard {
    fn drop(&mut self) {
        let removed = encode_pin_slot().release(self.gen);
        drop(removed);
    }
}

fn device_pool() -> &'static Mutex<HashMap<u64, Weak<SharedDevice>>> {
    static POOL: OnceLock<Mutex<HashMap<u64, Weak<SharedDevice>>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn encode_pref_lock() -> &'static RwLock<Option<AdapterSelector>> {
    static PREF: OnceLock<RwLock<Option<AdapterSelector>>> = OnceLock::new();
    PREF.get_or_init(|| RwLock::new(None))
}

fn decode_pref_lock() -> &'static RwLock<Option<AdapterSelector>> {
    static PREF: OnceLock<RwLock<Option<AdapterSelector>>> = OnceLock::new();
    PREF.get_or_init(|| RwLock::new(None))
}

fn decode_pin_slot() -> &'static DecodePinSlot<Arc<SharedDevice>> {
    static PIN: OnceLock<DecodePinSlot<Arc<SharedDevice>>> = OnceLock::new();
    PIN.get_or_init(DecodePinSlot::new)
}

fn encode_pin_slot() -> &'static EncodePinSlot<Arc<SharedDevice>> {
    static PIN: OnceLock<EncodePinSlot<Arc<SharedDevice>>> = OnceLock::new();
    PIN.get_or_init(EncodePinSlot::new)
}

/// 解析选择器当前对应的有效适配器 LUID（0 = 无硬件卡）。纯 DXGI 零 UMD 加载。
fn resolve_luid_for_selector(selector: Option<&AdapterSelector>) -> u64 {
    let adapters = list_hardware_adapters();
    let (idx, _) = match_adapter_index(&adapters, selector);
    idx.and_then(|i| adapters.get(i))
        .map_or(0, |adapter| adapter.luid)
}

/// 设置进程级被控端编码显卡偏好（线程安全，新被控会话生效，不影响正在进行中的会话）。
pub fn set_encode_gpu_selector(selector: Option<AdapterSelector>) -> GpuTargetChange {
    let prev = encode_gpu_selector();
    let previous_luid = resolve_luid_for_selector(prev.as_ref());
    let selector_changed = prev != selector;
    {
        let mut guard = encode_pref_lock()
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = selector.clone();
    }
    let resolved_luid = resolve_luid_for_selector(selector.as_ref());
    GpuTargetChange {
        selector_changed,
        resolved_luid,
        previous_luid,
    }
}

/// 设置进程级控制端解码与渲染显卡偏好（线程安全，新控制会话生效，不影响正在进行中的会话）。
pub fn set_decode_gpu_selector(selector: Option<AdapterSelector>) -> GpuTargetChange {
    let prev = decode_gpu_selector();
    let previous_luid = resolve_luid_for_selector(prev.as_ref());
    let selector_changed = prev != selector;
    {
        let mut guard = decode_pref_lock()
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = selector.clone();
    }
    let resolved_luid = resolve_luid_for_selector(selector.as_ref());
    GpuTargetChange {
        selector_changed,
        resolved_luid,
        previous_luid,
    }
}

/// 读取当前进程配置的编码显卡选择器。
pub fn encode_gpu_selector() -> Option<AdapterSelector> {
    encode_pref_lock()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 读取当前进程配置的解码显卡选择器。
pub fn decode_gpu_selector() -> Option<AdapterSelector> {
    decode_pref_lock()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 纯 DXGI 查询当前编码目标显卡的完整 [`AdapterInfo`]（含真实 UMD 驱动版本，不建 D3D11 设备）。
pub fn resolve_encode_adapter_info() -> Option<AdapterInfo> {
    let sel = encode_gpu_selector();
    let luid = resolve_luid_for_selector(sel.as_ref());
    if luid == 0 {
        None
    } else {
        probe_adapter_info_by_luid(luid)
    }
}

/// 纯 DXGI 查询当前解码目标显卡的完整 [`AdapterInfo`]（含真实 UMD 驱动版本，不建 D3D11 设备）。
pub fn resolve_decode_adapter_info() -> Option<AdapterInfo> {
    let sel = decode_gpu_selector();
    let luid = resolve_luid_for_selector(sel.as_ref());
    if luid == 0 {
        None
    } else {
        probe_adapter_info_by_luid(luid)
    }
}

/// 锁定控制端主桌面会话的解码设备，确保会话中途 `codec_swap` 始终与渲染器同卡。
pub fn pin_decode_device(device: Arc<SharedDevice>) -> DecodeDevicePinGuard {
    let (gen, prev) = decode_pin_slot().pin(Arc::clone(&device));
    // 旧设备在锁外释放，避免 COM 析构在锁内触发驱动调用
    drop(prev);
    DecodeDevicePinGuard { gen, device }
}

/// 锁定被控端会话的编码设备（若已有活跃被控采集则复用同一设备，支持主桌面 + 多路窗口共存）。
pub fn pin_encode_device() -> std::result::Result<EncodeDevicePinGuard, String> {
    if let Some((gen, device)) = encode_pin_slot().try_acquire_existing() {
        return Ok(EncodeDevicePinGuard { gen, device });
    }
    let candidate = SharedDevice::for_encode_unpinned()?;
    let (gen, device, redundant) = encode_pin_slot().install_or_join(candidate);
    drop(redundant);
    Ok(EncodeDevicePinGuard { gen, device })
}

/// 校验一个 `SharedDevice` 是否仍然健康（未触发 TDR / DeviceRemoved）。
fn is_device_healthy(dev: &SharedDevice) -> bool {
    if dev.kind() != DeviceKind::Hardware {
        return true;
    }
    unsafe { dev.device().GetDeviceRemovedReason() }.is_ok()
}

/// 从弱引用池中按 LUID 取得存活且健康的 `Arc<SharedDevice>`，未命中或已 TDR 时在锁外重建并入池。
pub(crate) fn get_or_create_for_luid(luid: u64) -> std::result::Result<Arc<SharedDevice>, String> {
    if luid == 0 {
        return SharedDevice::get();
    }
    let cached = {
        let pool = device_pool().lock().unwrap_or_else(|e| e.into_inner());
        pool.get(&luid).and_then(Weak::upgrade)
    };
    if let Some(dev) = cached {
        if is_device_healthy(&dev) {
            return Ok(dev);
        }
        tracing::warn!(
            luid = format_args!("0x{luid:016x}"),
            "[d3d11] 池中设备已触发 DeviceRemoved/TDR，准备剔除并重建"
        );
        {
            let mut pool = device_pool().lock().unwrap_or_else(|e| e.into_inner());
            if pool
                .get(&luid)
                .is_some_and(|w| std::ptr::eq(w.as_ptr(), Arc::as_ptr(&dev)))
            {
                pool.remove(&luid);
            }
        }
        drop(dev);
    }

    // 严格在锁外创建 D3D11 设备
    let created = SharedDevice::create_on_luid(luid)?;
    let winner = {
        let mut pool = device_pool().lock().unwrap_or_else(|e| e.into_inner());
        pool.retain(|_, w| w.strong_count() > 0);
        if let Some(existing) = pool.get(&luid).and_then(Weak::upgrade) {
            existing
        } else {
            pool.insert(luid, Arc::downgrade(&created));
            Arc::clone(&created)
        }
    };
    drop(created);
    Ok(winner)
}

/// 按当前配置的持久化选择器获取目标硬件设备；未选、离线或副卡创建失败时自动安全回落主显示设备。
fn resolve_device_for_selector(
    selector: Option<&AdapterSelector>,
    role: &str,
) -> std::result::Result<Arc<SharedDevice>, String> {
    let Some(sel) = selector else {
        return SharedDevice::get();
    };
    let adapters = list_hardware_adapters();
    let (idx, fell_back) = match_adapter_index(&adapters, Some(sel));
    let Some(target) = idx.and_then(|i| adapters.get(i)) else {
        return SharedDevice::get();
    };
    if fell_back {
        tracing::warn!(
            role,
            wanted = %sel.description,
            fallback = %target.description,
            "[d3d11] 已配置的显卡已离线，本次自动回退到主显示显卡"
        );
        return SharedDevice::get();
    }
    if target.is_primary {
        // 目标正是主显示硬件卡：直接复用主显示设备，确保默认与同卡路径 100% 零额外开销
        if let Ok(primary) = SharedDevice::get() {
            if primary.kind() == DeviceKind::Hardware
                && primary.adapter_info().luid == target.luid
                && is_device_healthy(&primary)
            {
                return Ok(primary);
            }
        }
    }
    match get_or_create_for_luid(target.luid) {
        Ok(dev) => Ok(dev),
        Err(err) => {
            tracing::warn!(
                role,
                target = %target.description,
                luid = format_args!("0x{:016x}", target.luid),
                "[d3d11] 目标显卡创建 D3D11 设备失败，安全回退主显示卡：{err}"
            );
            SharedDevice::get()
        }
    }
}

/// 读取当前解码设备（若控制端主桌面会话已锁定，优先返回锁定设备，防 `codec_swap` 跨卡）。
pub(crate) fn active_decode_device() -> std::result::Result<Arc<SharedDevice>, String> {
    if let Some(pinned) = decode_pin_slot().current() {
        return Ok(pinned);
    }
    unpinned_decode_device()
}

/// 按最新配置取解码设备（忽略已锁定会话，供新会话起点与能力探测使用）。
pub(crate) fn unpinned_decode_device() -> std::result::Result<Arc<SharedDevice>, String> {
    let sel = decode_gpu_selector();
    resolve_device_for_selector(sel.as_ref(), "decode")
}

/// 读取当前编码设备（若被控端会话已锁定，优先返回锁定设备，防中途重建编码器跨卡）。
pub(crate) fn active_encode_device() -> std::result::Result<Arc<SharedDevice>, String> {
    if let Some(pinned) = encode_pin_slot().current() {
        return Ok(pinned);
    }
    unpinned_encode_device()
}

/// 按最新配置取编码设备（忽略已锁定会话，供新被控会话起点与能力探测使用）。
pub(crate) fn unpinned_encode_device() -> std::result::Result<Arc<SharedDevice>, String> {
    let sel = encode_gpu_selector();
    resolve_device_for_selector(sel.as_ref(), "encode")
}

#[cfg(test)]
#[path = "pool_tests.rs"]
mod tests;
