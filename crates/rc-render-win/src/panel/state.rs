//! 逐链共享表面状态、弱引用注册表、`buffer_epoch`/`bound_epoch` 重绑协调与唯一后台缓冲持有者移交。
//!
//! # 并发与锁序不变量
//!
//! 1. **表锁与表面状态锁绝不嵌套**：全局弱引用表（`SURFACE_REGISTRY`）仅做注册、查找、按代注销，
//!    不在持表锁时锁定 [`PanelSurfaceState`] 内部锁。
//! 2. **锁内零 I/O / 零平台调用**：[`PanelSurfaceState`] 内部互斥锁仅读写小型 `Copy` 快照，
//!    任何 DXGI、D3D11、XAML 或消息投递均在锁外执行。
//! 3. **缓冲代次与重绑代次分离**：每次实际 `ResizeBuffers` 成功立刻推进 `buffer_epoch` 并清空
//!    `applied_matrix`；仅当同表面且同版本的 UI `SetSwapChain` 成功回执到达时才推进 `bound_epoch`，
//!    旧回执（含失败旧回执）与当前在途重绑互不踩踏。

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use super::geometry::{InverseScaleMatrix, PanelGeometry, MAX_SURFACE_DIM};
use crate::{RenderControl, SurfaceTarget};

/// 呈现目标类别（用于区分 XAML 组合面板与独立全屏 HWND）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderTargetKind {
    /// XAML `SwapChainPanel` 组合交换链。
    Panel,
    /// 独立顶层 Win32 全屏 HWND 交换链（禁止调用矩阵 API）。
    Hwnd,
}

/// UI 发布的最新期望面板几何快照（由渲染器按表面重新读取，不依赖排队中的旧宽高）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DesiredPanelConfig {
    /// 所属会话窗口代次。
    pub window_gen: u64,
    /// 当前目标代次（每次切换 Panel ↔ HWND 递增）。
    pub target_gen: u64,
    /// 本代递增几何版本号。
    pub version: u64,
    /// 目标物理像素尺寸、比例与逆缩放矩阵。
    pub geometry: PanelGeometry,
}

/// 渲染端成功绑定并实际 `Present` 成功后确认的画面快照（输入换算唯一权威基准）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CommittedPanelSnapshot {
    /// 所属面板表面代次。
    pub surface_gen: u64,
    /// 所属会话窗口代次。
    pub window_gen: u64,
    /// 所属目标代次。
    pub target_gen: u64,
    /// 已呈现生效的几何版本。
    pub version: u64,
    /// 执行呈现的渲染器实例编号。
    pub renderer_id: u64,
    /// 当前呈现目标类别。
    pub target_kind: RenderTargetKind,
    /// 当前视频流代次（切屏/分辨率变更时递增）。
    pub stream_gen: u64,
    /// 实际呈现时的交换链物理尺寸。
    pub physical_size: (u32, u32),
    /// 实际呈现时的横向合成比例。
    pub scale_x: f32,
    /// 实际呈现时的纵向合成比例。
    pub scale_y: f32,
    /// 实际绘制的有效视频尺寸（非零）。
    pub video_size: (u32, u32),
    /// 对应面板缓冲代次（仅 Panel 目标用于核对 `bound_epoch == buffer_epoch`）。
    pub buffer_epoch: u64,
}

impl CommittedPanelSnapshot {
    /// 将已提交快照还原为 [`PanelGeometry`]（若尺寸或比例非法返回 `None`）。
    pub fn panel_geometry(&self) -> Option<PanelGeometry> {
        if self.physical_size.0 == 0
            || self.physical_size.1 == 0
            || self.physical_size.0 > MAX_SURFACE_DIM
            || self.physical_size.1 > MAX_SURFACE_DIM
            || !self.scale_x.is_normal()
            || !self.scale_y.is_normal()
            || self.scale_x <= 0.0
            || self.scale_y <= 0.0
        {
            return None;
        }
        let inv_x = (1.0 / f64::from(self.scale_x)) as f32;
        let inv_y = (1.0 / f64::from(self.scale_y)) as f32;
        if !inv_x.is_normal() || !inv_y.is_normal() || inv_x <= 0.0 || inv_y <= 0.0 {
            return None;
        }
        Some(PanelGeometry {
            physical_size: self.physical_size,
            scale_x: self.scale_x,
            scale_y: self.scale_y,
            matrix: InverseScaleMatrix {
                m11: inv_x,
                m22: inv_y,
            },
        })
    }
}

