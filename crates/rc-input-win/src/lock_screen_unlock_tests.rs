use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rc_appcore::desktop_ipc::{HelperInputEvent, LockScreenGate};

use crate::helper_client::GatedInjectResult;

use super::{
    type_password_with_poster, LockScreenPoster, LockScreenTypeOutcome, LockScreenTypeTiming,
    SCAN_BACKSPACE, SCAN_END, SCAN_ENTER, SCAN_HOME, SCAN_LSHIFT, SCAN_LWIN, SCAN_RWIN, SCAN_SPACE,
};

struct MockPoster {
    events: Vec<(HelperInputEvent, LockScreenGate)>,
    unicode_chunks: Vec<(String, LockScreenGate)>,
    sas_calls: usize,
    sas_result: Result<bool, String>,
    clear_lock_after_unicode: Option<usize>,
    winlogon_not_ready_events_remaining: usize,
    winlogon_not_ready_after_unicode: Option<usize>,
}

impl Default for MockPoster {
    fn default() -> Self {
        Self {
            events: Vec::new(),
            unicode_chunks: Vec::new(),
            sas_calls: 0,
            sas_result: Ok(true),
            clear_lock_after_unicode: None,
            winlogon_not_ready_events_remaining: 0,
            winlogon_not_ready_after_unicode: None,
        }
    }
}

impl LockScreenPoster for MockPoster {
    fn post_events(
        &mut self,
        events: &[HelperInputEvent],
        gate: LockScreenGate,
    ) -> Result<GatedInjectResult, String> {
        if gate == LockScreenGate::WinlogonLocked && self.winlogon_not_ready_events_remaining > 0 {
            self.winlogon_not_ready_events_remaining -= 1;
            return Ok(GatedInjectResult::WinlogonNotReady);
        }
        for &ev in events {
            self.events.push((ev, gate));
        }
        Ok(GatedInjectResult::Injected)
    }

    fn post_unicode(
        &mut self,
        text: &str,
        gate: LockScreenGate,
    ) -> Result<GatedInjectResult, String> {
        if let Some(limit) = self.clear_lock_after_unicode {
            if self.unicode_chunks.len() >= limit {
                return Ok(GatedInjectResult::LockScreenCleared);
            }
        }
        if let Some(limit) = self.winlogon_not_ready_after_unicode {
            if self.unicode_chunks.len() >= limit {
                return Ok(GatedInjectResult::WinlogonNotReady);
            }
        }
        self.unicode_chunks.push((text.to_string(), gate));
        Ok(GatedInjectResult::Injected)
    }

    fn send_sas(&mut self) -> Result<bool, String> {
        self.sas_calls += 1;
        self.sas_result.clone()
    }
}

fn zero_timing() -> LockScreenTypeTiming {
    LockScreenTypeTiming {
        wake_ui_wait: Duration::ZERO,
        poll_step: Duration::ZERO,
        winlogon_ready_attempts: 6,
        winlogon_retry_wait: Duration::ZERO,
        after_clear_wait: Duration::ZERO,
        inter_key_delay: Duration::ZERO,
    }
}

