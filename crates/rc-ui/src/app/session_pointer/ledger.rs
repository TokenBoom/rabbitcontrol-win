//! 面板指针捕获、按键账本与消费端代次过滤纯状态机（零 XAML/Win32 依赖，覆盖 §3.5–3.6、§4.2、R02、R06、R10）。

use rc_render_win::panel::{
    can_fast_resume_input, CommittedPanelSnapshot, FastResumeInput, PanelGeometry,
    PanelSurfaceState, RenderTargetKind,
};

use crate::app::session_geometry::normalize_pointer_with_geometry;

/// 输入目标代次标签：在事件入队时快照，用于隔离跨会话、跨窗口、跨表面、跨目标、切屏与切流后的延迟事件（R02）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct InputTargetStamp {
    pub(crate) session_gen: u64,
    pub(crate) window_gen: u64,
    pub(crate) surface_gen: u64,
    pub(crate) target_gen: u64,
    pub(crate) stream_gen: u64,
}

impl InputTargetStamp {
    pub(crate) fn is_valid_session(self) -> bool {
        self.session_gen != 0 && self.window_gen != 0 && self.target_gen != 0
    }
}

/// 已确认显示几何的输入快照：事件入队时绑定，消费端严格使用入队几何而非队列排空时的新几何（§4.2）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct InputStamp {
    pub(crate) target: InputTargetStamp,
    pub(crate) renderer_id: u64,
    pub(crate) committed_stream_gen: u64,
    pub(crate) geom_version: u64,
    pub(crate) geom: PanelGeometry,
    pub(crate) video: (u32, u32),
}

/// 指针取消 / 捕获丢失时从捕获账本中取出的待结清按压项（按 `press_seq` 精确去重，不误放新一轮按键）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CanceledPress {
    pub(crate) press_seq: u64,
    pub(crate) button: u8,
    pub(crate) target: InputTargetStamp,
}

/// UI 线程同步维护的当前会话输入只读快照（XAML 事件回调与 `App::dispatch` 共用，绝不跨调用持锁）。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SharedInputContext {
    pub(crate) target: InputTargetStamp,
    pub(crate) controlling: bool,
    pub(crate) immersive_active: bool,
    pub(crate) video: Option<(u32, u32)>,
    pub(crate) desired_version: u64,
    pub(crate) committed: Option<CommittedPanelSnapshot>,
}

impl SharedInputContext {
    /// 当面板布局无脏标记时，直接核对当前已提交快照是否与活动会话/目标/视频一致，返回可用于入队的 [`InputStamp`]。
    pub(crate) fn committed_input_stamp(&self) -> Option<InputStamp> {
        if !self.controlling || self.immersive_active || !self.target.is_valid_session() {
            return None;
        }
        let video = self.video.filter(|&(w, h)| w > 0 && h > 0)?;
        let committed = self.committed?;
        if committed.target_kind != RenderTargetKind::Panel
            || committed.surface_gen != self.target.surface_gen
            || committed.window_gen != self.target.window_gen
            || committed.target_gen != self.target.target_gen
            || committed.video_size != video
        {
            return None;
        }
        if self.desired_version > committed.version {
            return None;
        }
        let geom = committed.panel_geometry()?;
        Some(InputStamp {
            target: self.target,
            renderer_id: committed.renderer_id,
            committed_stream_gen: committed.stream_gen,
            geom_version: committed.version,
            geom,
            video,
        })
    }