/// UI `ISwapChainPanelNative::SetSwapChain` 重绑状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebindPhase {
    /// 当前 `bound_epoch == buffer_epoch`，无待重绑。
    Idle,
    /// `ResizeBuffers` 推进了 `buffer_epoch`，待 UI 线程发起重绑。
    Pending,
    /// UI 线程正在对 `epoch` 执行 `SetSwapChain`，渲染端不得并发 `ResizeBuffers`。
    InFlight {
        /// 正在重绑的缓冲代次。
        epoch: u64,
    },
}

/// 渲染表面调整与恢复的具体失败阶段（便于精确定位并仅重试未完成阶段）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryStage {
    /// 无未完成恢复任务。
    None,
    /// `IDXGISwapChain::ResizeBuffers` 阶段失败。
    ResizeBuffers,
    /// `CreateRenderTargetView` 阶段失败。
    CreateRtv,
    /// `IDXGISwapChain2::SetMatrixTransform` 阶段失败。
    SetMatrix,
    /// UI 线程 `ISwapChainPanelNative::SetSwapChain` 重绑失败。
    UiRebind,
    /// `Present` 呈现失败。
    Present,
    /// 设备移除或重置（不可原地重试，需提示重连）。
    DeviceLost,
    /// 受管表面未在注册表中找到（不可静默回退）。
    RegistrationMissing,
}

/// 最近一次表面操作失败记录。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceFailure {
    /// 失败阶段。
    pub stage: RecoveryStage,
    /// 底层 HRESULT（无底层错误码时为 0）。
    pub hresult: i32,
    /// 是否属于不可恢复的致命设备故障（如 `DXGI_ERROR_DEVICE_REMOVED` / `RESET`）。
    pub fatal: bool,
}

#[derive(Debug)]
struct PanelStateInner {
    desired: Option<DesiredPanelConfig>,
    committed: Option<CommittedPanelSnapshot>,
    actual_buffer_size: (u32, u32),
    applied_matrix: Option<InverseScaleMatrix>,
    buffer_epoch: u64,
    bound_epoch: u64,
    rebind_phase: RebindPhase,
    /// 渲染端是否正在执行 `ResizeBuffers`（与 `RebindPhase::InFlight` 互斥，杜绝 TOCTOU 并发 `SetSwapChain`）。
    resizing: bool,
    failure: Option<SurfaceFailure>,
    next_holder_id: u64,
    active_holder: Option<u64>,
    pending_successor: Option<u64>,
    released_hwnd_gens: Vec<u64>,
}

struct UiWakerSlot(Mutex<Option<Arc<dyn Fn() + Send + Sync>>>);

impl std::fmt::Debug for UiWakerSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UiWakerSlot(..)")
    }
}

struct SharedDeviceSlot(Option<Arc<rc_d3d11::SharedDevice>>);

impl std::fmt::Debug for SharedDeviceSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(dev) => write!(f, "SharedDevice(0x{:016x})", dev.adapter_info().luid),
            None => f.write_str("None"),
        }
    }
}

/// 每条 XAML 组合交换链独占的跨线程共享状态（UI 与渲染器共用，彻底隔离单应用镜像与离屏诊断）。
#[derive(Debug)]
pub struct PanelSurfaceState {
    surface_gen: u64,
    chain_raw: usize,
    shared_device: SharedDeviceSlot,
    control: Arc<RenderControl>,
    waker: UiWakerSlot,
    pending_wake: AtomicBool,
    inner: Mutex<PanelStateInner>,
}

static NEXT_SURFACE_GEN: AtomicU64 = AtomicU64::new(1);

