//! 物理防窥隐私幕布纯逻辑决策与状态迁移（零 `unsafe`、跨平台确定性可测）。
//!
//! 隔离所有无 Win32 FFI 依赖的入口门控、采集排除亲和性校验与延迟激活/有界重试状态机，
//! 供 `privacy_curtain` UI 线程调用并由 `privacy_curtain_tests.rs` 全路径单测覆盖。

const MIN_EXCLUDE_CAPTURE_MAJOR: u32 = 10;
const MIN_EXCLUDE_CAPTURE_BUILD: u32 = 19041;

/// 待激活/解锁恢复轮询节拍（毫秒，仅在待激活或 WTS 注册失败兜底期启用，稳态 0 Hz）。
pub(crate) const DEFERRED_ARM_POLL_MS: u32 = 250;
/// 已解锁态遇 `NoPhysicalMonitors` 的有界重试拍数（20 × 250 ms = 5 s；耗尽后停表但保 `visual` 交由 `WM_DISPLAYCHANGE`）。
pub(crate) const MAX_UNLOCK_NO_MONITOR_TICKS: u32 = 20;
/// 解锁/拓扑恢复路径遇已解锁 `Win32` 错误的有界重试拍数（8 × 250 ms = 2 s；耗尽后严格 fail-closed）。
pub(crate) const MAX_UNLOCK_WIN32_RETRY_TICKS: u32 = 8;

/// `set_privacy_curtain` 入口门控判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CurtainEntryAction {
    /// `mode` 为 `"off"` 或空串：幂等清理并返回 `Ok(())`。
    ClearAndOk,
    /// OS 版本低于 Windows 10 2004（Build 19041）：严格 fail-closed 清理并返回 `Err`。
    UnsupportedOs,
    /// `--prelogin` 登录前受限代理（且 OS 已支持）：严守零窗口边界不建窗，清理并返回 `Ok(())`。
    PreloginNoWindowOk,
    /// 正常用户态会话：派发至专属 UI 线程状态机处理。
    DispatchToUiThread,
}

/// 建窗同步失败分类：区分「暂无物理显示器」与「Win32/亲和性系统失败」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ApplyError {
    /// 未检测到任何非虚拟物理显示器（如锁屏熄屏、DP 休眠断连或纯虚拟屏无头主机）。
    NoPhysicalMonitors,
    /// Win32 建窗、不透明度或 `SetWindowDisplayAffinity` 失败。
    Win32(String),
}

/// 显式 `CurtainCmd::Apply` 失败时的决策动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExplicitApplyFailureAction {
    /// 清旧窗、保留 `visual`、置待激活态并启动 `TIMER_DEFERRED_ARM`，对外返回 `Ok(())`。
    DeferOk,
    /// 已解锁桌面下真实 Win32 失败：严格 fail-closed，停机并对外返回 `Err(String)`。
    FailClosed(String),
}

/// 后台恢复触发源（区分一次性会话解锁、定时器拍次与显示拓扑变化）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackgroundRecoverySource {
    /// `WM_WTSSESSION_CHANGE`（`WTS_SESSION_UNLOCK | WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT`）。
    UnlockEvent,
    /// `WM_TIMER(TIMER_DEFERRED_ARM)` 250 ms 节拍。
    DeferredTimer,
    /// `WM_DISPLAYCHANGE`（120 ms 防抖后）。
    DisplayChange,
}

/// 后台恢复建窗失败时的决策动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackgroundRecoveryFailureAction {
    /// 清旧窗、保留 `visual`、置待激活态并确保 `TIMER_DEFERRED_ARM` 运行。
    DeferKeepTimer,
    /// 已解锁无物理屏重试耗尽（5 s）：清旧窗、停表回归 0 Hz，但保留 `visual` 交由后续 `WM_DISPLAYCHANGE` 热插拔自动覆盖。
    StopTimerKeepVisual,
    /// 已解锁 `Win32` 重试耗尽（2 s）：严格 fail-closed 清旧窗、清空 `visual`、停表并打告警。
    FailClosedClearVisual,
}

/// `TIMER_DEFERRED_ARM` 单拍触发时的决策动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CurtainTimerAction {
    /// 停表回归 0 Hz 稳态。
    StopTimer,
    /// 仍处于锁屏/UAC 安全桌面：静默等待（不建窗、不扣重试计数、不刷日志）。
    WaitLocked,
    /// WTS 通知注册失败兜底分支：已在锁屏期建好窗，刚解锁需补做一次亲和性校验与置顶重绘。
    ReinforceUnlocked,
    /// 已解锁且处于待激活态（或无窗）：尝试建窗展示。
    RetryCreateUnlocked,
}