#[test]
fn injects_mods_wake_layout_independent_clear_unicode_and_enter_with_strict_gates() {
    let mut poster = MockPoster::default();
    let cancel = AtomicBool::new(false);
    let outcome = type_password_with_poster(
        &mut poster,
        "Ab1!密",
        false,
        &cancel,
        || true,
        zero_timing(),
    )
    .expect("unlock typing should succeed");

    assert_eq!(outcome, LockScreenTypeOutcome::Submitted);
    assert_eq!(poster.sas_calls, 0);
    assert_eq!(
        poster.unicode_chunks,
        vec![
            ("A".to_string(), LockScreenGate::WinlogonLocked),
            ("b".to_string(), LockScreenGate::WinlogonLocked),
            ("1".to_string(), LockScreenGate::WinlogonLocked),
            ("!".to_string(), LockScreenGate::WinlogonLocked),
            ("密".to_string(), LockScreenGate::WinlogonLocked),
        ]
    );
    // 释放 LWin/RWin 防止 Win+Space 切输入法
    assert!(poster.events.contains(&(
        HelperInputEvent::Key {
            scancode: SCAN_LWIN,
            pressed: false,
        },
        LockScreenGate::WtsLocked,
    )));
    assert!(poster.events.contains(&(
        HelperInputEvent::Key {
            scancode: SCAN_RWIN,
            pressed: false,
        },
        LockScreenGate::WtsLocked,
    )));
    assert!(poster.events.contains(&(
        HelperInputEvent::Key {
            scancode: SCAN_SPACE,
            pressed: true,
        },
        LockScreenGate::WtsLocked,
    )));
    // 布局无关清框：End -> Shift+Home -> Backspace（带 WinlogonLocked 门禁）
    for sc in [SCAN_END, SCAN_LSHIFT, SCAN_HOME, SCAN_BACKSPACE] {
        assert!(poster.events.contains(&(
            HelperInputEvent::Key {
                scancode: sc,
                pressed: true,
            },
            LockScreenGate::WinlogonLocked,
        )));
    }
    assert_eq!(
        poster.events.last().copied(),
        Some((
            HelperInputEvent::Key {
                scancode: SCAN_ENTER,
                pressed: false,
            },
            LockScreenGate::WinlogonLocked,
        ))
    );
}

#[test]
fn uses_send_sas_when_ctrl_alt_del_policy_enabled_and_fails_closed_on_sas_error() {
    let mut poster = MockPoster {
        sas_result: Ok(true),
        ..MockPoster::default()
    };
    let cancel = AtomicBool::new(false);
    let outcome =
        type_password_with_poster(&mut poster, "pw", true, &cancel, || true, zero_timing())
            .expect("cad unlock should succeed");

    assert_eq!(outcome, LockScreenTypeOutcome::Submitted);
    assert_eq!(poster.sas_calls, 1);
    assert!(!poster.events.iter().any(|(ev, _)| matches!(
        ev,
        HelperInputEvent::Key { scancode, .. } if *scancode == SCAN_SPACE
    )));
    assert_eq!(poster.unicode_chunks.len(), 2);

    // SendSAS 失败时必须立即 fail-closed，绝不盲注任何密码字符
    let mut err_poster = MockPoster {
        sas_result: Err("daemon unreachable".to_string()),
        ..MockPoster::default()
    };
    let err = type_password_with_poster(
        &mut err_poster,
        "Secret123",
        true,
        &cancel,
        || true,
        zero_timing(),
    )
    .expect_err("SendSAS failure must propagate error without typing password");
    assert!(err.contains("SendSAS"));
    assert!(err_poster.unicode_chunks.is_empty());

    // SendSAS 被 2 秒防重入冷却跳过（Ok(false)）同样必须 fail-closed，绝不盲注任何密码字符
    let mut cooled_poster = MockPoster {
        sas_result: Ok(false),
        ..MockPoster::default()
    };
    let cooled_err = type_password_with_poster(
        &mut cooled_poster,
        "Secret123",
        true,
        &cancel,
        || true,
        zero_timing(),
    )
    .expect_err("SendSAS cooldown skip must fail closed");
    assert!(cooled_err.contains("冷却"));
    assert!(cooled_poster.unicode_chunks.is_empty());
}

