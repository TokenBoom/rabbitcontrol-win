//! 会话舞台面板指针事件接线、R06 捕获账本与 R10 同步复核入口（零 COM 引用环，支持析构撤销令牌）。

pub(crate) mod ledger;

use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};

use rc_render_win::panel::{PanelGeometry, PanelSurfaceState};
use windows::{
    core::{IInspectable, IUnknown, Interface, Result},
    Foundation::EventRegistrationToken,
    UI::Xaml::{
        Controls::{Control, SwapChainPanel},
        FocusState,
        Input::PointerEventHandler,
        RoutedEventArgs, RoutedEventHandler, UIElement,
    },
};

use crate::app::actions::{Event, Events, SessionPointerEvent};
use crate::app::session_geometry::sample_panel_geometry;

pub(crate) use ledger::{
    CanceledPress, ConsumerAction, ConsumerInputLedger, InputStamp, InputTargetStamp,
    PointerCaptureLedger, SharedInputContext,
};

/// 跨回调共享的 UI 线程输入状态（连接面板事件闭包与 `App`）。
#[derive(Clone)]
pub(crate) struct SessionPointerBridge {
    ctx: Arc<Mutex<SharedInputContext>>,
    surface: Arc<Mutex<Option<Arc<PanelSurfaceState>>>>,
    capture: Arc<Mutex<PointerCaptureLedger>>,
    layout_dirty: Arc<AtomicBool>,
    invalidation_seq: Arc<AtomicU64>,
}

impl SessionPointerBridge {
    pub(crate) fn new(layout_dirty: Arc<AtomicBool>, invalidation_seq: Arc<AtomicU64>) -> Self {
        Self {
            ctx: Arc::new(Mutex::new(SharedInputContext::default())),
            surface: Arc::new(Mutex::new(None)),
            capture: Arc::new(Mutex::new(PointerCaptureLedger::default())),
            layout_dirty,
            invalidation_seq,
        }
    }

    /// 更新当前会话/目标/已提交几何快照（UI 线程调用，绝不持锁跨外部调用）。
    pub(crate) fn update_context(
        &self,
        next: SharedInputContext,
        surface: Option<Arc<PanelSurfaceState>>,
    ) {
        *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = next;
        *self.surface.lock().unwrap_or_else(|e| e.into_inner()) = surface;
    }

