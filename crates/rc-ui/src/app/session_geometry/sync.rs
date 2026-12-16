//! 会话舞台尺寸/DPI 单一同步通路：窗口级失效订阅、UI 重绑回执与单调退避重试兜底（§5.1 / §5.2）。

use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use rc_render_win::panel::{
    DesiredPanelConfig, PanelGeometry, PanelSurfaceState, RenderTargetKind, StageRetryScheduler,
};
use windows::{
    core::{IInspectable, Interface, Result},
    Foundation::{EventRegistrationToken, TypedEventHandler},
    UI::Xaml::{
        Controls::SwapChainPanel, FrameworkElement, RoutedEventHandler, SizeChangedEventHandler,
    },
};

use crate::app::actions::{Event, Events};

/// `SwapChainPanel` 布局失效订阅（`SizeChanged` + `CompositionScaleChanged` + `Loaded`）。
///
/// 闭包不持有 `SwapChainPanel` 强引用，仅置脏位、递增失效序号并按 `window_gen` 去重唤醒 UI；
/// 窗口销毁或部分注册失败时逐个撤销令牌（§5.1）。
pub(crate) struct PanelLayoutSubscriptions {
    panel: SwapChainPanel,
    size_token: Option<EventRegistrationToken>,
    scale_token: Option<EventRegistrationToken>,
    loaded_token: Option<EventRegistrationToken>,
}

impl PanelLayoutSubscriptions {
    pub(crate) fn subscribe(
        panel: &SwapChainPanel,
        window_gen: u64,
        dirty: Arc<AtomicBool>,
        invalidation_seq: Arc<AtomicU64>,
        events: Events,
    ) -> Result<Self> {
        let mut subs = Self {
            panel: panel.clone(),
            size_token: None,
            scale_token: None,
            loaded_token: None,
        };
        let fe: FrameworkElement = panel.cast()?;

        let register = || -> Result<()> {
            {
                let dirty = Arc::clone(&dirty);
                let seq = Arc::clone(&invalidation_seq);
                let events = events.clone();
                let tok = fe.SizeChanged(SizeChangedEventHandler::new(move |_, _| {
                    notify_layout_invalidated(&dirty, &seq, &events, window_gen);
                    Ok(())
                }))?;
                subs.size_token = Some(tok);
            }
            {
                let dirty = Arc::clone(&dirty);
                let seq = Arc::clone(&invalidation_seq);
                let events = events.clone();
                let tok = panel.CompositionScaleChanged(TypedEventHandler::<
                    SwapChainPanel,
                    IInspectable,
                >::new(move |_, _| {
                    notify_layout_invalidated(&dirty, &seq, &events, window_gen);
                    Ok(())
                }))?;
                subs.scale_token = Some(tok);
            }
            {
                let tok = fe.Loaded(RoutedEventHandler::new(move |_, _| {
                    notify_layout_invalidated(&dirty, &invalidation_seq, &events, window_gen);
                    Ok(())
                }))?;
                subs.loaded_token = Some(tok);
            }
            Ok(())
        };

        if let Err(err) = register() {
            subs.revoke();
            return Err(err);
        }
        Ok(subs)
    }

    /// 逐个撤销全部事件订阅（必须在销毁 `SessionWindow` 之前在 UI 线程调用）。
    pub(crate) fn revoke(&mut self) {
        if let Ok(fe) = self.panel.cast::<FrameworkElement>() {
            if let Some(tok) = self.size_token.take() {
                let _ = fe.RemoveSizeChanged(tok);
            }
            if let Some(tok) = self.loaded_token.take() {
                let _ = fe.RemoveLoaded(tok);
            }
        } else {
            self.size_token = None;
            self.loaded_token = None;
        }
        if let Some(tok) = self.scale_token.take() {
            let _ = self.panel.RemoveCompositionScaleChanged(tok);
        }
    }
}

fn notify_layout_invalidated(
    dirty: &AtomicBool,
    invalidation_seq: &AtomicU64,
    events: &Events,
    window_gen: u64,
) {
    invalidation_seq.fetch_add(1, Ordering::Release);
    if !dirty.swap(true, Ordering::AcqRel) {
        events.send(Event::StageLayoutInvalidated(window_gen));
    }
}

