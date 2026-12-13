//! 受管 XAML 面板的尺寸调整、逆矩阵应用、持有者移交、呈现确认与故障恢复驱动（S4）。
//!
//! 拆分为两个子模块：
//! - 本模块（`mod`）：纯状态机 [`sync_panel_target`]、[`SwapchainOps`] 抽象与故障分类；
//! - `runtime`：[`ManagedPanelRuntime`] 与 `RendererWin` D3D11/DXGI 集成接线。

#![allow(unsafe_code)]

mod runtime;

pub(crate) use runtime::ManagedPanelRuntime;

use windows::core::Interface;
use windows::Win32::Graphics::Dxgi::{
    IDXGISwapChain1, IDXGISwapChain2, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_MATRIX_3X2_F,
};

use crate::panel::{
    CommittedPanelSnapshot, DesiredPanelConfig, InverseScaleMatrix, PanelSurfaceState,
    RecoveryStage, RenderTargetKind, SurfaceFailure,
};

/// 内部绘制提交结果：显式区分已呈现、等待句柄超时未画、以及失败（保持外部 `Renderer` 签名不变，§5.2.4）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompositeOutcome {
    /// 后台缓冲已实际提交 `Present` 并返回成功。
    Presented,
    /// 等待帧延迟句柄超时，本拍未绘制也未提交。
    WaitTimeout,
    /// 目标缺失或 `Present` 返回错误 HRESULT。
    Failed(i32),
}

/// 受管面板持有者状态（B5：区分活跃、排队上位与已停用，防旧实例迟到帧重填缓存）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HolderStatus {
    Active,
    PendingSuccessor,
    Superseded,
}

/// 受管面板单轮同步结果（携带 `Present` 前已生效的 `desired`/`buf_epoch`，防并发提交嵌合快照 B1）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum PanelSyncStatus {
    Ready {
        desired: Option<DesiredPanelConfig>,
        buf_epoch: u64,
    },
    RedrawnAndCommitted,
    WaitingForRebind,
    WaitTimeout,
}

struct BufferResizeGuard<'a>(&'a PanelSurfaceState);

impl Drop for BufferResizeGuard<'_> {
    fn drop(&mut self) {
        self.0.finish_buffer_resize_deferred();
    }
}

/// 判定 HRESULT 是否属于不可原地恢复的 DXGI 设备丢失/重置错误。
pub(crate) fn is_fatal_dxgi_hresult(hr: i32) -> bool {
    hr == DXGI_ERROR_DEVICE_REMOVED.0 || hr == DXGI_ERROR_DEVICE_RESET.0
}

/// 为 XAML 组合交换链应用逆缩放矩阵（仅允许对 `Panel` 目标调用，禁止用于 `Hwnd`）。
pub(crate) fn apply_swapchain_matrix(
    chain: &IDXGISwapChain1,
    matrix: InverseScaleMatrix,
) -> std::result::Result<(), i32> {
    let sc2: IDXGISwapChain2 = chain.cast().map_err(|e| e.code().0)?;
    let dxgi_matrix = DXGI_MATRIX_3X2_F {
        _11: matrix.m11,
        _12: 0.0,
        _21: 0.0,
        _22: matrix.m22,
        _31: 0.0,
        _32: 0.0,
    };
    unsafe { sc2.SetMatrixTransform(&dxgi_matrix) }.map_err(|e| e.code().0)
}

