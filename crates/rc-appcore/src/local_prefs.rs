//! 只属于 Windows 客户端、core 的 `AppPrefs` 里没有的本地偏好。
//!
//! 与 `prefs.json` 同目录的 `ui-prefs.json`；读取一律容错（缺失或损坏按默认值处理），
//! 写入走临时文件 + 重命名。放在 `rc-appcore` 是因为后台被控进程也要读同一份
//! （比如日志与显卡设置：主界面上改了，后台进程读同一份配置并按需热重载）。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::app_log::{LogConfig, LogLevel, DEFAULT_RETENTION_DAYS};

/// 文件名（位于配置根目录）。
const FILE: &str = "ui-prefs.json";

/// 跨重启持久化的物理 GPU 适配器选择器（严禁持久化开机随机生成的 `AdapterLuid`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuSelector {
    /// PCI Vendor ID（如 NVIDIA `0x10DE` / Intel `0x8086` / AMD `0x1002`）。
    pub vendor_id: u32,
    /// PCI Device ID。
    pub device_id: u32,
    /// PCI Subsystem ID（区分同芯片不同板卡）。
    #[serde(default)]
    pub sub_sys_id: u32,
    /// PCI Revision。
    #[serde(default)]
    pub revision: u32,
    /// 适配器描述名称（UTF-8）。
    pub description: String,
    /// 同型号多卡下的稳定枚举序号（从 0 起）。
    #[serde(default)]
    pub ordinal: u32,
}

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
    /// 被控端编码显卡偏好（`None` = 从未指定，自动跟随当前主显示硬件卡）。
    pub encode_gpu: Option<GpuSelector>,
    /// 控制端解码与渲染显卡偏好（`None` = 从未指定，自动跟随当前主显示硬件卡）。
    pub decode_gpu: Option<GpuSelector>,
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
            encode_gpu: None,
            decode_gpu: None,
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
        let tmp = path.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            rc_win32core::host_time_us()
        ));
        std::fs::write(&tmp, &data).map_err(|e| format!("写入界面偏好失败：{e}"))?;
        if let Err(err) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("替换界面偏好失败：{err}"));
        }
        Ok(())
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
#[path = "local_prefs_tests.rs"]
mod tests;