/// 阶段同步动作：由 `StageSyncController` 判定，交由 `App` 执行 `SessionCommand::StageRect` 发送或展示提示。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StageSyncAction {
    None,
    SendStageRect { width: u32, height: u32 },
    NotifyExhausted,
}

/// 会话舞台单一路径同步控制器：维护代次、版本、单调重试与最小化暂停状态。
pub(crate) struct StageSyncController {
    start: Instant,
    session_gen: u64,
    window_gen: u64,
    target_gen: u64,
    stream_gen: u64,
    version: u64,
    last_desired_geom: Option<PanelGeometry>,
    last_target_kind: RenderTargetKind,
    retry: StageRetryScheduler,
    rebind_retry: StageRetryScheduler,
    rebind_warned_epoch: Option<(u64, u64)>,
    rebind_exhausted_notified: Option<(u64, u64)>,
    exhausted_notified_version: Option<u64>,
    was_minimized: bool,
    layout_dirty: Arc<AtomicBool>,
    invalidation_seq: Arc<AtomicU64>,
}

impl StageSyncController {
    pub(crate) fn new() -> Self {
        Self {
            start: Instant::now(),
            session_gen: 0,
            window_gen: 0,
            target_gen: 0,
            stream_gen: 0,
            version: 0,
            last_desired_geom: None,
            last_target_kind: RenderTargetKind::Panel,
            retry: StageRetryScheduler::new(),
            rebind_retry: StageRetryScheduler::new(),
            rebind_warned_epoch: None,
            rebind_exhausted_notified: None,
            exhausted_notified_version: None,
            was_minimized: false,
            layout_dirty: Arc::new(AtomicBool::new(false)),
            invalidation_seq: Arc::new(AtomicU64::new(0)),
        }
    }