    /// R10 同步复核：布局存在待处理通知且首次按下/滚轮先到时，用刚采到的面板几何、表面状态与
    /// 失效序号检查全部 10 项条件；仅全部满足时沿用原提交快照并接受本次输入。
    pub(crate) fn evaluate_fast_resume(
        &self,
        live_sample: Option<PanelGeometry>,
        surface: Option<&PanelSurfaceState>,
        invalidation_unchanged: bool,
    ) -> Option<InputStamp> {
        if !self.controlling || self.immersive_active || !self.target.is_valid_session() {
            return None;
        }
        let committed_from_surface = surface.and_then(|s| s.committed());
        let committed = committed_from_surface.or(self.committed);
        let live_geom = live_sample;
        let expected_video = self.video.filter(|&(w, h)| w > 0 && h > 0);

        let identity_matches = committed.is_some_and(|c| {
            c.target_kind == RenderTargetKind::Panel
                && c.surface_gen == self.target.surface_gen
                && c.window_gen == self.target.window_gen
                && c.target_gen == self.target.target_gen
        });
        let video_matches = match (committed, expected_video) {
            (Some(c), Some(v)) => c.video_size == v,
            _ => false,
        };
        let (scale_matches, size_matches) = match (committed, live_geom) {
            (Some(c), Some(g)) => (
                c.scale_x.to_bits() == g.scale_x.to_bits()
                    && c.scale_y.to_bits() == g.scale_y.to_bits(),
                c.physical_size == g.physical_size,
            ),
            _ => (false, false),
        };
        let no_inflight_update = committed.is_some_and(|c| {
            let desired_ok = self.desired_version <= c.version;
            let surface_desired_ok = surface
                .and_then(|s| s.desired())
                .is_none_or(|d| d.target_gen == c.target_gen && d.version <= c.version);
            desired_ok && surface_desired_ok
        });
        let no_pending_rebind =
            surface.is_some_and(|s| !s.needs_rebind() && !s.is_rebind_in_flight());
        let no_recovery_task = surface.is_some_and(|s| s.failure().is_none());

        let allowed = can_fast_resume_input(FastResumeInput {
            panel_visible_and_valid: live_geom.is_some(),
            identity_matches,
            video_matches,
            scale_matches,
            size_matches,
            has_presented: committed.is_some(),
            no_inflight_update,
            no_pending_rebind,
            no_recovery_task,
            no_newer_invalidation: invalidation_unchanged,
        });
        if !allowed {
            return None;
        }
        let c = committed?;
        let geom = c.panel_geometry()?;
        Some(InputStamp {
            target: self.target,
            renderer_id: c.renderer_id,
            committed_stream_gen: c.stream_gen,
            geom_version: c.version,
            geom,
            video: c.video_size,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum CapturePhase {
    #[default]
    Idle,
    Capturing {
        pointer_id: u32,
        capture_seq: u64,
    },
    Captured {
        pointer_id: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct QueuedPress {
    press_seq: u64,
    pointer_id: u32,
    button: u8,
    target: InputTargetStamp,
}

/// 准备捕获动作判定结果（锁内决定，锁外调用 `CapturePointer`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureBeginAction {
    /// 同一指针已持有有效捕获：可直接登记按键，无需重复 `CapturePointer`。
    AlreadyCaptured,
    /// 需要锁外调用 `CapturePointer(&pointer)`，返回后以 `capture_seq` 收尾。
    NeedCapture { capture_seq: u64 },
    /// 另一指针正持有捕获：忽略本次按下。
    RejectOtherPointer,
}

/// `CapturePointer` 返回后收尾判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureFinishAction {
    /// 捕获有效：允许为本次按下分配 `press_seq` 并入队。
    Ready,
    /// `CapturePointer` 返回了 true，但捕获期间发生重入取消：须在锁外释放捕获，严禁入队按下。
    ReleaseStaleCapture,
    /// 捕获失败或已被同指针更新捕获接管：严禁入队按下或补松开。
    Abort,
}

/// 正常松开时在账本中的登记结果（先登记与入队，再决定是否按指针归还捕获）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ReleasePlan {
    /// 匹配到的原始 `press_seq`（若该键从未成功捕获/登记则为 `None`）。
    pub(crate) press_seq: Option<u64>,
    /// 本次松开后是否已经没有其他键按住、应当在锁外归还本指针的捕获。
    pub(crate) release_capture: bool,
}

/// XAML 事件侧指针捕获与已排队按压账本（R06：区分「已捕获」与「已排队」，确保捕获失败零按下、释放先记账再解捕获）。
#[derive(Debug, Default)]
pub(crate) struct PointerCaptureLedger {
    next_capture_seq: u64,
    next_press_seq: u64,
    capture: CapturePhase,
    queued_presses: Vec<QueuedPress>,
}

impl PointerCaptureLedger {
    pub(crate) fn begin_capture(&mut self, pointer_id: u32) -> CaptureBeginAction {
        match self.capture {
            CapturePhase::Captured { pointer_id: pid } => {
                if pid == pointer_id {
                    CaptureBeginAction::AlreadyCaptured
                } else {
                    CaptureBeginAction::RejectOtherPointer
                }
            }
            CapturePhase::Capturing {
                pointer_id: pid, ..
            } if pid != pointer_id => CaptureBeginAction::RejectOtherPointer,
            CapturePhase::Idle | CapturePhase::Capturing { .. } => {
                self.next_capture_seq = self.next_capture_seq.wrapping_add(1).max(1);
                let capture_seq = self.next_capture_seq;
                self.capture = CapturePhase::Capturing {
                    pointer_id,
                    capture_seq,
                };
                CaptureBeginAction::NeedCapture { capture_seq }
            }
        }
    }

    pub(crate) fn finish_capture(
        &mut self,
        pointer_id: u32,
        capture_seq: u64,
        capture_ok: bool,
    ) -> CaptureFinishAction {
        let still_matching = self.capture
            == CapturePhase::Capturing {
                pointer_id,
                capture_seq,
            };
        if !still_matching {
            let owned_by_same = matches!(
                self.capture,
                CapturePhase::Capturing { pointer_id: pid, .. }
                    | CapturePhase::Captured { pointer_id: pid, .. }
                    if pid == pointer_id
            );
            return if capture_ok && !owned_by_same {
                CaptureFinishAction::ReleaseStaleCapture
            } else {
                CaptureFinishAction::Abort
            };
        }
        if !capture_ok {
            self.capture = CapturePhase::Idle;
            return CaptureFinishAction::Abort;
        }
        self.capture = CapturePhase::Captured { pointer_id };
        CaptureFinishAction::Ready
    }

    /// 捕获已确认且输入几何有效时，为本次按下分配全局唯一 `press_seq` 并入账。
    pub(crate) fn register_queued_press(
        &mut self,
        pointer_id: u32,
        button: u8,
        target: InputTargetStamp,
    ) -> Option<u64> {
        let captured_matches = matches!(
            self.capture,
            CapturePhase::Captured {
                pointer_id: pid, ..
            } if pid == pointer_id
        );
        if !captured_matches {
            return None;
        }
        // 同一 (pointer_id, button) 仍在按住时绝不覆盖其原始 press_seq（防 XButton 孤立旧按压）
        if self
            .queued_presses
            .iter()
            .any(|p| p.pointer_id == pointer_id && p.button == button)
        {
            return None;
        }
        self.next_press_seq = self.next_press_seq.wrapping_add(1).max(1);
        let press_seq = self.next_press_seq;
        self.queued_presses.push(QueuedPress {
            press_seq,
            pointer_id,
            button,
            target,
        });
        Some(press_seq)
    }

    /// 若捕获成功但 R10 复核/几何未就绪导致本次按下被丢弃，当本指针没有任何仍按住的键时应释放捕获。
    pub(crate) fn release_capture_if_no_queued_presses(&mut self, pointer_id: u32) -> bool {
        let has_any = self
            .queued_presses
            .iter()
            .any(|p| p.pointer_id == pointer_id);
        if !has_any
            && matches!(
                self.capture,
                CapturePhase::Captured {
                    pointer_id: pid, ..
                } if pid == pointer_id
            )
        {
            self.capture = CapturePhase::Idle;
            true
        } else {
            false
        }
    }

    /// 正常松开：先按 `(pointer_id, button)` 取出 `press_seq` 记账完成；
    /// 仅当该指针再无其他键按住（账本为空且系统按键位无其他键按下）时清空捕获并要求锁外归还捕获（R06）。
    pub(crate) fn begin_release(
        &mut self,
        pointer_id: u32,
        button: u8,
        any_other_button_held: bool,
    ) -> ReleasePlan {
        let pos = self
            .queued_presses
            .iter()
            .position(|p| p.pointer_id == pointer_id && p.button == button);
        let press_seq = pos.map(|idx| self.queued_presses.remove(idx).press_seq);
        let still_open = self
            .queued_presses
            .iter()
            .any(|p| p.pointer_id == pointer_id);
        let owns_capture = matches!(
            self.capture,
            CapturePhase::Captured {
                pointer_id: pid, ..
            } | CapturePhase::Capturing {
                pointer_id: pid, ..
            } if pid == pointer_id
        );
        let release_capture = owns_capture && !still_open && !any_other_button_held;
        if release_capture {
            self.capture = CapturePhase::Idle;
        }
        ReleasePlan {
            press_seq,
            release_capture,
        }
    }

    /// `PointerCanceled` / `PointerCaptureLost` 幂等清理：仅取出尚未正常松开的按压记录。
    /// 若正常松开已先走 `begin_release`，此处返回空列表，杜绝同步 `PointerCaptureLost` 多发松开（R06）。
    pub(crate) fn take_canceled_presses(&mut self, pointer_id: Option<u32>) -> Vec<CanceledPress> {
        let mut out = Vec::new();
        match pointer_id {
            Some(pid) => {
                if matches!(
                    self.capture,
                    CapturePhase::Capturing {
                        pointer_id: cur, ..
                    } | CapturePhase::Captured {
                        pointer_id: cur, ..
                    } if cur == pid
                ) {
                    self.capture = CapturePhase::Idle;
                }
                let mut i = 0;
                while i < self.queued_presses.len() {
                    if self.queued_presses[i].pointer_id == pid {
                        let removed = self.queued_presses.remove(i);
                        out.push(CanceledPress {
                            press_seq: removed.press_seq,
                            button: removed.button,
                            target: removed.target,
                        });
                    } else {
                        i += 1;
                    }
                }
            }
            None => {
                self.capture = CapturePhase::Idle;
                for removed in self.queued_presses.drain(..) {
                    out.push(CanceledPress {
                        press_seq: removed.press_seq,
                        button: removed.button,
                        target: removed.target,
                    });
                }
            }
        }
        out
    }
}

/// 消费端实际已转发给远端的鼠标按压记录。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SentPress {
    press_seq: u64,
    button: u8,
    target: InputTargetStamp,
}

/// 消费端纯输出指令（与真实 `SessionHandle` 解耦，便于无会话全覆盖单测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConsumerAction {
    MouseMove { x: u16, y: u16 },
    MouseButton { button: u8, pressed: bool },
    Wheel { delta: i32 },
    ReleaseAllCurrentSession,
}

/// 消费端按键发送账本与代次过滤器（严格保证：每次已转发按下恰有一次释放，旧代次事件全拒收）。
#[derive(Debug, Default)]
pub(crate) struct ConsumerInputLedger {
    sent_presses: Vec<SentPress>,
}

impl ConsumerInputLedger {
    fn stamp_matches_current(stamp: InputStamp, ctx: &SharedInputContext) -> bool {
        let Some(current) = ctx.committed_input_stamp() else {
            return false;
        };
        stamp.target == current.target
            && stamp.renderer_id == current.renderer_id
            && stamp.committed_stream_gen == current.committed_stream_gen
            && stamp.geom_version == current.geom_version
            && stamp.geom.exact_eq(current.geom)
            && stamp.video == current.video
    }