/// 面向 G10 故障注入测试的最小交换链操作抽象（生产路径零堆分配栈上适配，测试路径可精确注入各阶段错误）。
pub(crate) trait SwapchainOps {
    /// 释放后台缓冲绑定与 RTV 后调用 `ResizeBuffers`，成功返回查询到的真实物理尺寸。
    fn resize_buffers(&mut self, width: u32, height: u32) -> std::result::Result<(u32, u32), i32>;
    /// 查询交换链当前实际物理像素尺寸。
    fn query_actual_size(&self) -> (u32, u32);
    /// 将渲染器缓存尺寸同步为交换链真实尺寸（用于 `ResizeBuffers` 失败后的现实校准）。
    fn sync_cached_size(&mut self, actual: (u32, u32));
    /// 当前是否持有有效后台缓冲 RTV。
    fn has_rtv(&self) -> bool;
    /// 为当前后台缓冲创建 RTV。
    fn create_rtv(&mut self) -> std::result::Result<(), i32>;
    /// `Present` 非致命失败后重建 RTV（不销毁 `last_frame`）。
    fn recover_rtv_after_present_failure(&mut self) -> std::result::Result<(), i32>;
    /// 调用 `IDXGISwapChain2::SetMatrixTransform` 应用逆缩放矩阵。
    fn set_matrix(&mut self, matrix: InverseScaleMatrix) -> std::result::Result<(), i32>;
    /// 是否有可复用的最新有效视频帧。
    fn has_last_frame(&self) -> bool;
    /// 当前有效视频流尺寸。
    fn video_size(&self) -> (u32, u32);
    /// 恢复本渲染器 GPU 状态后用最新保留帧重画并显式清理黑边（`clear = true`）。
    fn redraw_last_frame_clear(&mut self) -> CompositeOutcome;
}

