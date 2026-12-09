//! 只属于 Windows 客户端、core 的 `AppPrefs` 里没有的本地偏好。
//!
//! 与 `prefs.json` 同目录的 `ui-prefs.json`；读取一律容错（缺失或损坏按默认值处理），
//! 写入走临时文件 + 重命名。放在 `rc-appcore` 是因为后台被控进程也要读同一份
//! （比如日志设置：主界面上改了，后台进程下次启动时照着来）。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::app_log::{LogConfig, LogLevel, DEFAULT_RETENTION_DAYS};

/// 文件名（位于配置根目录）。
const FILE: &str = "ui-prefs.json";

/// 客户端自己的偏好（键名与 `prefs.json` 一样用 camelCase）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LocalPrefs {
    /// 启动时在后台检查更新；有新版本时右上角出现提醒。
    pub auto_check_update: bool,
    /// 记录运行日志（设置页「日志」）。
    pub log_enabled: bool,
    /// 日志最低级别。
    pub log_level: LogLevel,
    /// 轮转日志保留几天；`0` = 一直留着。
    pub log_retention_days: u32,
    /// 远端声音静音（会话状态条的开关）：开着时会话里不播远端的声音，也让被控端暂停编码音频。
    pub audio_muted: bool,
    /// 「更多工具」的显示顺序（工具键列表）：同时决定弹层顺序与详情页工具条的顺序。
    /// 空表 = 默认顺序；缺的键按默认序补齐，多余的键忽略。
    pub more_tools_order: Vec<String>,
}

/// 更多工具的键与默认顺序（预览台工具条只显示前四个的相对顺序）。
pub const MORE_TOOL_KEYS_DEFAULT: [&str; 7] = [
    "files", "watch", "terminal", "portmap", "wol", "reboot", "shutdown",
];

impl Default for LocalPrefs {
    fn default() -> Self {
        Self {
            auto_check_update: true,
            log_enabled: true,
            log_level: LogLevel::Info,
            log_retention_days: DEFAULT_RETENTION_DAYS,
            audio_muted: false,
            more_tools_order: Vec::new(),
        }
    }
}

/// 设置页「保留时间」下拉框的选项（天）；`0` 排在最后，表示一直留着。
pub const LOG_RETENTION_CHOICES: [u32; 6] = [3, 7, 14, 30, 90, 0];

/// 保留天数在界面上的文案。
pub fn retention_label(days: u32) -> String {
    if days == 0 {
        "永久保留".to_string()
    } else {
        format!("{days} 天")
    }
}

/// 日志级别在界面上的下标（与 [`LogLevel::ALL`] 同序）。
pub fn level_index(level: LogLevel) -> usize {
    LogLevel::ALL
        .iter()
        .position(|choice| *choice == level)
        .unwrap_or(2)
}

/// 保留天数在界面上的下标；没见过的值按默认那一档。
pub fn retention_index(days: u32) -> usize {
    const DEFAULT_INDEX: usize = 1;
    let by_days = LOG_RETENTION_CHOICES
        .iter()
        .position(|choice| *choice == days);
    by_days.unwrap_or(
        match LOG_RETENTION_CHOICES
            .iter()
            .position(|choice| *choice == DEFAULT_RETENTION_DAYS)
        {
            Some(index) => index,
            None => DEFAULT_INDEX,
        },
    )
}

impl LocalPrefs {
    /// 文件路径。
    pub fn path() -> PathBuf {
        rc_client_core::app_prefs::default_prefs_path().with_file_name(FILE)
    }

    /// 从指定路径读取；缺失或损坏按默认值。
    pub fn load_from(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    /// 写入指定路径（原子替换）。
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let data = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &data).map_err(|e| format!("写入界面偏好失败：{e}"))?;
        std::fs::rename(&tmp, path).map_err(|e| format!("替换界面偏好失败：{e}"))
    }

    /// 日志设置（给 [`crate::app_log`] 用）。
    pub fn log_config(&self) -> LogConfig {
        LogConfig {
            enabled: self.log_enabled,
            level: self.log_level,
            retention_days: self.log_retention_days,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_broken_file_means_defaults() {
        let dir = std::env::temp_dir().join(format!("rc-ui-prefs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            LocalPrefs::load_from(&dir.join("none.json")),
            LocalPrefs::default()
        );
        assert!(
            LocalPrefs::default().auto_check_update,
            "默认要自动检查更新"
        );
        let defaults = LocalPrefs::default();
        assert!(
            defaults.log_enabled && defaults.log_level == LogLevel::Info,
            "日志默认开着、级别是信息"
        );
        assert_eq!(defaults.log_retention_days, 7, "默认保留 7 天");
        std::fs::write(dir.join("bad.json"), b"{ broken").unwrap();
        assert_eq!(
            LocalPrefs::load_from(&dir.join("bad.json")),
            LocalPrefs::default()
        );
        // 认识的字段照常读出来，多出来的未知字段不碍事；旧版本留下的文件没有日志相关的键，也按默认
        std::fs::write(
            dir.join("extra.json"),
            br#"{"autoCheckUpdate":false,"future":1,"logLevel":"debug","logRetentionDays":30,"audioMuted":true}"#,
        )
        .unwrap();
        let prefs = LocalPrefs::load_from(&dir.join("extra.json"));
        assert!(!prefs.auto_check_update);
        assert!(prefs.log_enabled);
        assert_eq!(prefs.log_level, LogLevel::Debug);
        assert_eq!(prefs.log_retention_days, 30);
        assert!(prefs.audio_muted, "静音偏好要读得出来");
        assert!(!defaults.audio_muted, "默认不静音");
        // 日志级别写了不认识的值：按默认，别的字段不受影响
        std::fs::write(
            dir.join("odd.json"),
            br#"{"autoCheckUpdate":false,"logLevel":"verbose"}"#,
        )
        .unwrap();
        let prefs = LocalPrefs::load_from(&dir.join("odd.json"));
        assert!(!prefs.auto_check_update);
        assert_eq!(prefs.log_level, LogLevel::Info);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefs_round_trip_through_disk() {
        let dir = std::env::temp_dir().join(format!("rc-ui-prefs-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ui-prefs.json");
        let prefs = LocalPrefs {
            auto_check_update: false,
            log_enabled: false,
            log_level: LogLevel::Warn,
            log_retention_days: 0,
            audio_muted: true,
            more_tools_order: Vec::new(),
        };
        prefs.save_to(&path).unwrap();
        assert_eq!(LocalPrefs::load_from(&path), prefs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropdown_indexes_follow_the_saved_values() {
        assert_eq!(level_index(LogLevel::Error), 0);
        assert_eq!(level_index(LogLevel::Debug), 3);
        assert_eq!(retention_index(7), 1);
        assert_eq!(retention_index(0), 5, "永久保留排在最后");
        assert_eq!(
            retention_index(1234),
            retention_index(DEFAULT_RETENTION_DAYS)
        );
        assert_eq!(retention_label(0), "永久保留");
        assert_eq!(retention_label(14), "14 天");
        assert_eq!(LogLevel::Debug.label(), "调试");
    }
}