    pub(crate) fn handle_move(
        &mut self,
        stamp: Option<InputStamp>,
        x: f64,
        y: f64,
        ctx: &SharedInputContext,
    ) -> Vec<ConsumerAction> {
        let Some(stamp) = stamp else {
            return Vec::new();
        };
        if !Self::stamp_matches_current(stamp, ctx) {
            return Vec::new();
        }
        let Some((nx, ny)) = normalize_pointer_with_geometry(x, y, stamp.geom, Some(stamp.video))
        else {
            return Vec::new();
        };
        vec![ConsumerAction::MouseMove { x: nx, y: ny }]
    }

    pub(crate) fn handle_wheel(
        &mut self,
        stamp: Option<InputStamp>,
        delta: i32,
        ctx: &SharedInputContext,
    ) -> Vec<ConsumerAction> {
        let Some(stamp) = stamp else {
            return Vec::new();
        };
        if !Self::stamp_matches_current(stamp, ctx) {
            return Vec::new();
        }
        vec![ConsumerAction::Wheel { delta }]
    }

    pub(crate) fn handle_button_down(
        &mut self,
        stamp: Option<InputStamp>,
        press_seq: u64,
        x: f64,
        y: f64,
        button: u8,
        ctx: &SharedInputContext,
    ) -> Vec<ConsumerAction> {
        let Some(stamp) = stamp else {
            return Vec::new();
        };
        if !Self::stamp_matches_current(stamp, ctx) {
            return Vec::new();
        }
        let Some((nx, ny)) = normalize_pointer_with_geometry(x, y, stamp.geom, Some(stamp.video))
        else {
            return Vec::new();
        };
        // 避免同 press_seq 重复记账
        if !self.sent_presses.iter().any(|p| p.press_seq == press_seq) {
            self.sent_presses.push(SentPress {
                press_seq,
                button,
                target: stamp.target,
            });
        }
        vec![
            ConsumerAction::MouseMove { x: nx, y: ny },
            ConsumerAction::MouseButton {
                button,
                pressed: true,
            },
        ]
    }

