//! 独立沉浸全屏窗口的两阶段退役协调、单实例意图收敛、异步退出窗口与受管控制句柄接线（S4 / §5.4 / R01）。

use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_render_win::panel::{
    take_registration_missing, PanelSurfaceState, RecoveryStage, RenderTargetKind, SurfaceFailure,
};
use rc_render_win::{RenderControl, SurfaceTarget};
use windows::core::Result;

use crate::ui::immersive_window::ImmersiveWindow;

/// 渲染端释放独立全屏 HWND 交换链的异步等待上限（超时不阻塞，区分运行期停用与退出期异常收尾）。
pub(crate) const IMMERSIVE_RETIRE_TIMEOUT: Duration = Duration::from_millis(500);

/// 正在等待渲染端确认释放最后一个交换链引用的退役独立窗口（此时输入/钩子/光标锁已停用且 HWND 已隐藏）。
pub(crate) struct RetiringImmersive {
    window: ImmersiveWindow,
    target_gen: u64,
    surface_state: Option<Arc<PanelSurfaceState>>,
    started_at: Instant,
    /// 超时仍未收到释放确认：保持隐藏并禁止再次进入独立模式，但允许原窗继续操作与退出。
    release_timed_out: bool,
}

impl RetiringImmersive {
    fn is_released(&self, session_alive: bool) -> bool {
        let Some(state) = self.surface_state.as_ref() else {
            return true;
        };
        if state.is_hwnd_released(self.target_gen) {
            return true;
        }
        // 会话已彻底断开且本表面再无任何渲染器持有者时，确认没有残留交换链引用
        !session_alive && !state.has_any_holder()
    }
}

/// 纯逻辑退役判定动作（便于虚拟时钟外置单测覆盖 §5.4 全部场景）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetirePollOutcome {
    /// 仍在等待渲染端释放。
    StillWaiting,
    /// 渲染端已确认释放，应销毁旧 HWND，并附带待重放的最新全屏意图与是否完成退出。
    DestroyAndProceed {
        reenter_fullscreen: bool,
        complete_quit: bool,
    },
    /// 正常会话下超过等待期限：保持隐藏、记一次告警并拒绝再次进入独立模式。
    TimedOutInSession,
    /// 异步退出流程超过等待期限：转入异常收尾路径（不强毁未确认 HWND），结束消息循环。
    TimedOutDuringQuit,
}

/// 独立全屏两阶段退役与退出协调状态机（可独立于 Win32 HWND 完整测试）。
#[derive(Debug, Default)]
pub(crate) struct ImmersiveCoordinator {
    /// 退役进行期间若用户反复切换全屏，只保留最后一次意图（§5.4.1）。
    pending_fullscreen_intent: Option<bool>,
    /// 正常关闭/托盘退出/GUI 退出消息启动的异步退出截止时刻。
    pending_quit_deadline: Option<Instant>,
    /// 防止对同一 `RegistrationMissing` 重复弹窗。
    last_missing_chain: usize,
}

impl ImmersiveCoordinator {
    pub(crate) fn set_pending_intent(&mut self, want_fullscreen: bool) {
        self.pending_fullscreen_intent = Some(want_fullscreen);
    }

    pub(crate) fn clear_pending_intent(&mut self) {
        self.pending_fullscreen_intent = None;
    }

    pub(crate) fn begin_async_quit(&mut self, now: Instant) {
        self.pending_fullscreen_intent = None;
        if self.pending_quit_deadline.is_none() {
            self.pending_quit_deadline = Some(now + IMMERSIVE_RETIRE_TIMEOUT);
        }
    }

    pub(crate) fn is_quitting(&self) -> bool {
        self.pending_quit_deadline.is_some()
    }

