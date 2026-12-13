//! XAML `SwapChainPanel` 几何模型、跨线程表面共享状态、重绑代次与重试调度模块。
//!
//! 拆分为三个职责单一的子模块：
//! - `geometry`：双精度校验、逆缩放矩阵、等比居中视口与统一指针归一化；
//! - `state`：逐链共享表面状态、弱引用注册表、`buffer_epoch`/`bound_epoch` 重绑与资源持有者移交；
//! - `retry`：R10 快速恢复判定与单调时钟驱动的有界尺寸同步重试调度器。

mod geometry;
mod retry;
mod state;

pub use geometry::{
    normalize_panel_pointer, InverseScaleMatrix, LetterboxViewport, PanelGeometry, PanelSample,
    MAX_SURFACE_DIM,
};
pub use retry::{
    can_fast_resume_input, FastResumeInput, StageRetryScheduler, STAGE_RETRY_BACKOFF_MS,
    STAGE_RETRY_FINAL_GRACE_MS,
};
pub use state::{
    lookup_panel_surface, record_registration_missing, register_panel_surface,
    take_registration_missing, unregister_panel_surface, CommittedPanelSnapshot,
    DesiredPanelConfig, PanelSurfaceState, RebindPhase, RecoveryStage, RenderTargetKind,
    SurfaceFailure,
};

#[cfg(test)]
mod tests;