    /// 处理松开事件：仅对曾实际发送的同次 `press_seq` 发送一次松开；
    /// 几何已变/待定时不补发可能错位的 `MouseMove`，直接补发成对 `MouseButton { pressed: false }`（§4.2）。
    pub(crate) fn handle_button_up(
        &mut self,
        stamp: Option<InputStamp>,
        press_seq: Option<u64>,
        x: f64,
        y: f64,
        button: u8,
        ctx: &SharedInputContext,
    ) -> Vec<ConsumerAction> {
        let Some(press_seq) = press_seq else {
            return Vec::new();
        };
        let Some(idx) = self
            .sent_presses
            .iter()
            .position(|p| p.press_seq == press_seq && p.button == button)
        else {
            return Vec::new();
        };
        let sent = self.sent_presses.remove(idx);
        // 换会话/换窗/换表面/换目标/切屏/切观看权限后旧代次已统一释放，新代次拒收迟到松开（R02）
        if sent.target != ctx.target {
            return Vec::new();
        }
        let mut actions = Vec::with_capacity(2);
        if let Some(stamp) = stamp {
            if Self::stamp_matches_current(stamp, ctx) {
                if let Some((nx, ny)) =
                    normalize_pointer_with_geometry(x, y, stamp.geom, Some(stamp.video))
                {
                    actions.push(ConsumerAction::MouseMove { x: nx, y: ny });
                }
            }
        }
        actions.push(ConsumerAction::MouseButton {
            button,
            pressed: false,
        });
        actions
    }

