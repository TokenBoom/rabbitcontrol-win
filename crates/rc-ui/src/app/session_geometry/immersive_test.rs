//! S4 独立全屏两阶段退役与异步退出状态机外置单元测试（覆盖 §5.4 / R01 / G08）。

use std::time::{Duration, Instant};

use super::{ImmersiveCoordinator, RetirePollOutcome, IMMERSIVE_RETIRE_TIMEOUT};

#[test]
fn rapid_fullscreen_toggle_while_retiring_keeps_only_latest_intent() {
    let mut coord = ImmersiveCoordinator::default();
    let t0 = Instant::now();

    // 退役中反复进入 -> 退出 -> 进入：只保留最终意图 true
    coord.set_pending_intent(true);
    coord.set_pending_intent(false);
    coord.set_pending_intent(true);

    assert_eq!(
        coord.evaluate_retire(false, false, Duration::from_millis(50), t0),
        RetirePollOutcome::StillWaiting
    );
    assert_eq!(
        coord.evaluate_retire(true, false, Duration::from_millis(80), t0),
        RetirePollOutcome::DestroyAndProceed {
            reenter_fullscreen: true,
            complete_quit: false,
        }
    );
    // 重放后意图已消费，再次释放不重复进入
    assert_eq!(
        coord.evaluate_retire(true, false, Duration::from_millis(90), t0),
        RetirePollOutcome::DestroyAndProceed {
            reenter_fullscreen: false,
            complete_quit: false,
        }
    );
}

#[test]
fn retire_timeout_in_session_clears_reenter_intent_and_warns_once() {
    let mut coord = ImmersiveCoordinator::default();
    let t0 = Instant::now();
    coord.set_pending_intent(true);

    assert_eq!(
        coord.evaluate_retire(false, false, IMMERSIVE_RETIRE_TIMEOUT, t0),
        RetirePollOutcome::TimedOutInSession
    );
    // 已标记超时后后续 tick 保持 StillWaiting（不刷告警），若最终迟到释放也不再意外重入全屏
    assert_eq!(
        coord.evaluate_retire(
            false,
            true,
            IMMERSIVE_RETIRE_TIMEOUT + Duration::from_secs(1),
            t0
        ),
        RetirePollOutcome::StillWaiting
    );
    assert_eq!(
        coord.evaluate_retire(
            true,
            true,
            IMMERSIVE_RETIRE_TIMEOUT + Duration::from_secs(2),
            t0
        ),
        RetirePollOutcome::DestroyAndProceed {
            reenter_fullscreen: false,
            complete_quit: false,
        }
    );
}

#[test]
fn async_quit_completes_immediately_on_release_or_falls_back_on_deadline() {
    let mut coord = ImmersiveCoordinator::default();
    let t0 = Instant::now();
    coord.set_pending_intent(true);
    coord.begin_async_quit(t0);
    assert!(coord.is_quitting());

    // 期限内收到释放确认：正常销毁并结束循环，绝不重入全屏
    assert_eq!(
        coord.evaluate_retire(
            true,
            false,
            Duration::from_millis(20),
            t0 + Duration::from_millis(20),
        ),
        RetirePollOutcome::DestroyAndProceed {
            reenter_fullscreen: false,
            complete_quit: true,
        }
    );
    assert!(!coord.is_quitting());

    // 期限届满仍未释放：走异常收尾路径（交进程终止回收，不卡死退出）
    coord.begin_async_quit(t0);
    assert_eq!(
        coord.evaluate_retire(
            false,
            false,
            Duration::from_millis(100),
            t0 + Duration::from_millis(100),
        ),
        RetirePollOutcome::StillWaiting
    );
    assert_eq!(
        coord.evaluate_retire(
            false,
            false,
            IMMERSIVE_RETIRE_TIMEOUT,
            t0 + IMMERSIVE_RETIRE_TIMEOUT,
        ),
        RetirePollOutcome::TimedOutDuringQuit
    );
    assert!(!coord.is_quitting());
}