/// 受管面板的核心同步状态机（可在无真实 GPU 时由外置替身全覆盖 G10 所有失败注入点）。
pub(crate) fn sync_panel_target(
    state: &PanelSurfaceState,
    renderer_id: u64,
    stream_gen: u64,
    allow_redraw: bool,
    ops: &mut dyn SwapchainOps,
) -> std::result::Result<PanelSyncStatus, SurfaceFailure> {
    if let Some(fail) = state.failure().filter(|f| f.fatal) {
        return Err(fail);
    }
    let desired = state.desired();
    let mut actual_size = ops.query_actual_size();
    let (target_size, target_matrix) = match desired {
        Some(d) => (d.geometry.physical_size, Some(d.geometry.matrix)),
        None => (actual_size, None),
    };

    // 1. 仅在实际物理像素尺寸变更时调用 ResizeBuffers；原子获取 resizing 互斥权杜绝与 SetSwapChain TOCTOU（B2）
    if target_size.0 > 0 && target_size.1 > 0 && actual_size != target_size {
        if !state.try_begin_buffer_resize() {
            return Ok(PanelSyncStatus::WaitingForRebind);
        }
        let _resize_guard = BufferResizeGuard(state);
        match ops.resize_buffers(target_size.0, target_size.1) {
            Ok(real_size) => {
                actual_size = real_size;
                ops.sync_cached_size(real_size);
                state.record_buffer_resized_deferred(real_size);
            }
            Err(hr) => {
                let fatal = is_fatal_dxgi_hresult(hr);
                let real_size = ops.query_actual_size();
                ops.sync_cached_size(real_size);
                let fail = SurfaceFailure {
                    stage: if fatal {
                        RecoveryStage::DeviceLost
                    } else {
                        RecoveryStage::ResizeBuffers
                    },
                    hresult: hr,
                    fatal,
                };
                state.record_failure(fail);
                if !fatal {
                    let _ = ops.create_rtv();
                }
                return Err(fail);
            }
        }
    }

    // 2. 补建缺失的 RTV（如上次 ResizeBuffers 成功但建 RTV 失败，本轮仅重试该阶段）
    if !ops.has_rtv() {
        if let Err(hr) = ops.create_rtv() {
            let fatal = is_fatal_dxgi_hresult(hr);
            let fail = SurfaceFailure {
                stage: if fatal {
                    RecoveryStage::DeviceLost
                } else {
                    RecoveryStage::CreateRtv
                },
                hresult: hr,
                fatal,
            };
            state.record_failure(fail);
            return Err(fail);
        }
    }

    // 3. 应用逆缩放矩阵（仅当矩阵缺失或与期望不同；同物理尺寸仅比例变化跳过 ResizeBuffers）
    if let Some(want_m) = target_matrix {
        let already_applied = state.applied_matrix().is_some_and(|m| m.bits_eq(want_m));
        if !already_applied {
            if let Err(hr) = ops.set_matrix(want_m) {
                state.set_applied_matrix(None);
                let fatal = is_fatal_dxgi_hresult(hr);
                let fail = SurfaceFailure {
                    stage: if fatal {
                        RecoveryStage::DeviceLost
                    } else {
                        RecoveryStage::SetMatrix
                    },
                    hresult: hr,
                    fatal,
                };
                state.record_failure(fail);
                return Err(fail);
            }
            state.set_applied_matrix(Some(want_m));
        }
    }

    // 4. 若仍存在未闭环的 UI SetSwapChain 重绑差额（含仅比例变化前遗留差额），先等 UI 对齐
    if state.needs_rebind() {
        return Ok(PanelSyncStatus::WaitingForRebind);
    }

    // 5. 静态重画与提交确认（仅当存在可复用帧、版本未提交且允许重画时执行，避免稳态冗余重画）
    let (buf_epoch, _) = state.rebind_epochs();
    let Some(d) = desired else {
        state.clear_recoverable_failure();
        return Ok(PanelSyncStatus::Ready {
            desired: None,
            buf_epoch,
        });
    };
    let video = ops.video_size();
    let already_committed = is_snapshot_committed(
        state.committed(),
        d,
        renderer_id,
        stream_gen,
        actual_size,
        video,
        buf_epoch,
    );
    if already_committed {
        state.clear_recoverable_failure();
        return Ok(PanelSyncStatus::Ready {
            desired: Some(d),
            buf_epoch,
        });
    }
    if !allow_redraw || !ops.has_last_frame() || video.0 == 0 || video.1 == 0 {
        state.clear_recoverable_failure();
        return Ok(PanelSyncStatus::Ready {
            desired: Some(d),
            buf_epoch,
        });
    }

    match ops.redraw_last_frame_clear() {
        CompositeOutcome::Presented => {
            state.record_committed_deferred(CommittedPanelSnapshot {
                surface_gen: state.surface_gen(),
                window_gen: d.window_gen,
                target_gen: d.target_gen,
                version: d.version,
                renderer_id,
                target_kind: RenderTargetKind::Panel,
                stream_gen,
                physical_size: actual_size,
                scale_x: d.geometry.scale_x,
                scale_y: d.geometry.scale_y,
                video_size: video,
                buffer_epoch: buf_epoch,
            });
            Ok(PanelSyncStatus::RedrawnAndCommitted)
        }
        CompositeOutcome::WaitTimeout => Ok(PanelSyncStatus::WaitTimeout),
        CompositeOutcome::Failed(hr) => {
            let fatal = is_fatal_dxgi_hresult(hr);
            let fail = SurfaceFailure {
                stage: if fatal {
                    RecoveryStage::DeviceLost
                } else {
                    RecoveryStage::Present
                },
                hresult: hr,
                fatal,
            };
            state.record_failure(fail);
            if !fatal {
                let _ = ops.recover_rtv_after_present_failure();
            }
            Err(fail)
        }
    }
}

pub(crate) fn is_snapshot_committed(
    committed: Option<CommittedPanelSnapshot>,
    d: crate::panel::DesiredPanelConfig,
    renderer_id: u64,
    stream_gen: u64,
    actual_size: (u32, u32),
    video: (u32, u32),
    buf_epoch: u64,
) -> bool {
    committed.is_some_and(|c| {
        c.window_gen == d.window_gen
            && c.target_gen == d.target_gen
            && c.version == d.version
            && c.renderer_id == renderer_id
            && c.target_kind == RenderTargetKind::Panel
            && c.stream_gen == stream_gen
            && c.physical_size == actual_size
            && c.scale_x.to_bits() == d.geometry.scale_x.to_bits()
            && c.scale_y.to_bits() == d.geometry.scale_y.to_bits()
            && c.video_size == video
            && c.buffer_epoch == buf_epoch
    })
}

#[cfg(test)]
mod tests;