    /// 根据释放状态、经过时长与退出标记给出本拍确定性动作。
    pub(crate) fn evaluate_retire(
        &mut self,
        released: bool,
        already_timed_out: bool,
        elapsed: Duration,
        now: Instant,
    ) -> RetirePollOutcome {
        if released {
            let complete_quit = self.pending_quit_deadline.take().is_some();
            let reenter_fullscreen =
                !complete_quit && self.pending_fullscreen_intent.take() == Some(true);
            return RetirePollOutcome::DestroyAndProceed {
                reenter_fullscreen,
                complete_quit,
            };
        }
        if let Some(deadline) = self.pending_quit_deadline {
            if now >= deadline {
                self.pending_quit_deadline = None;
                self.pending_fullscreen_intent = None;
                return RetirePollOutcome::TimedOutDuringQuit;
            }
            return RetirePollOutcome::StillWaiting;
        }
        if !already_timed_out && elapsed >= IMMERSIVE_RETIRE_TIMEOUT {
            self.pending_fullscreen_intent = None;
            return RetirePollOutcome::TimedOutInSession;
        }
        RetirePollOutcome::StillWaiting
    }
}

impl crate::app::App {
    /// 获取当前受管桌面面板专属的渲染控制句柄（彻底隔离单应用镜像与离屏诊断，§5.1）。
    pub(crate) fn current_panel_render_control(&self) -> Option<Arc<RenderControl>> {
        self.ui_panel_surface
            .as_ref()
            .map(|h| Arc::clone(h.state().control()))
    }

    /// 同步 `shell` 的独立全屏退出守卫标志。
    pub(crate) fn sync_immersive_exit_guard(&self) {
        let active = self.immersive_window.is_some() || self.retiring_immersive.is_some();
        crate::ui::shell::set_immersive_exit_guard(active);
    }

    /// 将当前活跃的 `ImmersiveWindow` 转入两阶段退役：
    /// 第 1 步立即停用输入/钩子/光标锁并隐藏；第 2 步待渲染端确认释放后再销毁 HWND。
    pub(crate) fn start_retiring_active_immersive(&mut self, request_panel_retarget: bool) {
        let Some(mut imm) = self.immersive_window.take() else {
            return;
        };
        let target_gen = imm.target_gen();
        imm.stop_input_and_hide();

        let surface_state = self
            .ui_panel_surface
            .as_ref()
            .map(|h| Arc::clone(h.state()));
        if let Some(state) = surface_state.as_ref() {
            state.control().hud().set_visible(false);
            if request_panel_retarget {
                if let Some(raw) = self.session_panel_raw {
                    state.request_retarget(SurfaceTarget::Panel(raw));
                }
            } else {
                state.clear_pending_retarget();
            }
            let _ = state.redrive_pending_rebind();
        }

        let session_alive = self.session.is_some();
        let ret = RetiringImmersive {
            window: imm,
            target_gen,
            surface_state,
            started_at: Instant::now(),
            release_timed_out: false,
        };
        if ret.is_released(session_alive) {
            ret.window.destroy_window();
        } else {
            // 单例保证：进入独立全屏前已阻止上一扇未退完时建新窗，此处槽位必为空；兜底防覆盖泄漏
            if let Some(prev) = self.retiring_immersive.replace(ret) {
                prev.window.abandon_without_destroy();
            }
        }
        self.sync_immersive_exit_guard();
        self.sync_pointer_context();
    }

    /// 响应主消息循环运行期间的正常关闭 / 托盘退出 / `GUI_QUIT_MSG`：先启动异步退役并断开会话，
    /// 由消息泵继续派发直到渲染端确认释放（或 500 ms 超时转异常收尾），不阻塞 UI。
    pub(crate) fn handle_pending_quit_request(&mut self) {
        if !crate::ui::shell::take_quit_requested() {
            return;
        }
        self.immersive_coord.begin_async_quit(Instant::now());
        self.release_pressed_input();
        self.start_retiring_active_immersive(false);
        if let Some(active) = self.session.take() {
            crate::biz::session::disconnect_and_detach(active.handle);
        }
        self.stage_sync.clear_session();
        self.sync_pointer_context();
        if self.retiring_immersive.is_none() {
            crate::ui::shell::complete_quit();
        }
    }