impl PanelSurfaceState {
    /// 创建并初始化一条已绑定到 `SwapChainPanel` 的共享表面状态（初次绑定成功时 `buffer_epoch == bound_epoch == 1`）。
    pub fn new(
        chain_raw: usize,
        initial_size: (u32, u32),
        initial_matrix: Option<InverseScaleMatrix>,
    ) -> Arc<Self> {
        Self::new_inner(chain_raw, initial_size, initial_matrix, None)
    }

    /// 创建并初始化一条绑定到指定解码/渲染 `SharedDevice` 的共享表面状态（生产路径专用，彻底消除建连期选卡 TOCTOU）。
    pub fn new_with_device(
        chain_raw: usize,
        initial_size: (u32, u32),
        initial_matrix: Option<InverseScaleMatrix>,
        shared_device: Arc<rc_d3d11::SharedDevice>,
    ) -> Arc<Self> {
        Self::new_inner(chain_raw, initial_size, initial_matrix, Some(shared_device))
    }

    fn new_inner(
        chain_raw: usize,
        initial_size: (u32, u32),
        initial_matrix: Option<InverseScaleMatrix>,
        shared_device: Option<Arc<rc_d3d11::SharedDevice>>,
    ) -> Arc<Self> {
        let surface_gen = NEXT_SURFACE_GEN.fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            surface_gen,
            chain_raw,
            shared_device: SharedDeviceSlot(shared_device),
            control: Arc::new(RenderControl::default()),
            waker: UiWakerSlot(Mutex::new(None)),
            pending_wake: AtomicBool::new(false),
            inner: Mutex::new(PanelStateInner {
                desired: None,
                committed: None,
                actual_buffer_size: initial_size,
                applied_matrix: initial_matrix,
                buffer_epoch: 1,
                bound_epoch: 1,
                rebind_phase: RebindPhase::Idle,
                resizing: false,
                failure: None,
                next_holder_id: 0,
                active_holder: None,
                pending_successor: None,
                released_hwnd_gens: Vec::new(),
            }),
        })
    }

    /// 返回创建该交换链时绑定的 `SharedDevice`（零锁只读，供 `from_registered_panel` 严格复用同卡设备）。
    pub fn shared_device(&self) -> Option<Arc<rc_d3d11::SharedDevice>> {
        self.shared_device.0.as_ref().map(Arc::clone)
    }

    /// 注册/清除 UI 线程无锁唤醒回调（渲染端在锁外通知重绑、HWND 释放与首帧提交）。
    pub fn set_ui_waker(&self, waker: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.waker.0.lock().unwrap_or_else(|e| e.into_inner()) = waker;
    }

    /// 锁外触发 UI 唤醒回调（先复制 `Arc` 并释放槽锁，绝不持锁发消息）。
    pub fn wake_ui(&self) {
        let cb = self
            .waker
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            cb();
        }
    }

    /// 若此前有延迟登记的 UI 唤醒需求，则原子取走并在所有外部锁之外触发一次唤醒。
    pub fn flush_ui_wake(&self) {
        if self.pending_wake.swap(false, Ordering::AcqRel) {
            self.wake_ui();
        }
    }

    /// 投递本表面的目标切换请求；若覆盖了尚未被渲染端接管的旧 `Hwnd` 请求，立即补发其释放确认（§5.4）。
    pub fn request_retarget(&self, target: SurfaceTarget) {
        if let Some(SurfaceTarget::Hwnd { target_gen, .. }) = self.control.request_retarget(target)
        {
            self.mark_hwnd_released(target_gen);
        }
    }

    /// 清空本表面尚未消费的目标切换请求；若清掉了未接管的 `Hwnd` 请求，立即补发其释放确认（§5.4）。
    pub fn clear_pending_retarget(&self) {
        if let Some(SurfaceTarget::Hwnd { target_gen, .. }) = self.control.clear_pending_retarget()
        {
            self.mark_hwnd_released(target_gen);
        }
    }

    /// 本表面的全局唯一单调代次。
    pub fn surface_gen(&self) -> u64 {
        self.surface_gen
    }

    /// 本表面对应的交换链裸指针键值（仅作身份匹配，绝不经此解引用）。
    pub fn chain_raw(&self) -> usize {
        self.chain_raw
    }

    /// 本表面绑定的独立渲染控制句柄（目标切换与 HUD 仅归当前桌面会话所有）。
    pub fn control(&self) -> &Arc<RenderControl> {
        &self.control
    }

    /// UI 发布最新期望几何快照（按 `(window_gen, target_gen, version)` 单调防御乱序旧快照覆盖）。
    pub fn publish_desired(&self, desired: DesiredPanelConfig) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cur) = inner.desired {
            let new_key = (desired.window_gen, desired.target_gen, desired.version);
            let cur_key = (cur.window_gen, cur.target_gen, cur.version);
            if new_key < cur_key {
                return false;
            }
        }
        inner.desired = Some(desired);
        true
    }

    /// 读取当前最新期望几何快照。
    pub fn desired(&self) -> Option<DesiredPanelConfig> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).desired
    }

    /// 读取最后一次成功绑定且实际 `Present` 成功的快照。
    pub fn committed(&self) -> Option<CommittedPanelSnapshot> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .committed
    }

    /// 读取当前后台缓冲实际尺寸。
    pub fn actual_buffer_size(&self) -> (u32, u32) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .actual_buffer_size
    }

    /// 读取上次成功设置到交换链的逆矩阵。
    pub fn applied_matrix(&self) -> Option<InverseScaleMatrix> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .applied_matrix
    }

    /// 记录交换链逆矩阵设置结果（`Some` 表示已生效，`None` 表示失效待重试）。
    pub fn set_applied_matrix(&self, matrix: Option<InverseScaleMatrix>) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .applied_matrix = matrix;
    }

    /// 仅更新状态并标记待唤醒（供持有 `SharedDevice::lock_render()` 的渲染端使用，释锁后调 [`Self::flush_ui_wake`]）。
    pub(crate) fn record_buffer_resized_deferred(&self, actual_size: (u32, u32)) -> u64 {
        let epoch = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.actual_buffer_size = actual_size;
            inner.applied_matrix = None;
            inner.buffer_epoch = inner.buffer_epoch.wrapping_add(1).max(1);
            inner.rebind_phase = RebindPhase::Pending;
            inner.buffer_epoch
        };
        self.pending_wake.store(true, Ordering::Release);
        epoch
    }

    /// 实际 `ResizeBuffers` 成功后立刻调用：推进 `buffer_epoch`、作废已应用的矩阵缓存并标为待重绑
    /// （即使后续建 RTV 或设矩阵失败也保留差额，并强制重设逆矩阵）。锁释放后立即唤醒 UI。
    pub fn record_buffer_resized(&self, actual_size: (u32, u32)) -> u64 {
        let epoch = self.record_buffer_resized_deferred(actual_size);
        self.flush_ui_wake();
        epoch
    }

    /// 查询当前实际缓冲代次与 UI 已确认绑定代次 `(buffer_epoch, bound_epoch)`。
    pub fn rebind_epochs(&self) -> (u64, u64) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (inner.buffer_epoch, inner.bound_epoch)
    }

    /// 是否仍存在未闭环的重绑差额（`buffer_epoch != bound_epoch`）。
    pub fn needs_rebind(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.buffer_epoch != inner.bound_epoch
    }

    /// 读取当前重绑状态。
    pub fn rebind_phase(&self) -> RebindPhase {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rebind_phase
    }

    /// UI 是否正在执行 `SetSwapChain`（为真时渲染端不得并发执行 `ResizeBuffers`）。
    pub fn is_rebind_in_flight(&self) -> bool {
        matches!(self.rebind_phase(), RebindPhase::InFlight { .. })
    }

    /// 原子申请执行 `ResizeBuffers` 互斥权：若 UI 正在 `SetSwapChain` 或已有调整在途则拒绝（B2）。
    pub(crate) fn try_begin_buffer_resize(&self) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.resizing || matches!(inner.rebind_phase, RebindPhase::InFlight { .. }) {
            return false;
        }
        inner.resizing = true;
        true
    }

    /// 结束 `ResizeBuffers` 互斥权；若仍存在待重绑差额则登记延迟唤醒，让因互斥退让的 UI 立即重试重绑。
    pub(crate) fn finish_buffer_resize_deferred(&self) {
        let needs_wake = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.resizing = false;
            inner.buffer_epoch != inner.bound_epoch
        };
        if needs_wake {
            self.pending_wake.store(true, Ordering::Release);
        }
    }

    /// UI 线程领取待重绑的缓冲代次：从 `Pending`/`Idle` 短转换到 `InFlight { epoch }`。
    /// 若差额已消除、渲染端正在 `ResizeBuffers`、或同一代次已在重绑中，返回 `None`。
    pub fn begin_ui_rebind(&self) -> Option<u64> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.resizing {
            return None;
        }
        if inner.buffer_epoch == inner.bound_epoch {
            inner.rebind_phase = RebindPhase::Idle;
            return None;
        }
        let target_epoch = inner.buffer_epoch;
        if matches!(inner.rebind_phase, RebindPhase::InFlight { epoch } if epoch == target_epoch) {
            return None;
        }
        inner.rebind_phase = RebindPhase::InFlight {
            epoch: target_epoch,
        };
        Some(target_epoch)
    }

    /// UI 线程完成 `SetSwapChain` 后回执：仅同表面且匹配当前 `buffer_epoch` 的成功回执才推进 `bound_epoch`。
    /// 旧代次的迟到失败回执绝不能清掉当前正在执行中的 `InFlight { epoch != ack_epoch }` 互斥保护。
    pub fn complete_ui_rebind(&self, surface_gen: u64, ack_epoch: u64, ok: bool) -> bool {
        if surface_gen != self.surface_gen {
            return false;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if ok && ack_epoch == inner.buffer_epoch {
            inner.bound_epoch = ack_epoch;
            inner.rebind_phase = RebindPhase::Idle;
            if inner
                .failure
                .is_some_and(|f| f.stage == RecoveryStage::UiRebind)
            {
                inner.failure = None;
            }
            return true;
        }
        if inner.buffer_epoch != inner.bound_epoch {
            // 若当前正在对更新的 epoch 执行 SetSwapChain，旧代次失败回执不得破坏其 InFlight 互斥
            if !matches!(inner.rebind_phase, RebindPhase::InFlight { epoch } if epoch != ack_epoch)
            {
                inner.rebind_phase = RebindPhase::Pending;
            }
        } else {
            inner.rebind_phase = RebindPhase::Idle;
        }
        inner.buffer_epoch == inner.bound_epoch
    }

    /// 仅限 UI 线程（确认当前没有 `SetSwapChain` 正在执行时，如切回面板、重领养或回执丢失恢复）
    /// 将滞留的在途重绑复位为 `Pending`，以重新驱动 `buffer_epoch != bound_epoch` 差额（R03）。
    pub fn redrive_pending_rebind(&self) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.buffer_epoch != inner.bound_epoch {
            inner.rebind_phase = RebindPhase::Pending;
            true
        } else {
            inner.rebind_phase = RebindPhase::Idle;
            false
        }
    }

    /// 仅记录提交快照并标记待唤醒（供持有 `SharedDevice::lock_render()` 的渲染端使用，释锁后调 [`Self::flush_ui_wake`]）。
    pub(crate) fn record_committed_deferred(&self, snapshot: CommittedPanelSnapshot) -> bool {
        if snapshot.surface_gen != self.surface_gen
            || snapshot.video_size.0 == 0
            || snapshot.video_size.1 == 0
            || snapshot.physical_size.0 == 0
            || snapshot.physical_size.1 == 0
            || snapshot.physical_size.0 > MAX_SURFACE_DIM
            || snapshot.physical_size.1 > MAX_SURFACE_DIM
        {
            return false;
        }
        if snapshot.target_kind == RenderTargetKind::Panel && snapshot.panel_geometry().is_none() {
            return false;
        }
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.failure.is_some_and(|f| f.fatal) {
                return false;
            }
            if snapshot.target_kind == RenderTargetKind::Panel
                && (inner.buffer_epoch != inner.bound_epoch
                    || snapshot.buffer_epoch != inner.buffer_epoch)
            {
                return false;
            }
            if let Some(prev) = inner.committed {
                // 包含 renderer_id：同链重建新渲染器（R05）stream_gen 重置为 1/2 时不被旧实例高 stream_gen 永久拒收（B3）
                let new_key = (
                    snapshot.window_gen,
                    snapshot.target_gen,
                    snapshot.version,
                    snapshot.renderer_id,
                    snapshot.stream_gen,
                );
                let prev_key = (
                    prev.window_gen,
                    prev.target_gen,
                    prev.version,
                    prev.renderer_id,
                    prev.stream_gen,
                );
                if new_key < prev_key {
                    return false;
                }
            }
            inner.committed = Some(snapshot);
            if inner.failure.is_some_and(|f| !f.fatal) {
                inner.failure = None;
            }
        }
        self.pending_wake.store(true, Ordering::Release);
        true
    }

    /// 记录一次实际 `Present` 成功的快照。
    ///
    /// 面板目标必须校验尺寸/比例合法且 `bound_epoch == buffer_epoch == snapshot.buffer_epoch`；
    /// 拒绝旧 `(window_gen, target_gen, version, stream_gen)` 倒灌，且绝不清除致命设备故障。
    pub fn record_committed(&self, snapshot: CommittedPanelSnapshot) -> bool {
        let ok = self.record_committed_deferred(snapshot);
        if ok {
            self.flush_ui_wake();
        }
        ok
    }

    /// 记录最近一次表面恢复/渲染失败状态。
    pub fn record_failure(&self, failure: SurfaceFailure) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).failure = Some(failure);
    }

    /// 读取最近一次失败状态。
    pub fn failure(&self) -> Option<SurfaceFailure> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).failure
    }

    /// 清除可恢复失败标记（致命设备故障需由新表面替代）。
    pub fn clear_recoverable_failure(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.failure.is_some_and(|f| !f.fatal) {
            inner.failure = None;
        }
    }

    /// 渲染器实例申请成为本交换链唯一的后台缓冲资源持有者（R05）。
    ///
    /// 返回 `(holder_id, acquired_immediately)`：
    /// - `true`：当前无旧持有者，立即获得持有权，可创建 RTV；
    /// - `false`：旧持有者尚未释放 RTV，已登记为最新 `pending_successor`（覆盖任何中间候选），
    ///   工厂可直接返回而不阻塞 core。
    pub fn claim_holder(&self) -> (u64, bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.next_holder_id = inner.next_holder_id.wrapping_add(1).max(1);
        let id = inner.next_holder_id;
        if inner.active_holder.is_none() {
            inner.active_holder = Some(id);
            (id, true)
        } else {
            inner.pending_successor = Some(id);
            (id, false)
        }
    }

    /// 查询 `holder_id` 当前是否为唯一活跃后台缓冲持有者。
    pub fn is_active_holder(&self, holder_id: u64) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_holder
            == Some(holder_id)
    }

    /// 查询 `holder_id` 是否已被更新实例接替（涵盖原持有者待让位、被覆盖的中间候选及已释放旧实例）。
    pub fn is_superseded(&self, holder_id: u64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let is_sole_active =
            inner.active_holder == Some(holder_id) && inner.pending_successor.is_none();
        let is_latest_pending = inner.pending_successor == Some(holder_id);
        !(is_sole_active || is_latest_pending)
    }

    /// 持有者或候选者在释放完自身 RTV/等待句柄/上下文绑定后归还身份（R05）。
    ///
    /// - 仅当 `holder_id == active_holder` 时才会把持有权移交给 `pending_successor`；
    /// - 中间候选者析构时只清理自身，绝不误当作原持有者释放。
    pub fn release_holder(&self, holder_id: u64) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.active_holder == Some(holder_id) {
            inner.active_holder = inner.pending_successor.take();
            true
        } else if inner.pending_successor == Some(holder_id) {
            inner.pending_successor = None;
            false
        } else {
            false
        }
    }

    /// 查询当前是否仍有活跃或排队中的后台缓冲持有者。
    pub fn has_any_holder(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.active_holder.is_some() || inner.pending_successor.is_some()
    }

    /// 仅登记 HWND 已释放代次并标记待唤醒（供持有 `SharedDevice::lock_render()` 的渲染端使用，释锁后调 [`Self::flush_ui_wake`]）。
    pub(crate) fn mark_hwnd_released_deferred(&self, target_gen: u64) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !inner.released_hwnd_gens.contains(&target_gen) {
                if inner.released_hwnd_gens.len() >= 16 {
                    inner.released_hwnd_gens.remove(0);
                }
                inner.released_hwnd_gens.push(target_gen);
            }
        }
        self.pending_wake.store(true, Ordering::Release);
    }

    /// 渲染端释放某个沉浸全屏 HWND 目标的最后一个交换链引用后登记已释放代次并唤醒 UI（§5.4）。
    pub fn mark_hwnd_released(&self, target_gen: u64) {
        self.mark_hwnd_released_deferred(target_gen);
        self.flush_ui_wake();
    }

    /// 查询某代独立全屏 HWND 是否已收到渲染端释放确认。
    pub fn is_hwnd_released(&self, target_gen: u64) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .released_hwnd_gens
            .contains(&target_gen)
    }
}