    pub(crate) fn snapshot(&self) -> SharedInputContext {
        *self.ctx.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn clear_capture_ledger(&self) {
        let _ = self
            .capture
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_canceled_presses(None);
    }

    /// 为非按下事件取当前已提交几何（存在待处理布局脏标记时返回 `None`，绝不以旧几何重算）。
    fn current_committed_stamp(&self) -> (InputTargetStamp, Option<InputStamp>) {
        let ctx = self.snapshot();
        if self.layout_dirty.load(Ordering::Acquire) {
            return (ctx.target, None);
        }
        (ctx.target, ctx.committed_input_stamp())
    }

    /// 为首次按下或滚轮解析输入几何：若无脏标记直接用已提交快照；
    /// 若有脏标记则在入队前执行 R10 同步复核（仅读 UI 属性与已提交快照，零渲染锁）。
    fn resolve_stamp_for_press_or_wheel(
        &self,
        panel: &SwapChainPanel,
        events: &Events,
    ) -> (InputTargetStamp, Option<InputStamp>) {
        let ctx = self.snapshot();
        if !self.layout_dirty.load(Ordering::Acquire) {
            return (ctx.target, ctx.committed_input_stamp());
        }
        let seq_before = self.invalidation_seq.load(Ordering::Acquire);
        let live_sample: Option<PanelGeometry> = sample_panel_geometry(panel);
        let surface = self
            .surface
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let seq_after = self.invalidation_seq.load(Ordering::Acquire);
        let invalidation_unchanged = seq_before == seq_after;

        let resumed =
            ctx.evaluate_fast_resume(live_sample, surface.as_deref(), invalidation_unchanged);
        if resumed.is_some() {
            // 仅当取样期间无新失效序号到达时清除脏位；若中途变化则重新安排核对
            if self.invalidation_seq.load(Ordering::Acquire) == seq_before {
                self.layout_dirty.store(false, Ordering::Release);
            } else {
                self.layout_dirty.store(true, Ordering::Release);
                events.send(Event::StageLayoutInvalidated(ctx.target.window_gen));
                return (ctx.target, None);
            }
        }
        (ctx.target, resumed)
    }
}

/// `SessionKeyHost` 当前是否持有 XAML 键盘焦点（仅由 `GotFocus`/`LostFocus` 与 `FocusState` 同步维护）。
static KEY_HOST_FOCUSED: AtomicBool = AtomicBool::new(false);

/// 查询 `SessionKeyHost` 当前是否持有 XAML 键盘焦点（供快捷键钩子无锁读取）。
pub(crate) fn is_key_host_focused() -> bool {
    KEY_HOST_FOCUSED.load(Ordering::Acquire)
}

/// 同步更新 `SessionKeyHost` 键盘焦点原子状态。
pub(crate) fn set_key_host_focused(focused: bool) {
    KEY_HOST_FOCUSED.store(focused, Ordering::Release);
}

/// 已注册的 `SessionPanel` 与 `SessionKeyHost` 指针/焦点事件令牌集合：窗口销毁或部分注册失败时逐个撤销。
pub(crate) struct PanelPointerSubscriptions {
    panel: SwapChainPanel,
    key_host: UIElement,
    tokens: Vec<PanelPointerToken>,
}

enum PanelPointerToken {
    PointerMoved(EventRegistrationToken),
    PointerPressed(EventRegistrationToken),
    PointerReleased(EventRegistrationToken),
    PointerWheelChanged(EventRegistrationToken),
    PointerEntered(EventRegistrationToken),
    PointerExited(EventRegistrationToken),
    PointerCanceled(EventRegistrationToken),
    PointerCaptureLost(EventRegistrationToken),
    PanelLostFocus(EventRegistrationToken),
    PanelGotFocus(EventRegistrationToken),
    KeyHostLostFocus(EventRegistrationToken),
    KeyHostGotFocus(EventRegistrationToken),
}

impl PanelPointerSubscriptions {
    /// 逐个撤销全部事件令牌（必须在 UI 线程销毁 `SessionWindow` 之前调用）。
    pub(crate) fn revoke(&mut self) {
        let panel_ui = self.panel.cast::<UIElement>().ok();
        for token in self.tokens.drain(..) {
            match token {
                PanelPointerToken::PointerMoved(t) => {
                    if let Some(ui) = panel_ui.as_ref() {
                        let _ = ui.RemovePointerMoved(t);
                    }
                }
                PanelPointerToken::PointerPressed(t) => {
                    if let Some(ui) = panel_ui.as_ref() {
                        let _ = ui.RemovePointerPressed(t);
                    }
                }
                PanelPointerToken::PointerReleased(t) => {
                    if let Some(ui) = panel_ui.as_ref() {
                        let _ = ui.RemovePointerReleased(t);
                    }
                }
                PanelPointerToken::PointerWheelChanged(t) => {
                    if let Some(ui) = panel_ui.as_ref() {
                        let _ = ui.RemovePointerWheelChanged(t);
                    }
                }
                PanelPointerToken::PointerEntered(t) => {
                    if let Some(ui) = panel_ui.as_ref() {
                        let _ = ui.RemovePointerEntered(t);
                    }
                }
                PanelPointerToken::PointerExited(t) => {
                    if let Some(ui) = panel_ui.as_ref() {
                        let _ = ui.RemovePointerExited(t);
                    }
                }
                PanelPointerToken::PointerCanceled(t) => {
                    if let Some(ui) = panel_ui.as_ref() {
                        let _ = ui.RemovePointerCanceled(t);
                    }
                }
                PanelPointerToken::PointerCaptureLost(t) => {
                    if let Some(ui) = panel_ui.as_ref() {
                        let _ = ui.RemovePointerCaptureLost(t);
                    }
                }
                PanelPointerToken::PanelLostFocus(t) => {
                    if let Some(ui) = panel_ui.as_ref() {
                        let _ = ui.RemoveLostFocus(t);
                    }
                }
                PanelPointerToken::PanelGotFocus(t) => {
                    if let Some(ui) = panel_ui.as_ref() {
                        let _ = ui.RemoveGotFocus(t);
                    }
                }
                PanelPointerToken::KeyHostLostFocus(t) => {
                    let _ = self.key_host.RemoveLostFocus(t);
                }
                PanelPointerToken::KeyHostGotFocus(t) => {
                    let _ = self.key_host.RemoveGotFocus(t);
                }
            }
        }
        set_key_host_focused(false);
    }
}

fn sender_as_panel(sender: &Option<IInspectable>) -> Option<(SwapChainPanel, UIElement)> {
    let inspectable = sender.as_ref()?;
    let panel: SwapChainPanel = inspectable.cast().ok()?;
    let ui: UIElement = panel.cast().ok()?;
    Some((panel, ui))
}

fn same_com_object<A: Interface, B: Interface>(a: &A, b: &B) -> bool {
    match (a.cast::<IUnknown>(), b.cast::<IUnknown>()) {
        (Ok(ua), Ok(ub)) => ua == ub,
        _ => false,
    }
}

/// 为会话窗口的 `SessionPanel` 与 `SessionKeyHost` 绑定指针与焦点事件（零强引用环，部分失败自动回滚）。
pub(crate) fn subscribe_panel_pointer(
    panel: &SwapChainPanel,
    key_host: &Control,
    events: Events,
    bridge: SessionPointerBridge,
) -> Result<PanelPointerSubscriptions> {
    let panel_ui: UIElement = panel.cast()?;
    let key_host_ui: UIElement = key_host.cast()?;
    let mut subs = PanelPointerSubscriptions {
        panel: panel.clone(),
        key_host: key_host_ui.clone(),
        tokens: Vec::with_capacity(11),
    };

    let res: Result<()> = (|| {
        // 1. PointerMoved
        {
            let events = events.clone();
            let bridge = bridge.clone();
            let tok = panel_ui.PointerMoved(PointerEventHandler::new(move |sender, args| {
                let (Some((_, ui)), Some(args)) = (sender_as_panel(sender), args) else {
                    return Ok(());
                };
                let pos = args.GetCurrentPoint(&ui).and_then(|pt| pt.Position())?;
                let (_, stamp) = bridge.current_committed_stamp();
                events.send(Event::SessionPointer(SessionPointerEvent::Move {
                    stamp,
                    x: f64::from(pos.X),
                    y: f64::from(pos.Y),
                }));
                Ok(())
            }))?;
            subs.tokens.push(PanelPointerToken::PointerMoved(tok));
        }

        // 2. PointerPressed：先确认捕获（R06），再 R10 同步复核并分配 press_seq 入队
        {
            let events = events.clone();
            let bridge = bridge.clone();
            let key_host = key_host.clone();
            let tok = panel_ui.PointerPressed(PointerEventHandler::new(move |sender, args| {
                let (Some((panel, ui)), Some(args)) = (sender_as_panel(sender), args) else {
                    return Ok(());
                };
                let pt = args.GetCurrentPoint(&ui)?;
                let pos = pt.Position()?;
                let props = pt.Properties()?;
                let kind = props.PointerUpdateKind()?;
                let button = match kind {
                    windows::UI::Input::PointerUpdateKind::LeftButtonPressed => 0u8,
                    windows::UI::Input::PointerUpdateKind::RightButtonPressed => 1,
                    windows::UI::Input::PointerUpdateKind::MiddleButtonPressed => 2,
                    windows::UI::Input::PointerUpdateKind::Other => {
                        if props.IsLeftButtonPressed()? {
                            0
                        } else if props.IsRightButtonPressed()? {
                            1
                        } else if props.IsMiddleButtonPressed()? {
                            2
                        } else {
                            return Ok(());
                        }
                    }
                    _ => return Ok(()),
                };
                let _ = key_host.Focus(FocusState::Programmatic);
                if key_host
                    .FocusState()
                    .ok()
                    .is_some_and(|s| s != FocusState::Unfocused)
                {
                    set_key_host_focused(true);
                }

                // 仅在有效桌面控制会话且非独立全屏下才申请捕获，避免仅观看/重连/独立全屏时白占捕获
                let pre_ctx = bridge.snapshot();
                if !pre_ctx.controlling
                    || pre_ctx.immersive_active
                    || !pre_ctx.target.is_valid_session()
                {
                    return Ok(());
                }

                let Ok(pointer) = args.Pointer() else {
                    return Ok(());
                };
                let Ok(pointer_id) = pointer.PointerId() else {
                    return Ok(());
                };

                // 锁内决定是否需要捕获，锁外调用 CapturePointer
                let begin = bridge
                    .capture
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .begin_capture(pointer_id);
                match begin {
                    ledger::CaptureBeginAction::RejectOtherPointer => return Ok(()),
                    ledger::CaptureBeginAction::AlreadyCaptured => {}
                    ledger::CaptureBeginAction::NeedCapture { capture_seq } => {
                        let capture_ok = matches!(ui.CapturePointer(&pointer), Ok(true));
                        let finish = bridge
                            .capture
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .finish_capture(pointer_id, capture_seq, capture_ok);
                        match finish {
                            ledger::CaptureFinishAction::Ready => {}
                            ledger::CaptureFinishAction::ReleaseStaleCapture => {
                                let _ = ui.ReleasePointerCapture(&pointer);
                                return Ok(());
                            }
                            ledger::CaptureFinishAction::Abort => {
                                return Ok(());
                            }
                        }
                    }
                }

                // R10 同步复核：若几何未就绪/有待重绑/恢复中，则不发新按下并释放空捕获
                let (target, stamp) = bridge.resolve_stamp_for_press_or_wheel(&panel, &events);
                let Some(stamp) = stamp else {
                    let release = bridge
                        .capture
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .release_capture_if_no_queued_presses(pointer_id);
                    if release {
                        let _ = ui.ReleasePointerCapture(&pointer);
                    }
                    return Ok(());
                };

                let Some(press_seq) = bridge
                    .capture
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .register_queued_press(pointer_id, button, target)
                else {
                    let release = bridge
                        .capture
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .release_capture_if_no_queued_presses(pointer_id);
                    if release {
                        let _ = ui.ReleasePointerCapture(&pointer);
                    }
                    return Ok(());
                };

                args.SetHandled(true)?;
                events.send(Event::SessionPointer(SessionPointerEvent::ButtonDown {
                    stamp: Some(stamp),
                    press_seq,
                    x: f64::from(pos.X),
                    y: f64::from(pos.Y),
                    button,
                }));
                Ok(())
            }))?;
            subs.tokens.push(PanelPointerToken::PointerPressed(tok));
        }

        // 3. PointerReleased：先记账与入队，再在最后一个按键结束后锁外按指针归还捕获（R06）
        {
            let events = events.clone();
            let bridge = bridge.clone();
            let tok = panel_ui.PointerReleased(PointerEventHandler::new(move |sender, args| {
                let (Some((_, ui)), Some(args)) = (sender_as_panel(sender), args) else {
                    return Ok(());
                };
                let pt = args.GetCurrentPoint(&ui)?;
                let pos = pt.Position()?;
                let props = pt.Properties()?;
                let kind = props.PointerUpdateKind()?;
                let button = match kind {
                    windows::UI::Input::PointerUpdateKind::LeftButtonReleased => 0u8,
                    windows::UI::Input::PointerUpdateKind::RightButtonReleased => 1,
                    windows::UI::Input::PointerUpdateKind::MiddleButtonReleased => 2,
                    _ => return Ok(()),
                };
                let pointer = args.Pointer()?;
                let pointer_id = pointer.PointerId()?;
                let any_held = props.IsLeftButtonPressed().unwrap_or(false)
                    || props.IsRightButtonPressed().unwrap_or(false)
                    || props.IsMiddleButtonPressed().unwrap_or(false);

                let plan = bridge
                    .capture
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .begin_release(pointer_id, button, any_held);
                if plan.press_seq.is_some() {
                    let (_, stamp) = bridge.current_committed_stamp();
                    args.SetHandled(true)?;
                    events.send(Event::SessionPointer(SessionPointerEvent::ButtonUp {
                        stamp,
                        press_seq: plan.press_seq,
                        x: f64::from(pos.X),
                        y: f64::from(pos.Y),
                        button,
                    }));
                }
                if plan.release_capture {
                    // 锁外且在记账与入队之后归还捕获：同步触发的 PointerCaptureLost 不会重发松开
                    let _ = ui.ReleasePointerCapture(&pointer);
                }
                Ok(())
            }))?;
            subs.tokens.push(PanelPointerToken::PointerReleased(tok));
        }

        // 4. PointerWheelChanged：执行 R10 同步复核，不锁死静屏首次滚轮
        {
            let events = events.clone();
            let bridge = bridge.clone();
            let tok =
                panel_ui.PointerWheelChanged(PointerEventHandler::new(move |sender, args| {
                    let (Some((panel, _)), Some(args)) = (sender_as_panel(sender), args) else {
                        return Ok(());
                    };
                    let pt = args.GetCurrentPoint(None)?;
                    let delta = pt.Properties()?.MouseWheelDelta()?;
                    let (_, stamp) = bridge.resolve_stamp_for_press_or_wheel(&panel, &events);
                    events.send(Event::SessionPointer(SessionPointerEvent::Wheel {
                        stamp,
                        delta,
                    }));
                    args.SetHandled(true)?;
                    Ok(())
                }))?;
            subs.tokens
                .push(PanelPointerToken::PointerWheelChanged(tok));
        }

        // 5. PointerEntered / PointerExited（光标悬停态）
        {
            let tok = panel_ui.PointerEntered(PointerEventHandler::new(|_, _| {
                crate::ui::cursor::set_hovering(true);
                Ok(())
            }))?;
            subs.tokens.push(PanelPointerToken::PointerEntered(tok));
            let tok = panel_ui.PointerExited(PointerEventHandler::new(|_, _| {
                crate::ui::cursor::set_hovering(false);
                Ok(())
            }))?;
            subs.tokens.push(PanelPointerToken::PointerExited(tok));
        }

        // 6. PointerCanceled：按指针 ID 幂等释放剩余未松开按压，不动键盘修饰键
        {
            let events = events.clone();
            let bridge = bridge.clone();
            let tok = panel_ui.PointerCanceled(PointerEventHandler::new(move |_, args| {
                crate::ui::cursor::set_hovering(false);
                let pointer_id = args
                    .as_ref()
                    .and_then(|a| a.Pointer().ok())
                    .and_then(|p| p.PointerId().ok());
                let presses = bridge
                    .capture
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take_canceled_presses(pointer_id);
                if !presses.is_empty() {
                    events.send(Event::SessionPointer(SessionPointerEvent::CancelPresses {
                        presses,
                    }));
                }
                Ok(())
            }))?;
            subs.tokens.push(PanelPointerToken::PointerCanceled(tok));
        }

        // 7. PointerCaptureLost：忽略子控件冒泡，按指针幂等结清剩余按压（不重复发已松开按键）
        {
            let events = events.clone();
            let bridge = bridge.clone();
            let tok =
                panel_ui.PointerCaptureLost(PointerEventHandler::new(move |sender, args| {
                    if let (Some((_, ui)), Some(args)) = (sender_as_panel(sender), args.as_ref()) {
                        let origin = args
                            .cast::<RoutedEventArgs>()
                            .ok()
                            .and_then(|r| r.OriginalSource().ok());
                        if let Some(origin) = origin {
                            if !same_com_object(&origin, &ui) {
                                return Ok(());
                            }
                        }
                    }
                    let pointer_id = args
                        .as_ref()
                        .and_then(|a| a.Pointer().ok())
                        .and_then(|p| p.PointerId().ok());
                    let presses = bridge
                        .capture
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take_canceled_presses(pointer_id);
                    if !presses.is_empty() {
                        events.send(Event::SessionPointer(SessionPointerEvent::CancelPresses {
                            presses,
                        }));
                    }
                    Ok(())
                }))?;
            subs.tokens.push(PanelPointerToken::PointerCaptureLost(tok));
        }

        // 8. Panel LostFocus / GotFocus
        {
            let events = events.clone();
            let bridge = bridge.clone();
            let tok = panel_ui.LostFocus(RoutedEventHandler::new(move |_, _| {
                let ctx = bridge.snapshot();
                if !ctx.immersive_active {
                    crate::ui::shortcut_hook::clear_swallowed_remote_keys();
                    bridge.clear_capture_ledger();
                    events.send(Event::SessionPointer(SessionPointerEvent::ReleaseAll {
                        target: ctx.target,
                    }));
                }
                Ok(())
            }))?;
            subs.tokens.push(PanelPointerToken::PanelLostFocus(tok));

            let tok = panel_ui.GotFocus(RoutedEventHandler::new(|_, _| {
                crate::ui::cursor::refresh();
                Ok(())
            }))?;
            subs.tokens.push(PanelPointerToken::PanelGotFocus(tok));
        }

        // 9. SessionKeyHost GotFocus / LostFocus（带当前目标代次，新会话拒收旧失焦）
        {
            let events_got = events.clone();
            let bridge_got = bridge.clone();
            let tok = key_host_ui.GotFocus(RoutedEventHandler::new(move |_, _| {
                set_key_host_focused(true);
                let window_gen = bridge_got.snapshot().target.window_gen;
                events_got.send(Event::SessionFocusGained { window_gen });
                Ok(())
            }))?;
            subs.tokens.push(PanelPointerToken::KeyHostGotFocus(tok));

            let tok = key_host_ui.LostFocus(RoutedEventHandler::new(move |_, _| {
                set_key_host_focused(false);
                let ctx = bridge.snapshot();
                if !ctx.immersive_active {
                    crate::ui::shortcut_hook::clear_swallowed_remote_keys();
                    bridge.clear_capture_ledger();
                    events.send(Event::SessionPointer(SessionPointerEvent::ReleaseAll {
                        target: ctx.target,
                    }));
                }
                Ok(())
            }))?;
            subs.tokens.push(PanelPointerToken::KeyHostLostFocus(tok));
        }

        Ok(())
    })();

    if let Err(err) = res {
        subs.revoke();
        return Err(err);
    }
    Ok(subs)
}

impl crate::app::App {
    /// 消费面板指针事件（经代次过滤器与按压账本，严格保证成对释放与零错位补移）。
    pub(crate) fn on_session_pointer(&mut self, event: SessionPointerEvent) -> Result<()> {
        if self.fullscreen && self.immersive_window.is_none() {
            if let SessionPointerEvent::Move { y, .. } = &event {
                if *y <= 10.0 {
                    self.fullscreen_exit_hide_until = None;
                    if !self.fullscreen_exit_visible {
                        self.fullscreen_exit_visible = true;
                        let _ = self.set_visible("SessionExitFullscreenBtn", true);
                    }
                } else if *y > 56.0 && self.fullscreen_exit_visible {
                    self.fullscreen_exit_visible = false;
                    self.fullscreen_exit_hide_until = None;
                    let _ = self.set_visible("SessionExitFullscreenBtn", false);
                }
            }
        }
        // 高频鼠标热路径仅同步纯 Rust 几何/目标快照，绝不触发 XAML COM 查询或系统钩子装卸。
        self.sync_pointer_context_only();
        let ctx = self.pointer_bridge.snapshot();
        let actions = match event {
            SessionPointerEvent::Move { stamp, x, y } => {
                self.consumer_pointer.handle_move(stamp, x, y, &ctx)
            }
            SessionPointerEvent::ButtonDown {
                stamp,
                press_seq,
                x,
                y,
                button,
            } => self
                .consumer_pointer
                .handle_button_down(stamp, press_seq, x, y, button, &ctx),
            SessionPointerEvent::ButtonUp {
                stamp,
                press_seq,
                x,
                y,
                button,
            } => self
                .consumer_pointer
                .handle_button_up(stamp, press_seq, x, y, button, &ctx),
            SessionPointerEvent::Wheel { stamp, delta } => {
                self.consumer_pointer.handle_wheel(stamp, delta, &ctx)
            }
            SessionPointerEvent::CancelPresses { presses } => {
                self.consumer_pointer.handle_cancel_presses(&presses, &ctx)
            }
            SessionPointerEvent::ReleaseAll { target } => {
                self.consumer_pointer.handle_release_all(target, &ctx)
            }
        };
        for act in actions {
            match act {
                ConsumerAction::MouseMove { x, y } => {
                    if let Some(active) = self.session.as_ref() {
                        active
                            .handle
                            .send_input(rc_input::InputEvent::MouseMove { x, y });
                    }
                }
                ConsumerAction::MouseButton { button, pressed } => {
                    if let Some(active) = self.session.as_ref() {
                        active.handle.send_input(rc_input::InputEvent::MouseButton {
                            button: match button {
                                0 => rc_input::MouseButton::Left,
                                1 => rc_input::MouseButton::Right,
                                _ => rc_input::MouseButton::Middle,
                            },
                            pressed,
                        });
                    }
                }
                ConsumerAction::Wheel { delta } => {
                    if let Some(active) = self.session.as_ref() {
                        active
                            .handle
                            .send_ui_input(&crate::biz::session::wheel_event(delta), active.video);
                    }
                }
                ConsumerAction::ReleaseAllCurrentSession => {
                    self.release_pressed_input_keep_capture();
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod pointer_test;
