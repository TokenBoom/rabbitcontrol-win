//! Windows 单应用窗口模式未读角标与标题提醒监听（零额外线程、750ms 节流、边沿去重）。

#![allow(unsafe_code)] // GetForegroundWindow Win32 FFI 边界

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rc_client_core::window_platform::{
    WindowBadgePayload, WindowNotificationBadgeMonitor, WindowNotificationPayload,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

use super::catalog::stable_hash_hex;
use super::topology::collect_app_windows_with_pids;

/// 常规角标/通知轮询间隔（750ms，对齐 macOS 轮询节拍，零忙等）。
const POLL_INTERVAL: Duration = Duration::from_millis(750);
/// 同指纹通知边沿去重冷却窗（3 秒）。
const NOTIF_DEDUP_COOLDOWN: Duration = Duration::from_secs(3);
/// 去重缓存与待取队列硬上限（防内存无限增长）。
const MAX_DEDUP_ENTRIES: usize = 64;
const MAX_PENDING_EVENTS: usize = 32;
/// 标题未读计数合理上限（拦截年份如 `(2026)` 误判为未读红点）。
const MAX_UNREAD_BADGE_COUNT: u32 = 999;

/// 从 Windows 窗口标题中解析常见未读计数标记，返回 `(角标文案, 数值)`。
///
/// 支持主流 IM / 协作应用前缀或后缀格式：
/// - `(3) Slack`、`[12] WeChat`、`（5）微信`、`（99+）钉钉`
/// - `Discord (5)`、`Teams [2]`、`微信(8)`
///
/// 严格过滤 `0`、`> 999`（如年份 `(2026)`）与非数字内容。
pub(crate) fn parse_title_unread_badge(title: &str) -> Option<(String, u32)> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return None;
    }
    // 1) 前缀括号：`(N) ...` / `[N] ...` / `（N）...` / `【N】...`
    if let Some(res) = extract_leading_bracket_count(trimmed) {
        return Some(res);
    }
    // 2) 后缀括号：`... (N)` / `... [N]` / `...（N）`
    extract_trailing_bracket_count(trimmed)
}

