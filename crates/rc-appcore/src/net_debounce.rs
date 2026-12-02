//! 系统网络变化事件的合并窗口（macOS v0.2.26 同款语义，2026-12-02 对齐）。
//!
//! Windows 的网络接口通知一轮变化常连发好几条（地址、路由、MTU 各一条），不对着
//! 无网路由空耗重试，也要避免抖动风暴。规则与 macOS `rc-ui/src/network_monitor.rs`
//! 的 `should_trigger_network_reconnect` 一致——两边共用 core 的信令与会话协议，
//! 行为也该一致：
//!
//! - **断网绝不触发**（`online == false`）：没有路由时信令与打洞都注定失败，
//!   重试只会白耗电量并打乱自动重连的退避节奏；
//! - **恢复联网立即放行**（上一轮断网、这一轮有网）：用户最关心的就是恢复瞬间，
//!   不吃冷却窗，保证恢复后首轮零等待；
//! - **在线抖动按 3 秒冷却窗合并**（[`NETWORK_RECONNECT_COOLDOWN`]）：窗口内的事件
//!   直接丢弃，窗口外或首次触发时放行。
//!
//! 「现在几点」由调用方传入（时间注入，单测不用真等冷却窗过去）。

use std::time::{Duration, Instant};

/// 在线状态抖动时的触发冷却窗（3 秒）。
pub const NETWORK_RECONNECT_COOLDOWN: Duration = Duration::from_secs(3);

/// 网络变化事件的合并状态（每个进程一份，只在所属的循环线程里使用）。
#[derive(Debug, Default)]
pub struct NetworkDebounce {
    /// 上一次事件时有没有可出网的路由（`None` = 还没见过事件）。
    last_online: Option<bool>,
    /// 上一次放行的时刻。
    last_trigger: Option<Instant>,
}

impl NetworkDebounce {
    /// 新建（冷启动：第一次在线事件视为「首次触发」，直接放行）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 判断这一轮网络变化要不要触发「信令快重连 + 会话复探」。放行时更新内部状态。
    ///
    /// - `online`：此刻是否仍有可出网的路由
    ///   （`rc_win32core::net::default_route_interface().is_some()`）；
    /// - `now`：当前时刻。
    pub fn should_trigger(&mut self, online: bool, now: Instant) -> bool {
        if !online {
            self.last_online = Some(false);
            return false;
        }
        // 上一轮断网、这一轮有网 = 真实恢复联网，绕过冷却窗
        let recovered = self.last_online == Some(false);
        self.last_online = Some(true);
        if !recovered
            && self.last_trigger.is_some_and(|prev| {
                now.saturating_duration_since(prev) < NETWORK_RECONNECT_COOLDOWN
            })
        {
            return false;
        }
        self.last_trigger = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{NetworkDebounce, NETWORK_RECONNECT_COOLDOWN};
    use std::time::{Duration, Instant};

    /// 冷却窗刚过去一点点的时刻（`Duration` 的加法在常量里用不了，写成函数）。
    fn after_cooldown(now: Instant) -> Instant {
        now + NETWORK_RECONNECT_COOLDOWN + Duration::from_secs(1)
    }

    #[test]
    fn offline_never_triggers_and_first_online_does() {
        let now = Instant::now();
        let mut debounce = NetworkDebounce::new();
        assert!(debounce.should_trigger(true, now), "首次在线事件直接放行");
        assert!(
            !debounce.should_trigger(false, after_cooldown(now)),
            "断网绝不触发"
        );
    }

    #[test]
    fn online_bursts_are_merged_within_the_cooldown() {
        let now = Instant::now();
        let mut debounce = NetworkDebounce::new();
        assert!(debounce.should_trigger(true, now), "第一次放行");
        // 同一轮的连发事件（冷却窗内）合并掉
        assert!(!debounce.should_trigger(true, now + Duration::from_millis(10)));
        assert!(!debounce.should_trigger(true, now + Duration::from_millis(2_999)));
        // 窗口过了才再放行
        assert!(
            debounce.should_trigger(true, after_cooldown(now)),
            "冷却窗过后放行"
        );
    }

    #[test]
    fn recovering_from_offline_bypasses_the_cooldown() {
        let now = Instant::now();
        let mut debounce = NetworkDebounce::new();
        assert!(debounce.should_trigger(true, now));
        assert!(!debounce.should_trigger(true, now + Duration::from_millis(100)));
        // 掉线再恢复：哪怕冷却窗还没过也立刻放行（恢复联网首轮零等待）
        assert!(!debounce.should_trigger(false, now + Duration::from_millis(200)));
        assert!(
            debounce.should_trigger(true, now + Duration::from_millis(300)),
            "断网后恢复要绕过冷却窗"
        );
        // 恢复之后回到正常的冷却窗
        assert!(!debounce.should_trigger(true, now + Duration::from_millis(400)));
    }

    #[test]
    fn cooldown_window_matches_macos() {
        assert_eq!(NETWORK_RECONNECT_COOLDOWN, Duration::from_secs(3));
    }
}