    pub(crate) fn layout_dirty(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.layout_dirty)
    }

    pub(crate) fn invalidation_seq(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.invalidation_seq)
    }

    pub(crate) fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    pub(crate) fn session_gen(&self) -> u64 {
        self.session_gen
    }

    pub(crate) fn window_gen(&self) -> u64 {
        self.window_gen
    }

    pub(crate) fn target_gen(&self) -> u64 {
        self.target_gen
    }

    pub(crate) fn stream_gen(&self) -> u64 {
        self.stream_gen
    }

    pub(crate) fn desired_version(&self) -> u64 {
        self.version
    }

    /// 绑定新的会话窗口实例代次（保持 `layout_dirty = false` 让首次 `Loaded`/`SizeChanged` 正常入队）。
    pub(crate) fn attach_window(&mut self, window_gen: u64) {
        self.window_gen = window_gen;
        self.layout_dirty.store(false, Ordering::Release);
        self.invalidation_seq.fetch_add(1, Ordering::Release);
    }

    /// 销毁会话窗口时重置窗口代次与重试预算。
    pub(crate) fn detach_window(&mut self) {
        self.window_gen = 0;
        self.last_desired_geom = None;
        self.retry.clear();
        self.rebind_retry.clear();
        self.rebind_warned_epoch = None;
        self.rebind_exhausted_notified = None;
        self.exhausted_notified_version = None;
        self.was_minimized = false;
        self.layout_dirty.store(false, Ordering::Release);
    }

    /// 发起新会话或热升级/重连时推进会话与目标代次，作废全部旧重试。
    pub(crate) fn begin_new_session(&mut self) -> u64 {
        self.session_gen = self.session_gen.wrapping_add(1).max(1);
        self.target_gen = self.target_gen.wrapping_add(1).max(1);
        self.stream_gen = self.stream_gen.wrapping_add(1).max(1);
        self.version = 0;
        self.last_desired_geom = None;
        self.last_target_kind = RenderTargetKind::Panel;
        self.retry.clear();
        self.rebind_retry.clear();
        self.rebind_warned_epoch = None;
        self.rebind_exhausted_notified = None;
        self.exhausted_notified_version = None;
        self.session_gen
    }

    /// 切换呈现目标（Panel ↔ 独立 HWND）时推进 `target_gen` 并清旧重试。
    pub(crate) fn switch_target(&mut self, kind: RenderTargetKind) -> u64 {
        self.target_gen = self.target_gen.wrapping_add(1).max(1);
        self.last_target_kind = kind;
        self.last_desired_geom = None;
        self.retry.clear();
        self.rebind_retry.clear();
        self.rebind_warned_epoch = None;
        self.rebind_exhausted_notified = None;
        self.exhausted_notified_version = None;
        self.target_gen
    }

    /// 切屏或视频分辨率变化时推进 `stream_gen`（不重置同一几何的失败重试预算）。
    pub(crate) fn bump_stream_gen(&mut self) -> u64 {
        self.stream_gen = self.stream_gen.wrapping_add(1).max(1);
        self.stream_gen
    }

    /// 结束/取消会话时清空在途重试与脏状态。
    pub(crate) fn clear_session(&mut self) {
        self.session_gen = self.session_gen.wrapping_add(1).max(1);
        self.target_gen = self.target_gen.wrapping_add(1).max(1);
        self.last_desired_geom = None;
        self.retry.clear();
        self.rebind_retry.clear();
        self.rebind_warned_epoch = None;
        self.rebind_exhausted_notified = None;
        self.exhausted_notified_version = None;
    }

    /// 有界单调门控 UI `SetSwapChain` 重绑尝试：按 `(surface_gen, buffer_epoch)` 限速，
    /// 失败时走 `[0, 50, 100, 200, 400]` ms 退避并在耗尽后停止，杜绝 20 Hz 无限重试风暴（§5.2.5 / G10）。
    pub(crate) fn poll_rebind_attempt(
        &mut self,
        surface_gen: u64,
        buffer_epoch: u64,
        needs_rebind: bool,
        now: Duration,
    ) -> (bool, bool) {
        if !needs_rebind {
            self.rebind_retry.clear();
            self.rebind_warned_epoch = None;
            self.rebind_exhausted_notified = None;
            return (false, false);
        }
        let key = (surface_gen << 32) ^ buffer_epoch;
        self.rebind_retry.arm_or_advance(key, 0, now);
        if self.rebind_retry.poll_due(now) {
            return (true, false);
        }
        if self.rebind_retry.is_exhausted()
            && self.rebind_exhausted_notified != Some((surface_gen, buffer_epoch))
        {
            self.rebind_exhausted_notified = Some((surface_gen, buffer_epoch));
            return (false, true);
        }
        (false, false)
    }

    /// 仅在状态变化时输出一次重绑失败日志（§5.3 限频）。
    pub(crate) fn should_log_rebind_failure(&mut self, surface_gen: u64, epoch: u64) -> bool {
        let key = (surface_gen, epoch);
        if self.rebind_warned_epoch == Some(key) {
            false
        } else {
            self.rebind_warned_epoch = Some(key);
            true
        }
    }

    /// 处理面板布局变化或显式尺寸同步：
    /// 1. 采样前清脏位（采样中再变则仍会触发下一轮）；
    /// 2. 与已发布期望与已提交状态比对：完全一致且无遗留重绑/恢复时不新建版本、不重发；
    /// 3. 有实际变化时先发布 [`DesiredPanelConfig`] 到 [`PanelSurfaceState`]，再武装重试并立即返回 `SendStageRect`。
    pub(crate) fn sync_panel_geometry(
        &mut self,
        sample: Option<PanelGeometry>,
        surface: Option<&PanelSurfaceState>,
        session_ready: bool,
        force_send: bool,
    ) -> StageSyncAction {
        self.layout_dirty.store(false, Ordering::Release);
        let Some(geom) = sample else {
            return StageSyncAction::None;
        };
        if self.target_gen == 0 {
            self.target_gen = 1;
        }
        let needs_rebind = surface.is_some_and(PanelSurfaceState::needs_rebind);
        let has_failure = surface.is_some_and(|s| s.failure().is_some());
        let fatal_failure = surface.is_some_and(|s| s.failure().is_some_and(|f| f.fatal));
        if fatal_failure {
            self.retry.clear();
            return StageSyncAction::None;
        }

        let same_as_desired = self.last_target_kind == RenderTargetKind::Panel
            && self
                .last_desired_geom
                .is_some_and(|prev| prev.exact_eq(geom));
        let already_committed = surface
            .and_then(PanelSurfaceState::committed)
            .is_some_and(|c| {
                c.target_kind == RenderTargetKind::Panel
                    && c.window_gen == self.window_gen
                    && c.target_gen == self.target_gen
                    && c.version >= self.version
                    && c.physical_size == geom.physical_size
                    && c.scale_x.to_bits() == geom.scale_x.to_bits()
                    && c.scale_y.to_bits() == geom.scale_y.to_bits()
            });

        if same_as_desired && already_committed && !needs_rebind && !has_failure && !force_send {
            self.retry.clear();
            return StageSyncAction::None;
        }

        let now = self.elapsed();
        if !same_as_desired || self.version == 0 {
            self.version = self.version.wrapping_add(1).max(1);
            self.last_desired_geom = Some(geom);
            self.last_target_kind = RenderTargetKind::Panel;
            self.exhausted_notified_version = None;
        }

        if let Some(surface) = surface {
            surface.publish_desired(DesiredPanelConfig {
                window_gen: self.window_gen,
                target_gen: self.target_gen,
                version: self.version,
                geometry: geom,
            });
        }

        if !session_ready {
            return StageSyncAction::None;
        }

        let stage_ordinal = if needs_rebind { 1 } else { 0 };
        if force_send {
            self.retry
                .wake_immediately(self.version, stage_ordinal, now);
        } else {
            self.retry.arm_or_advance(self.version, stage_ordinal, now);
        }
        if self.retry.poll_due(now) {
            StageSyncAction::SendStageRect {
                width: geom.physical_size.0,
                height: geom.physical_size.1,
            }
        } else {
            StageSyncAction::None
        }
    }

    /// UI 重绑完成后立即推进阶段并唤醒一次渲染（静屏无需等待新帧，§5.2.3/5）。
    pub(crate) fn on_ui_rebind_completed(&mut self, session_ready: bool) -> StageSyncAction {
        let Some(geom) = self.last_desired_geom else {
            return StageSyncAction::None;
        };
        if !session_ready || self.version == 0 {
            return StageSyncAction::None;
        }
        let now = self.elapsed();
        self.retry.wake_immediately(self.version, 2, now);
        if self.retry.poll_due(now) {
            StageSyncAction::SendStageRect {
                width: geom.physical_size.0,
                height: geom.physical_size.1,
            }
        } else {
            StageSyncAction::None
        }
    }

    /// 50 ms UI 定时兜底：处理最小化暂停/恢复重采样、单调退避重发及有界耗尽通知（§5.2.5）。
    ///
    /// 返回 `(action, restored_from_minimize)`：当窗口刚从最小化恢复时由调用方重新采样面板。
    pub(crate) fn poll_tick(
        &mut self,
        minimized: bool,
        session_ready: bool,
        surface: Option<&PanelSurfaceState>,
    ) -> (StageSyncAction, bool) {
        if minimized {
            self.was_minimized = true;
            self.retry.set_paused(true);
            return (StageSyncAction::None, false);
        }
        if self.was_minimized {
            self.was_minimized = false;
            self.retry.set_paused(false);
            self.rebind_retry.clear();
            self.rebind_exhausted_notified = None;
            self.exhausted_notified_version = None;
            return (StageSyncAction::None, true);
        }
        if !session_ready || self.last_target_kind != RenderTargetKind::Panel {
            return (StageSyncAction::None, false);
        }
        let Some(geom) = self.last_desired_geom else {
            return (StageSyncAction::None, false);
        };
        if let Some(surface) = surface {
            if surface.failure().is_some_and(|f| f.fatal) {
                self.retry.clear();
                return (StageSyncAction::None, false);
            }
            // 无图像且后台缓冲、矩阵、绑定均已就绪时安静等首帧，不触发假重试与错误提示（§5.2.5）
            let ready_waiting_first_frame = surface.committed().is_none()
                && !surface.needs_rebind()
                && surface.failure().is_none()
                && surface.actual_buffer_size() == geom.physical_size
                && surface
                    .applied_matrix()
                    .is_some_and(|m| m.bits_eq(geom.matrix));
            if ready_waiting_first_frame {
                self.retry.clear();
                return (StageSyncAction::None, false);
            }
            let committed_ok = surface.committed().is_some_and(|c| {
                c.target_kind == RenderTargetKind::Panel
                    && c.window_gen == self.window_gen
                    && c.target_gen == self.target_gen
                    && c.version >= self.version
                    && c.physical_size == geom.physical_size
                    && c.scale_x.to_bits() == geom.scale_x.to_bits()
                    && c.scale_y.to_bits() == geom.scale_y.to_bits()
            });
            if committed_ok && !surface.needs_rebind() && surface.failure().is_none() {
                self.retry.clear();
                return (StageSyncAction::None, false);
            }
        }

        let now = self.elapsed();
        if self.retry.poll_due(now) {
            return (
                StageSyncAction::SendStageRect {
                    width: geom.physical_size.0,
                    height: geom.physical_size.1,
                },
                false,
            );
        }
        if self.retry.is_exhausted() && self.exhausted_notified_version != Some(self.version) {
            self.exhausted_notified_version = Some(self.version);
            return (StageSyncAction::NotifyExhausted, false);
        }
        (StageSyncAction::None, false)
    }
}