fn parse_badge_token(inner: &str) -> Option<(String, u32)> {
    let s = inner.trim();
    if s.is_empty() || s.len() > 5 {
        return None;
    }
    let (digits, has_plus) = match s.strip_suffix('+') {
        Some(prefix) => (prefix, true),
        None => (s, false),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let count: u32 = digits.parse().ok()?;
    if count == 0 || count > MAX_UNREAD_BADGE_COUNT {
        return None;
    }
    let label = if has_plus {
        format!("{count}+")
    } else {
        count.to_string()
    };
    Some((label, count))
}

fn extract_leading_bracket_count(s: &str) -> Option<(String, u32)> {
    let pairs = [('(', ')'), ('[', ']'), ('（', '）'), ('【', '】')];
    for (open, close) in pairs {
        if let Some(rest) = s.strip_prefix(open) {
            if let Some((inner, after)) = rest.split_once(close) {
                if !after.trim().is_empty() {
                    if let Some(parsed) = parse_badge_token(inner) {
                        return Some(parsed);
                    }
                }
            }
        }
    }
    None
}

fn extract_trailing_bracket_count(s: &str) -> Option<(String, u32)> {
    let pairs = [('(', ')'), ('[', ']'), ('（', '）'), ('【', '】')];
    for (open, close) in pairs {
        if let Some(without_close) = s.strip_suffix(close) {
            if let Some((before, inner)) = without_close.rsplit_once(open) {
                if !before.trim().is_empty() {
                    if let Some(parsed) = parse_badge_token(inner) {
                        return Some(parsed);
                    }
                }
            }
        }
    }
    None
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BadgeSnapshot {
    label: String,
    count: u32,
    window_id: u32,
    title: String,
}

/// Windows 共享应用未读角标与标题提醒监控器。
pub(crate) struct WinNotificationBadgeMonitor {
    watched_apps: Vec<String>,
    watched_set: HashSet<String>,
    /// 已完成首次基线采样的应用集合（首扫仅同步历史角标，不弹出陈旧未读通知）。
    baselined_apps: HashSet<String>,
    last_poll_at: Option<Instant>,
    last_badges: HashMap<String, BadgeSnapshot>,
    dedup_notifs: HashMap<String, Instant>,
    pending_badges: VecDeque<WindowBadgePayload>,
    pending_notifications: VecDeque<WindowNotificationPayload>,
    stopped: bool,
}

impl WinNotificationBadgeMonitor {
    pub(crate) fn new() -> Self {
        Self {
            watched_apps: Vec::new(),
            watched_set: HashSet::new(),
            baselined_apps: HashSet::new(),
            last_poll_at: None,
            last_badges: HashMap::new(),
            dedup_notifs: HashMap::new(),
            pending_badges: VecDeque::new(),
            pending_notifications: VecDeque::new(),
            stopped: false,
        }
    }

    fn maybe_refresh(&mut self) {
        if self.stopped || self.watched_apps.is_empty() {
            return;
        }
        let now = Instant::now();
        if self
            .last_poll_at
            .is_some_and(|prev| now.saturating_duration_since(prev) < POLL_INTERVAL)
        {
            return;
        }
        self.last_poll_at = Some(now);

        let fg_wid = unsafe { GetForegroundWindow() }.0 as usize as u32;
        let pairs = collect_app_windows_with_pids(&self.watched_apps);
        let mut current: HashMap<String, BadgeSnapshot> = HashMap::new();
        for (item, _) in pairs {
            if let Some((label, count)) = parse_title_unread_badge(&item.title) {
                let app_key = item.app_id.to_lowercase();
                let replace = current.get(&app_key).is_none_or(|prev| count > prev.count);
                if replace {
                    current.insert(
                        app_key,
                        BadgeSnapshot {
                            label,
                            count,
                            window_id: item.window_id,
                            title: item.title,
                        },
                    );
                }
            }
        }
        self.reconcile_snapshots(current, fg_wid, now);
    }

    /// 纯逻辑状态推进（便于无 Win32 依赖单测覆盖边沿变化、去重与上限裁剪）。
    fn reconcile_snapshots(
        &mut self,
        current: HashMap<String, BadgeSnapshot>,
        fg_window_id: u32,
        now: Instant,
    ) {
        self.dedup_notifs
            .retain(|_, ts| now.saturating_duration_since(*ts) < NOTIF_DEDUP_COOLDOWN);

        // 1) 原有角标清零
        let cleared: Vec<String> = self
            .last_badges
            .keys()
            .filter(|app| !current.contains_key(*app))
            .cloned()
            .collect();
        for app_id in cleared {
            self.last_badges.remove(&app_id);
            push_bounded(
                &mut self.pending_badges,
                WindowBadgePayload {
                    app_id,
                    badge_label: None,
                    count: None,
                },
            );
        }

        // 2) 新增或变化的角标 + 未读数增长通知（仅对已完成首次基线采样的应用弹通知）
        for (app_id, next) in current {
            let is_baselined = self.baselined_apps.contains(&app_id);
            let prev = self.last_badges.get(&app_id);
            let badge_changed = prev.is_none_or(|p| p.count != next.count || p.label != next.label);
            let prev_count = prev.map_or(0, |p| p.count);
            if badge_changed {
                push_bounded(
                    &mut self.pending_badges,
                    WindowBadgePayload {
                        app_id: app_id.clone(),
                        badge_label: Some(next.label.clone()),
                        count: Some(next.count),
                    },
                );
            }
            if is_baselined && next.count > prev_count && next.window_id != fg_window_id {
                let fp = stable_hash_hex(&format!("{app_id}:{}:{}", next.count, next.title));
                let suppressed = self
                    .dedup_notifs
                    .get(&fp)
                    .is_some_and(|ts| now.saturating_duration_since(*ts) < NOTIF_DEDUP_COOLDOWN);
                if !suppressed {
                    if self.dedup_notifs.len() >= MAX_DEDUP_ENTRIES {
                        self.dedup_notifs.clear();
                    }
                    self.dedup_notifs.insert(fp.clone(), now);
                    push_bounded(
                        &mut self.pending_notifications,
                        WindowNotificationPayload {
                            app_id: app_id.clone(),
                            window_id: Some(next.window_id),
                            title: next.title.clone(),
                            subtitle: None,
                            body: format!("有 {} 条未读消息", next.label),
                            fingerprint: fp,
                            timestamp_ms: now_unix_ms(),
                        },
                    );
                }
            }
            self.last_badges.insert(app_id, next);
        }
        for app_id in &self.watched_apps {
            self.baselined_apps.insert(app_id.clone());
        }
    }
}

fn push_bounded<T>(queue: &mut VecDeque<T>, item: T) {
    if queue.len() >= MAX_PENDING_EVENTS {
        queue.pop_front();
    }
    queue.push_back(item);
}

impl WindowNotificationBadgeMonitor for WinNotificationBadgeMonitor {
    fn set_watched_apps(&mut self, app_ids: &[String]) {
        if self.stopped {
            return;
        }
        let next: Vec<String> = app_ids.iter().map(|s| s.to_lowercase()).collect();
        if next == self.watched_apps {
            return;
        }
        self.watched_set = next.iter().cloned().collect();
        self.watched_apps = next;
        self.baselined_apps
            .retain(|app_id| self.watched_set.contains(app_id));
        self.last_badges
            .retain(|app_id, _| self.watched_set.contains(app_id));
        self.pending_badges
            .retain(|b| self.watched_set.contains(&b.app_id));
        self.pending_notifications
            .retain(|n| self.watched_set.contains(&n.app_id));
        // 新监听列表变更后允许下一次 poll 立即扫描
        self.last_poll_at = None;
    }

    fn poll_notifications(&mut self) -> Vec<WindowNotificationPayload> {
        self.maybe_refresh();
        self.pending_notifications.drain(..).collect()
    }

    fn poll_badges(&mut self) -> Vec<WindowBadgePayload> {
        self.maybe_refresh();
        self.pending_badges.drain(..).collect()
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.watched_apps.clear();
        self.watched_set.clear();
        self.baselined_apps.clear();
        self.last_badges.clear();
        self.dedup_notifs.clear();
        self.pending_badges.clear();
        self.pending_notifications.clear();
        self.last_poll_at = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_title_unread_badge_handles_common_patterns_and_filters_years() {
        assert_eq!(
            parse_title_unread_badge("(3) Slack - general"),
            Some(("3".to_string(), 3))
        );
        assert_eq!(
            parse_title_unread_badge("[12] WeChat"),
            Some(("12".to_string(), 12))
        );
        assert_eq!(
            parse_title_unread_badge("微信（99+）"),
            Some(("99+".to_string(), 99))
        );
        assert_eq!(
            parse_title_unread_badge("Discord (5)"),
            Some(("5".to_string(), 5))
        );
        assert_eq!(parse_title_unread_badge("Release Notes (2026)"), None);
        assert_eq!(parse_title_unread_badge("(0) Inbox"), None);
        assert_eq!(parse_title_unread_badge("Notepad"), None);
    }

    #[test]
    fn monitor_emits_edge_badges_notifications_dedups_and_prunes() {
        let mut mon = WinNotificationBadgeMonitor::new();
        mon.set_watched_apps(&["c:\\app\\chat.exe".to_string()]);
        let t0 = Instant::now();

        let mut snap = HashMap::new();
        snap.insert(
            "c:\\app\\chat.exe".to_string(),
            BadgeSnapshot {
                label: "2".to_string(),
                count: 2,
                window_id: 100,
                title: "(2) Chat".to_string(),
            },
        );
        // 首扫基线：仅同步历史角标，不弹出陈旧未读通知
        mon.reconcile_snapshots(snap.clone(), 999, t0);
        assert_eq!(mon.pending_badges.len(), 1);
        assert_eq!(mon.pending_badges[0].count, Some(2));
        assert!(mon.pending_notifications.is_empty());
        mon.pending_badges.clear();

        // 相同快照不重复推送
        mon.reconcile_snapshots(snap, 999, t0 + Duration::from_secs(1));
        assert!(mon.pending_badges.is_empty());
        assert!(mon.pending_notifications.is_empty());

        // 未读数严格增长 → 同步角标并弹出新通知
        let mut snap2 = HashMap::new();
        snap2.insert(
            "c:\\app\\chat.exe".to_string(),
            BadgeSnapshot {
                label: "5".to_string(),
                count: 5,
                window_id: 100,
                title: "(5) Chat".to_string(),
            },
        );
        mon.reconcile_snapshots(snap2, 999, t0 + Duration::from_secs(2));
        assert_eq!(mon.pending_badges.len(), 1);
        assert_eq!(mon.pending_badges[0].count, Some(5));
        assert_eq!(mon.pending_notifications.len(), 1);
        mon.pending_badges.clear();
        mon.pending_notifications.clear();

        // 清空角标时发 None
        mon.reconcile_snapshots(HashMap::new(), 999, t0 + Duration::from_secs(3));
        assert_eq!(mon.pending_badges.len(), 1);
        assert_eq!(mon.pending_badges[0].count, None);

        // stop 幂等清空全部状态
        mon.stop();
        assert!(mon.watched_apps.is_empty());
        assert!(mon.last_badges.is_empty());
        assert!(mon.pending_badges.is_empty());
    }
}