/// 纯函数：判定 OS `(major, build)` 是否支持 `WDA_EXCLUDEFROMCAPTURE`（Windows 10 2004 / Build 19041+）。
pub(crate) fn os_supports_exclude_from_capture(version: Option<(u32, u32)>) -> bool {
    matches!(
        version,
        Some((major, build))
            if major > MIN_EXCLUDE_CAPTURE_MAJOR
                || (major == MIN_EXCLUDE_CAPTURE_MAJOR && build >= MIN_EXCLUDE_CAPTURE_BUILD)
    )
}

/// 纯函数：判定 `set_privacy_curtain` 的入口流向。
///
/// 校验顺序严格固定：`off` 清理 → OS 构建号门控（先于 `--prelogin`，确保旧系统永远 fail-closed）
/// → `--prelogin` 零窗口直通 `Ok(())` → 派发用户态 UI 线程。
pub(crate) fn decide_entry_action(
    mode: &str,
    os_version: Option<(u32, u32)>,
    is_prelogin: bool,
) -> CurtainEntryAction {
    let normalized = mode.trim();
    if normalized == "off" || normalized.is_empty() {
        return CurtainEntryAction::ClearAndOk;
    }
    if !os_supports_exclude_from_capture(os_version) {
        return CurtainEntryAction::UnsupportedOs;
    }
    if is_prelogin {
        return CurtainEntryAction::PreloginNoWindowOk;
    }
    CurtainEntryAction::DispatchToUiThread
}

/// 纯函数：校验 `GetWindowDisplayAffinity` 返回值是否精确等于 `WDA_EXCLUDEFROMCAPTURE`。
///
/// 必须使用精确判等（严禁按位与），防止 `WDA_MONITOR` (`0x1`) 被误判为 `WDA_EXCLUDEFROMCAPTURE` (`0x11`)。
pub(crate) fn is_exact_exclude_from_capture_affinity(actual: u32, expected: u32) -> bool {
    expected != 0 && actual == expected
}

/// 纯函数：锁屏且显示器已熄屏时直接跳过 Tier 1 建窗、短路进入 Tier 2 延迟激活态。
pub(crate) fn should_defer_before_create(locked: bool, display_asleep: bool) -> bool {
    locked && display_asleep
}

/// UI 线程独占的延迟激活与有界重试状态机（零锁、纯值类型）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CurtainArmState {
    /// 是否处于待激活/重试态（当前无有效展示窗口，需等待解锁、亮屏或 DWM 过渡完成）。
    pub(crate) deferred_pending: bool,
    /// 锁屏态 Tier 1 建窗成功但 WTS 通知注册失败时，标记解锁后需补做一次置顶重绘。
    pub(crate) needs_unlock_reinforce: bool,
    /// 已解锁后持续遭遇 `NoPhysicalMonitors` 的重试拍数。
    pub(crate) unlock_no_monitor_ticks: u32,
    /// 已解锁恢复路径遭遇瞬态 `Win32` 错误的重试拍数。
    pub(crate) unlock_win32_retry_ticks: u32,
}

impl CurtainArmState {
    /// 复位全部延迟激活与重试状态（停机或 fail-closed 清理时调用）。
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// 显式 `Apply` 命中「锁屏 + 熄屏」短路时进入待激活态。
    pub(crate) fn on_explicit_apply_deferred_asleep(&mut self) {
        self.deferred_pending = true;
        self.needs_unlock_reinforce = false;
        self.unlock_no_monitor_ticks = 0;
        self.unlock_win32_retry_ticks = 0;
    }

    /// 建窗或复用成功后的状态更新；返回是否需要继续运行 `TIMER_DEFERRED_ARM`。
    ///
    /// - 正常已解锁态或锁屏且 WTS 已注册：返回 `false`（停表保持 0 Hz）；
    /// - 锁屏且 WTS 通知注册失败：置 `needs_unlock_reinforce = true` 并返回 `true` 兜底。
    pub(crate) fn on_apply_success(&mut self, locked: bool, wts_registered: bool) -> bool {
        self.deferred_pending = false;
        self.unlock_no_monitor_ticks = 0;
        self.unlock_win32_retry_ticks = 0;
        if locked && !wts_registered {
            self.needs_unlock_reinforce = true;
            true
        } else {
            self.needs_unlock_reinforce = false;
            false
        }
    }