impl crate::app::App {
    /// 把舞台此刻的物理像素尺寸经单一同步通路发布并唤醒会话（`SessionCommand::StageRect`）。
    pub(crate) fn sync_stage_rect(&mut self) {
        if let Some(imm) = self.immersive_window.as_ref() {
            let (width, height) = imm.physical_size();
            if let Some(active) = self.session.as_ref() {
                active
                    .handle
                    .send(rc_client_core::session_bridge::SessionCommand::StageRect {
                        width,
                        height,
                    });
            }
            self.sync_pointer_context();
            return;
        }
        let sample = self.stage_panel_geometry();
        let ready = self.is_desktop_session_ready();
        let surface = self.ui_panel_surface.as_ref().map(|h| h.state().clone());
        let action = self
            .stage_sync
            .sync_panel_geometry(sample, surface.as_deref(), ready, true);
        self.apply_stage_sync_action(action);
        self.sync_pointer_context();
    }

    /// 窗口级布局/合成比例失效入口（绕过 busy 与安全锁定过滤，§5.1）。
    pub(crate) fn on_stage_layout_invalidated(&mut self, window_gen: u64) {
        let Some(current_gen) = self.session_host.as_ref().map(|h| h.window_gen()) else {
            return;
        };
        if window_gen != current_gen || self.immersive_window.is_some() {
            return;
        }
        let sample = self.stage_panel_geometry();
        let ready = self.is_desktop_session_ready();
        let surface = self.ui_panel_surface.as_ref().map(|h| h.state().clone());
        let action = self
            .stage_sync
            .sync_panel_geometry(sample, surface.as_deref(), ready, false);
        self.apply_stage_sync_action(action);
        self.sync_pointer_context();
    }