    /// 每拍驱动退役窗口销毁、最新全屏意图重放、异步退出收尾以及受管面板注册失败告警。
    pub(crate) fn poll_immersive_retirement(&mut self) -> Result<()> {
        // 检查是否发生受管桌面面板查表失败（防止 core 回退 fake 掩盖初始化错误，§5.1 / §5.3）
        if let Some(missing_chain) = take_registration_missing() {
            if missing_chain != self.immersive_coord.last_missing_chain {
                self.immersive_coord.last_missing_chain = missing_chain;
                if let Some(ui_handle) = self.ui_panel_surface.as_ref() {
                    ui_handle.state().record_failure(SurfaceFailure {
                        stage: RecoveryStage::RegistrationMissing,
                        hresult: 0,
                        fatal: true,
                    });
                }
                tracing::error!(
                    "[render-ui] 受管桌面面板查表失败 (chain=0x{missing_chain:x})，拒绝按 fake 渲染假定成功"
                );
                let _ = self.show_session_toast("画面渲染初始化失败，请重新连接");
            }
        }

        // B6：若当前活跃的独立沉浸 HWND 在渲染线程被拒绝/创建失败（已标记 released），
        // 立刻退出独立全屏并恢复原面板窗口可见性与输入（§5.3），绝不让用户停在黑屏弹窗上
        let active_hwnd_rejected = self.immersive_window.as_ref().and_then(|imm| {
            let tgen = imm.target_gen();
            self.ui_panel_surface
                .as_ref()
                .is_some_and(|h| h.state().is_hwnd_released(tgen))
                .then_some(tgen)
        });
        if let Some(tgen) = active_hwnd_rejected {
            tracing::warn!(
                "[render-ui] 独立全屏 HWND (target_gen={tgen}) 渲染目标切换失败，已自动恢复原窗口"
            );
            self.fullscreen = false;
            self.leave_immersive_fullscreen();
            let _ = self.sync_session_window_buttons();
            let _ = self.sync_quality_menu();
            let _ = self.show_session_toast("独立全屏初始化失败，已恢复普通窗口");
        }

        let Some(ret) = self.retiring_immersive.as_mut() else {
            if self.immersive_coord.is_quitting() {
                self.immersive_coord.pending_quit_deadline = None;
                crate::ui::shell::complete_quit();
            }
            self.sync_immersive_exit_guard();
            return Ok(());
        };

        let now = Instant::now();
        let released = ret.is_released(self.session.is_some());
        let outcome = self.immersive_coord.evaluate_retire(
            released,
            ret.release_timed_out,
            ret.started_at.elapsed(),
            now,
        );

        match outcome {
            RetirePollOutcome::StillWaiting => {}
            RetirePollOutcome::DestroyAndProceed {
                reenter_fullscreen,
                complete_quit,
            } => {
                if let Some(done) = self.retiring_immersive.take() {
                    let cur_gen = self
                        .ui_panel_surface
                        .as_ref()
                        .map(|h| h.state().surface_gen());
                    if let Some(state) = done.surface_state.as_ref() {
                        if cur_gen != Some(state.surface_gen()) {
                            state.set_ui_waker(None);
                        }
                    }
                    done.window.destroy_window();
                }
                self.sync_immersive_exit_guard();
                if complete_quit {
                    crate::ui::shell::complete_quit();
                    return Ok(());
                }
                if reenter_fullscreen && self.session.is_some() {
                    self.fullscreen = true;
                    self.sync_fullscreen_chrome();
                    let _ = self.sync_session_window_buttons();
                    let _ = self.sync_quality_menu();
                } else if reenter_fullscreen {
                    self.fullscreen = false;
                    let _ = self.sync_session_window_buttons();
                    let _ = self.sync_quality_menu();
                }
            }
            RetirePollOutcome::TimedOutInSession => {
                ret.release_timed_out = true;
                let target_gen = ret.target_gen;
                let host_fs = self
                    .session_host
                    .as_ref()
                    .is_some_and(|h| h.is_fullscreen());
                if self.immersive_window.is_none() && !host_fs && self.fullscreen {
                    self.fullscreen = false;
                    let _ = self.sync_session_window_buttons();
                    let _ = self.sync_quality_menu();
                }
                tracing::warn!(
                    "[render-ui] 独立全屏 HWND (target_gen={}) 超过 {:?} 未收到释放确认，保持隐藏并暂停重入独立全屏",
                    target_gen,
                    IMMERSIVE_RETIRE_TIMEOUT
                );
            }
            RetirePollOutcome::TimedOutDuringQuit => {
                if let Some(stuck) = self.retiring_immersive.take() {
                    tracing::warn!(
                        "[render-ui] 退出等待独立全屏 HWND (target_gen={}) 释放超时，交由进程终止回收",
                        stuck.target_gen
                    );
                    stuck.window.abandon_without_destroy();
                }
                self.sync_immersive_exit_guard();
                crate::ui::shell::complete_quit();
            }
        }
        Ok(())
    }