    /// 指针取消 / 捕获丢失：仅释放仍在 `sent_presses` 且属于当前会话的对应 `press_seq`，绝不误放新一轮按压或键盘修饰键。
    pub(crate) fn handle_cancel_presses(
        &mut self,
        presses: &[CanceledPress],
        ctx: &SharedInputContext,
    ) -> Vec<ConsumerAction> {
        let mut actions = Vec::new();
        for cancel in presses {
            if let Some(idx) = self
                .sent_presses
                .iter()
                .position(|p| p.press_seq == cancel.press_seq && p.button == cancel.button)
            {
                let sent = self.sent_presses.remove(idx);
                if cancel.target == ctx.target && sent.target == ctx.target {
                    actions.push(ConsumerAction::MouseButton {
                        button: cancel.button,
                        pressed: false,
                    });
                }
            }
        }
        actions
    }

    /// 舞台/焦点宿主失焦：仅当完整 `target`（含会话/窗口/表面/目标/流代次）匹配当前代次时才执行全释放（R02）。
    /// 先把账本中尚未松开的面板鼠标键显式转成 `MouseButton { pressed: false }`，再触发键盘/全屏按钮兜底释放。
    pub(crate) fn handle_release_all(
        &mut self,
        target: InputTargetStamp,
        ctx: &SharedInputContext,
    ) -> Vec<ConsumerAction> {
        if !ctx.target.is_valid_session() || ctx.immersive_active || target != ctx.target {
            return Vec::new();
        }
        let mut actions: Vec<ConsumerAction> = self
            .drain_sent_buttons()
            .into_iter()
            .map(|button| ConsumerAction::MouseButton {
                button,
                pressed: false,
            })
            .collect();
        actions.push(ConsumerAction::ReleaseAllCurrentSession);
        actions
    }

    /// 会话切换、目标切换、观看权限切换或断开前调用：取出所有仍按住的按钮编号以便在旧句柄仍有效时统一释放。
    pub(crate) fn drain_sent_buttons(&mut self) -> Vec<u8> {
        let mut buttons = Vec::new();
        for sent in self.sent_presses.drain(..) {
            if !buttons.contains(&sent.button) {
                buttons.push(sent.button);
            }
        }
        buttons
    }
}