#[test]
fn aborts_immediately_if_unlocked_mid_password_on_client_or_helper_gate() {
    // 场景 A：客户端锁屏检查在第 2 字符前变为已解锁（开场、释放后、清框首检、第 1 字符前共 4 次为 true）
    let mut poster = MockPoster::default();
    let cancel = AtomicBool::new(false);
    let checks = Cell::new(0usize);
    let outcome = type_password_with_poster(
        &mut poster,
        "Secret123",
        false,
        &cancel,
        || {
            let n = checks.get();
            checks.set(n + 1);
            n < 4
        },
        zero_timing(),
    )
    .expect("should cleanly abort when unlocked");

    assert_eq!(outcome, LockScreenTypeOutcome::AlreadyUnlocked);
    assert_eq!(
        poster.unicode_chunks,
        vec![("S".to_string(), LockScreenGate::WinlogonLocked)]
    );
    assert!(!poster.events.iter().any(|(ev, _)| matches!(
        ev,
        HelperInputEvent::Key { scancode, .. } if *scancode == SCAN_ENTER
    )));

    // 场景 B：服务端原子门禁在第 2 字符处返回 LockScreenCleared (Ok(false))，立即中止且绝不发 Enter
    let mut gate_poster = MockPoster {
        clear_lock_after_unicode: Some(1),
        ..MockPoster::default()
    };
    let gate_outcome = type_password_with_poster(
        &mut gate_poster,
        "Secret123",
        false,
        &cancel,
        || true,
        zero_timing(),
    )
    .expect("helper gate cleared should return AlreadyUnlocked");
    assert_eq!(gate_outcome, LockScreenTypeOutcome::AlreadyUnlocked);
    assert_eq!(gate_poster.unicode_chunks.len(), 1);
    assert!(!gate_poster.events.iter().any(|(ev, _)| matches!(
        ev,
        HelperInputEvent::Key { scancode, .. } if *scancode == SCAN_ENTER
    )));
}

#[test]
fn aborts_immediately_when_cancelled_before_start() {
    let mut poster = MockPoster::default();
    let cancel = AtomicBool::new(true);
    let outcome = type_password_with_poster(
        &mut poster,
        "Secret123",
        false,
        &cancel,
        || true,
        zero_timing(),
    )
    .expect("cancelled should not error");

    assert_eq!(outcome, LockScreenTypeOutcome::Cancelled);
    assert!(poster.events.is_empty());
    assert!(poster.unicode_chunks.is_empty());
    cancel.store(false, Ordering::Release);
}

#[test]
fn retries_until_winlogon_ready_and_never_misreports_winlogon_not_ready_as_unlocked() {
    let cancel = AtomicBool::new(false);

    // 场景 A：LockApp 幕布延迟切换，前 3 次 WinlogonNotReady，第 4 次切到 Winlogon 后成功注入并补触一次 Space
    let mut delayed = MockPoster {
        winlogon_not_ready_events_remaining: 3,
        ..MockPoster::default()
    };
    let outcome =
        type_password_with_poster(&mut delayed, "Pw!", false, &cancel, || true, zero_timing())
            .expect("delayed winlogon switch should succeed after retry");
    assert_eq!(outcome, LockScreenTypeOutcome::Submitted);
    let space_downs = delayed
        .events
        .iter()
        .filter(|(ev, _)| {
            matches!(
                ev,
                HelperInputEvent::Key {
                    scancode,
                    pressed: true,
                } if *scancode == SCAN_SPACE
            )
        })
        .count();
    assert_eq!(
        space_downs, 2,
        "should send initial Space plus midpoint retry Space"
    );
    assert_eq!(delayed.unicode_chunks.len(), 3);

    // 场景 B：始终停留在 Default/Screen-saver（超出重试次数），必须返回 Err，绝不误报 AlreadyUnlocked
    let mut stuck = MockPoster {
        winlogon_not_ready_events_remaining: 99,
        ..MockPoster::default()
    };
    let stuck_err =
        type_password_with_poster(&mut stuck, "Secret", false, &cancel, || true, zero_timing())
            .expect_err("persistent WinlogonNotReady must fail, never report AlreadyUnlocked");
    assert!(stuck_err.contains("Winlogon"));
    assert!(stuck.unicode_chunks.is_empty());

    // 场景 C：注入密码途中桌面离开 Winlogon，必须立即返回 Err 且绝不发 Enter
    let mut mid_leave = MockPoster {
        winlogon_not_ready_after_unicode: Some(1),
        ..MockPoster::default()
    };
    let mid_err = type_password_with_poster(
        &mut mid_leave,
        "Secret",
        false,
        &cancel,
        || true,
        zero_timing(),
    )
    .expect_err("mid-password Winlogon departure must abort with error");
    assert!(mid_err.contains("Winlogon"));
    assert_eq!(mid_leave.unicode_chunks.len(), 1);
    assert!(!mid_leave.events.iter().any(|(ev, _)| matches!(
        ev,
        HelperInputEvent::Key { scancode, .. } if *scancode == SCAN_ENTER
    )));
}