    /// 供 `sync_fullscreen_chrome` 在独立全屏入口前判定：若上一扇仍在退役，只记最后意图并阻止并发建窗（§5.4.1）。
    pub(crate) fn defer_fullscreen_if_retiring(&mut self, want_fullscreen: bool) -> bool {
        let Some(ret) = self.retiring_immersive.as_ref() else {
            return false;
        };
        if ret.release_timed_out {
            // 上一扇释放超时仍滞留：拒绝再进独立模式，让调用方回退原窗全屏或维持窗口态
            self.immersive_coord.clear_pending_intent();
            return false;
        }
        self.immersive_coord.set_pending_intent(want_fullscreen);
        true
    }

    /// 供 `sync_fullscreen_chrome` 判断当前是否因上一扇滞留超时而禁止新建独立 HWND。
    pub(crate) fn is_immersive_blocked_by_stuck_retire(&self) -> bool {
        self.retiring_immersive
            .as_ref()
            .is_some_and(|r| r.release_timed_out)
    }

    /// 消息泵已经退出后（`main.rs:164` → `app.shutdown()`）的幂等收尾：
    /// 不再等待渲染锁、消息或定时器；已确认释放的 HWND 正常销毁，未确认者仅停输入与隐藏交系统回收（§5.4.3）。
    pub(crate) fn finalize_immersive_after_pump_exit(&mut self) {
        self.immersive_coord.clear_pending_intent();
        let session_alive = self.session.is_some();
        if let Some(mut imm) = self.immersive_window.take() {
            let target_gen = imm.target_gen();
            imm.stop_input_and_hide();
            let released = self.ui_panel_surface.as_ref().is_none_or(|h| {
                h.state().is_hwnd_released(target_gen)
                    || (!session_alive && !h.state().has_any_holder())
            });
            if released {
                imm.destroy_window();
            } else {
                imm.abandon_without_destroy();
            }
        }
        if let Some(ret) = self.retiring_immersive.take() {
            if ret.is_released(session_alive) {
                ret.window.destroy_window();
            } else {
                ret.window.abandon_without_destroy();
            }
        }
        if let Some(ui_handle) = self.ui_panel_surface.as_ref() {
            ui_handle.state().set_ui_waker(None);
            ui_handle.state().clear_pending_retarget();
            ui_handle.state().control().hud().set_visible(false);
        }
        self.sync_immersive_exit_guard();
        self.sync_pointer_context();
    }

    /// 切换目标并下发 `SurfaceTarget::Hwnd` 时登记 `target_gen` 供两阶段退役核对。
    pub(crate) fn begin_immersive_target_gen(&mut self) -> u64 {
        self.stage_sync.switch_target(RenderTargetKind::Hwnd);
        self.stage_sync.target_gen()
    }
}

#[cfg(test)]
#[path = "immersive_test.rs"]
mod tests;