    /// 显式 `CurtainCmd::Apply` 建窗失败决策。
    pub(crate) fn on_explicit_apply_failure(
        &mut self,
        err: ApplyError,
        locked: bool,
    ) -> ExplicitApplyFailureAction {
        match err {
            ApplyError::NoPhysicalMonitors => {
                self.deferred_pending = true;
                self.needs_unlock_reinforce = false;
                self.unlock_no_monitor_ticks = 0;
                self.unlock_win32_retry_ticks = 0;
                ExplicitApplyFailureAction::DeferOk
            }
            ApplyError::Win32(_) if locked => {
                self.deferred_pending = true;
                self.needs_unlock_reinforce = false;
                self.unlock_no_monitor_ticks = 0;
                self.unlock_win32_retry_ticks = 0;
                ExplicitApplyFailureAction::DeferOk
            }
            ApplyError::Win32(msg) => {
                self.reset();
                ExplicitApplyFailureAction::FailClosed(msg)
            }
        }
    }

    /// 收到 WTS 会话解锁/控制台重连通知时重置有界重试窗口。
    pub(crate) fn on_session_unlock_event(&mut self) {
        self.unlock_no_monitor_ticks = 0;
        self.unlock_win32_retry_ticks = 0;
    }

    /// `TIMER_DEFERRED_ARM` 单拍触发决策。
    pub(crate) fn on_deferred_timer_tick(
        &self,
        has_visual: bool,
        has_windows: bool,
        locked: bool,
    ) -> CurtainTimerAction {
        if !has_visual {
            return CurtainTimerAction::StopTimer;
        }
        if !self.deferred_pending && !self.needs_unlock_reinforce && has_windows {
            return CurtainTimerAction::StopTimer;
        }
        if locked {
            return CurtainTimerAction::WaitLocked;
        }
        if !self.deferred_pending && self.needs_unlock_reinforce && has_windows {
            return CurtainTimerAction::ReinforceUnlocked;
        }
        CurtainTimerAction::RetryCreateUnlocked
    }

    /// 后台恢复（解锁事件 / 定时拍次 / 显示拓扑变化）建窗失败时的有界重试与 fail-closed 决策。
    pub(crate) fn on_background_recovery_failure(
        &mut self,
        err: &ApplyError,
        locked: bool,
        source: BackgroundRecoverySource,
    ) -> BackgroundRecoveryFailureAction {
        if locked {
            self.deferred_pending = true;
            self.needs_unlock_reinforce = false;
            return BackgroundRecoveryFailureAction::DeferKeepTimer;
        }
        match err {
            ApplyError::NoPhysicalMonitors => {
                self.deferred_pending = true;
                self.needs_unlock_reinforce = false;
                self.unlock_win32_retry_ticks = 0;
                match source {
                    BackgroundRecoverySource::UnlockEvent
                    | BackgroundRecoverySource::DisplayChange => {
                        self.unlock_no_monitor_ticks = 0;
                        BackgroundRecoveryFailureAction::DeferKeepTimer
                    }
                    BackgroundRecoverySource::DeferredTimer => {
                        self.unlock_no_monitor_ticks =
                            self.unlock_no_monitor_ticks.saturating_add(1);
                        if self.unlock_no_monitor_ticks >= MAX_UNLOCK_NO_MONITOR_TICKS {
                            BackgroundRecoveryFailureAction::StopTimerKeepVisual
                        } else {
                            BackgroundRecoveryFailureAction::DeferKeepTimer
                        }
                    }
                }
            }
            ApplyError::Win32(_) => {
                self.unlock_no_monitor_ticks = 0;
                self.needs_unlock_reinforce = false;
                match source {
                    BackgroundRecoverySource::UnlockEvent => {
                        self.deferred_pending = true;
                        self.unlock_win32_retry_ticks = 0;
                        BackgroundRecoveryFailureAction::DeferKeepTimer
                    }
                    BackgroundRecoverySource::DeferredTimer
                    | BackgroundRecoverySource::DisplayChange => {
                        self.unlock_win32_retry_ticks =
                            self.unlock_win32_retry_ticks.saturating_add(1);
                        if self.unlock_win32_retry_ticks >= MAX_UNLOCK_WIN32_RETRY_TICKS {
                            self.reset();
                            BackgroundRecoveryFailureAction::FailClosedClearVisual
                        } else {
                            self.deferred_pending = true;
                            BackgroundRecoveryFailureAction::DeferKeepTimer
                        }
                    }
                }
            }
        }
    }
}