struct RegistryEntry {
    chain_raw: usize,
    surface_gen: u64,
    state: Weak<PanelSurfaceState>,
}

static SURFACE_REGISTRY: OnceLock<Mutex<Vec<RegistryEntry>>> = OnceLock::new();

fn registry() -> &'static Mutex<Vec<RegistryEntry>> {
    SURFACE_REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

/// 将新创建的受管面板表面登记进弱引用表（键仅作地址匹配，绝不解引用；忽略 0 指针）。
pub fn register_panel_surface(state: &Arc<PanelSurfaceState>) {
    let chain_raw = state.chain_raw();
    if chain_raw == 0 {
        return;
    }
    let surface_gen = state.surface_gen();
    let mut table = registry().lock().unwrap_or_else(|e| e.into_inner());
    table.retain(|e| e.state.strong_count() > 0 && e.chain_raw != chain_raw);
    table.push(RegistryEntry {
        chain_raw,
        surface_gen,
        state: Arc::downgrade(state),
    });
}

/// 按交换链裸指针键值查找当前存活的受管表面状态。
pub fn lookup_panel_surface(chain_raw: usize) -> Option<Arc<PanelSurfaceState>> {
    if chain_raw == 0 {
        return None;
    }
    let table = registry().lock().unwrap_or_else(|e| e.into_inner());
    table
        .iter()
        .find(|e| e.chain_raw == chain_raw)
        .and_then(|e| e.state.upgrade())
}

static REGISTRATION_MISSING_CHAIN: AtomicUsize = AtomicUsize::new(0);

/// 记录受管桌面面板查表失败事件，供 UI 及时获知初始化失败而不被 fake 回退掩盖（§5.1 / §5.3）。
pub fn record_registration_missing(chain_raw: usize) {
    let val = if chain_raw == 0 {
        usize::MAX
    } else {
        chain_raw
    };
    REGISTRATION_MISSING_CHAIN.store(val, Ordering::Release);
}

/// 取出并清除最近一次受管面板查表失败记录。
pub fn take_registration_missing() -> Option<usize> {
    let val = REGISTRATION_MISSING_CHAIN.swap(0, Ordering::AcqRel);
    (val != 0).then_some(val)
}

/// 按 `(chain_raw, surface_gen)` 精确注销表面条目：旧守卫析构绝不能删除地址复用后的新条目。
pub fn unregister_panel_surface(chain_raw: usize, surface_gen: u64) {
    let mut table = registry().lock().unwrap_or_else(|e| e.into_inner());
    table.retain(|e| {
        e.state.strong_count() > 0 && !(e.chain_raw == chain_raw && e.surface_gen == surface_gen)
    });
}