    /// 50 ms UI 定时兜底：驱动 UI 线程 `SetSwapChain` 重绑回执、静屏单调退避重试与最小化恢复重采样。
    pub(crate) fn poll_session_stage_sync(&mut self) {
        let Some(host_hwnd) = self.session_host.as_ref().map(|h| h.hwnd()) else {
            return;
        };
        let ready = self.is_desktop_session_ready();
        let minimized =
            unsafe { windows::Win32::UI::WindowsAndMessaging::IsIconic(host_hwnd).as_bool() };
        // 1. 驱动待处理的 UI SetSwapChain 重绑（最小化与独立全屏期暂停，有界退避防 20 Hz 失败风暴，锁外执行 XAML）
        if !minimized && self.immersive_window.is_none() {
            if let Some(panel) = self.find_opt::<SwapChainPanel>("SessionPanel") {
                if let Some(ui_handle) = self.ui_panel_surface.as_ref() {
                    let state = ui_handle.state();
                    let sgen = state.surface_gen();
                    let (buf_epoch, _) = state.rebind_epochs();
                    let now = self.stage_sync.elapsed();
                    let (should_try, rebind_exhausted) = self.stage_sync.poll_rebind_attempt(
                        sgen,
                        buf_epoch,
                        state.needs_rebind(),
                        now,
                    );
                    if rebind_exhausted {
                        self.apply_stage_sync_action(StageSyncAction::NotifyExhausted);
                    } else if should_try {
                        if let Some(epoch) = state.begin_ui_rebind() {
                            let rebind_res = ui_handle.rebind_to_panel(&panel);
                            let ok = rebind_res.is_ok();
                            if let Err(err) = rebind_res {
                                if self.stage_sync.should_log_rebind_failure(sgen, epoch) {
                                    tracing::warn!(
                                        "[render-ui] SetSwapChain 重绑失败 (surface={sgen} epoch={epoch})：{err}"
                                    );
                                }
                                state.record_failure(rc_render_win::panel::SurfaceFailure {
                                    stage: rc_render_win::panel::RecoveryStage::UiRebind,
                                    hresult: 0,
                                    fatal: false,
                                });
                            }
                            let aligned = state.complete_ui_rebind(sgen, epoch, ok);
                            if aligned {
                                let action = self.stage_sync.on_ui_rebind_completed(ready);
                                self.apply_stage_sync_action(action);
                            }
                        }
                    }
                }
            }
        }
        // 2. 最小化恢复检测与有界单调退避重发
        let surface = self.ui_panel_surface.as_ref().map(|h| h.state().clone());
        let (action, restored) = self
            .stage_sync
            .poll_tick(minimized, ready, surface.as_deref());
        if restored {
            self.sync_stage_rect();
        } else {
            self.apply_stage_sync_action(action);
            self.sync_pointer_context();
        }
    }

    fn is_desktop_session_ready(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| !s.tools_only && s.handle.is_running())
    }

    fn apply_stage_sync_action(&mut self, action: StageSyncAction) {
        match action {
            StageSyncAction::None => {}
            StageSyncAction::SendStageRect { width, height } => {
                if let Some(active) = self.session.as_ref() {
                    active
                        .handle
                        .send(rc_client_core::session_bridge::SessionCommand::StageRect {
                            width,
                            height,
                        });
                }
            }
            StageSyncAction::NotifyExhausted => {
                let _ = self.show_session_toast("画面尺寸同步重试未响应，可调整窗口或重新连接恢复");
            }
        }
    }

    /// 高频指针热路径专用：仅同步纯 Rust 几何与目标代次原子快照（零 COM 调用、零系统钩子装卸）。
    pub(crate) fn sync_pointer_context_only(&self) {
        let surface = self.ui_panel_surface.as_ref().map(|h| h.state().clone());
        let surface_gen = surface.as_ref().map(|s| s.surface_gen()).unwrap_or(0);
        let committed = surface.as_ref().and_then(|s| s.committed());
        let controlling = !self.os_screen_locked
            && matches!(
                self.session_view,
                crate::biz::session::SessionView::Negotiated { .. }
            )
            && self
                .session
                .as_ref()
                .is_some_and(|active| !active.watch_only && !active.tools_only);
        let ctx = crate::app::session_pointer::SharedInputContext {
            target: crate::app::session_pointer::InputTargetStamp {
                session_gen: self.stage_sync.session_gen(),
                window_gen: self.stage_sync.window_gen(),
                surface_gen,
                target_gen: self.stage_sync.target_gen(),
                stream_gen: self.stage_sync.stream_gen(),
            },
            controlling,
            immersive_active: self.immersive_window.is_some(),
            video: self.session.as_ref().and_then(|s| s.video),
            desired_version: self.stage_sync.desired_version(),
            committed,
        };
        let session_hwnd = self.session_host.as_ref().map(|h| h.hwnd().0).unwrap_or(0);
        self.pointer_bridge.update_context(ctx, surface);
        crate::ui::shortcut_hook::update_target_stamp(ctx.target);
        crate::ui::shortcut_hook::set_session_state(session_hwnd, controlling);
    }

    /// 将当前会话、目标、视频与已提交几何同步至面板指针事件桥并刷新系统快捷键钩子生命周期（离散状态变更调用）。
    pub(crate) fn sync_pointer_context(&self) {
        self.sync_pointer_context_only();
        self.sync_shortcut_hook();
    }
}
