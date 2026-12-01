//! 设置页「常规」里的「日志」几项：开关、级别、保留时间，以及打开目录 / 导出 / 清空。
//!
//! 设置落在主界面自己的偏好文件（`ui-prefs.json`）里，后台被控进程启动时读同一份——
//! 所以主界面上改了开关和级别，本进程立刻生效；后台进程要等它下次启动。
//! 保留时间在每个进程启动时和主界面跨天时各清一次（见 [`daily_cleanup`]）。

use std::sync::Mutex;

use rc_appcore::app_log::{self, LogLevel};
use rc_appcore::local_prefs::{level_index, retention_index, retention_label, LocalPrefs};
use windows::core::{Interface, Result};
use windows::UI::Xaml::Controls::Primitives::Selector;
use windows::UI::Xaml::Controls::{ComboBox, Control};

use super::App;

/// 上一次做「跨天清理」是哪一天（本地日期）。
static LAST_CLEANUP_DAY: Mutex<Option<(u32, u32, u32)>> = Mutex::new(None);

impl App {
    /// 把「日志」几项对齐到已保存的偏好：载入设置时，以及开关切换后（关着时级别和
    /// 保留时间不可改）。程序回填控件时它们自己也会发事件，处理函数会和已保存的值比对。
    pub(crate) fn sync_log_settings_ui(&self) -> Result<()> {
        let prefs = self.chrome.local_prefs.clone();
        self.set_switch_on("LogToggle", prefs.log_enabled)?;
        if let Some(combo) = self.find_opt::<ComboBox>("LogLevelBox") {
            let selector: Selector = combo.cast()?;
            selector.SetSelectedIndex(level_index(prefs.log_level) as i32)?;
        }
        if let Some(combo) = self.find_opt::<ComboBox>("LogRetentionBox") {
            let selector: Selector = combo.cast()?;
            selector.SetSelectedIndex(retention_index(prefs.log_retention_days) as i32)?;
        }
        // 关着日志时级别和保留时间不可改；客户端安全锁定期间同样不可改
        let editable = prefs.log_enabled && !self.client_lock.locked;
        for name in ["LogLevelBox", "LogRetentionBox"] {
            if let Some(control) = self.find_opt::<Control>(name) {
                control.SetIsEnabled(editable)?;
            }
        }
        let _ = self.label(
            "LogDirCaption",
            &format!(
                "只保存在本机，用来排查问题：{}",
                app_log::logs_dir().display()
            ),
        );
        Ok(())
    }

    /// 偏好落盘；失败时在轻提示里说明，不中止后面的生效。
    pub(crate) fn save_local_prefs(&mut self) -> Result<bool> {
        let path = LocalPrefs::path();
        match self.chrome.local_prefs.save_to(&path) {
            Ok(()) => Ok(true),
            Err(err) => {
                self.show_toast(&err)?;
                Ok(false)
            }
        }
    }

    /// 「记录运行日志」开关。程序把开关拨到已保存的值时它也会发 `Toggled`：
    /// 与已保存的值一致就不是用户在操作。
    pub(crate) fn on_log_toggled(&mut self, on: bool) -> Result<()> {
        if on == self.chrome.local_prefs.log_enabled {
            return Ok(());
        }
        self.chrome.local_prefs.log_enabled = on;
        if !self.save_local_prefs()? {
            return Ok(());
        }
        app_log::reconfigure(&self.chrome.local_prefs.log_config());
        self.sync_log_settings_ui()?;
        self.show_toast(if on {
            "已开启运行日志"
        } else {
            "已停止记录日志（已有的日志保留）"
        })
    }

    /// 「帧级对账调试日志」开关（core v0.2.26）：每 1 秒往 `logs/debug-{host,client}.log`
    /// 写全链路帧计数与网络事件，保存进 `prefs.json` 并在当前进程热生效。
    pub(crate) fn on_debug_log_toggled(&mut self, on: bool) -> Result<()> {
        if on == self.prefs.lock().unwrap().debug_log_enabled {
            return Ok(());
        }
        self.save_prefs_patch(|prefs| {
            prefs.debug_log_enabled = on;
            Ok(())
        })?;
        rc_client_core::debug_log::set_debug_log_enabled(on);
        tracing::info!(
            "帧级对账调试日志：{}（目录 {}）",
            if on { "已开启" } else { "已关闭" },
            rc_client_core::debug_log::debug_log_dir().display()
        );
        self.show_toast(if on {
            "已开启 1 秒帧级对账调试日志"
        } else {
            "已关闭帧级对账调试日志"
        })
    }

    /// 「日志级别」下拉变了。
    pub(crate) fn on_log_level_changed(&mut self) -> Result<()> {
        let Some(level) = self.combo_level("LogLevelBox") else {
            return Ok(());
        };
        if level == self.chrome.local_prefs.log_level {
            return Ok(());
        }
        self.chrome.local_prefs.log_level = level;
        if !self.save_local_prefs()? {
            return Ok(());
        }
        app_log::reconfigure(&self.chrome.local_prefs.log_config());
        tracing::info!("日志级别改为「{}」", level.label());
        self.show_toast(&format!("日志级别：{}", level.label()))
    }

    /// 「保留时间」下拉变了。
    pub(crate) fn on_log_retention_changed(&mut self) -> Result<()> {
        let Some(days) = self.combo_index("LogRetentionBox").and_then(|index| {
            rc_appcore::local_prefs::LOG_RETENTION_CHOICES
                .get(index)
                .copied()
        }) else {
            return Ok(());
        };
        if days == self.chrome.local_prefs.log_retention_days {
            return Ok(());
        }
        self.chrome.local_prefs.log_retention_days = days;
        if !self.save_local_prefs()? {
            return Ok(());
        }
        app_log::reconfigure(&self.chrome.local_prefs.log_config());
        tracing::info!("日志保留时间改为「{}」", retention_label(days));
        self.show_toast(&format!("日志保留：{}", retention_label(days)))
    }

    /// 下拉框当前选中的下标（没选中或控件不存在时为 `None`）。
    fn combo_index(&self, name: &str) -> Option<usize> {
        let combo = self.find_opt::<ComboBox>(name)?;
        let selector: Selector = combo.cast().ok()?;
        let index = selector.SelectedIndex().ok()?;
        usize::try_from(index).ok()
    }

    /// 下拉框当前选中的级别（选项与 [`LogLevel::ALL`] 同序）。
    fn combo_level(&self, name: &str) -> Option<LogLevel> {
        LogLevel::ALL.get(self.combo_index(name)?).copied()
    }

    /// 「打开日志目录」：没有目录就先建一个。
    pub(crate) fn on_open_log_dir(&mut self) -> Result<()> {
        let dir = app_log::logs_dir();
        if let Err(err) = std::fs::create_dir_all(&dir) {
            return self.show_toast(&format!("打不开日志目录：{err}"));
        }
        self.open_url(&dir.display().to_string())
    }

    /// 「导出日志」：问保存位置，把 `logs\` 下的日志和系统信息打成一个 zip。
    pub(crate) fn on_export_log(&mut self) -> Result<()> {
        let dest = match crate::ui::shell::save_file_dialog(
            self.hwnd,
            "导出日志",
            "RabbitControl 日志",
            "*.zip",
            &format!("RabbitControl-日志-{}.zip", app_log::export_stamp()),
        ) {
            Ok(Some(dest)) => dest,
            // 用户点了取消
            Ok(None) => return Ok(()),
            Err(err) => return self.show_toast(&err),
        };
        match rc_appcore::log_export::export_to(&dest) {
            Ok(files) => {
                tracing::info!("导出日志：{}（{} 个文件）", dest.display(), files.len());
                // 在资源管理器里选中刚导出的文件，省得用户去找
                let _ = crate::ui::shell::reveal_in_explorer(&dest);
                self.show_toast(&format!("已导出 {} 个文件", files.len()))
            }
            Err(err) => {
                tracing::warn!("导出日志失败：{err}");
                self.show_toast(&err)
            }
        }
    }

    /// 「清空」：三个程序的当前日志截空、轮转文件全删。清完记一笔，新的日志从这一行开始。
    pub(crate) fn on_clear_log(&mut self) -> Result<()> {
        match app_log::clear_all() {
            Ok(_) => {
                tracing::info!("用户清空了全部日志");
                self.show_toast("已清空日志")
            }
            Err(err) => {
                tracing::warn!("清空日志失败：{err}");
                self.show_toast(&err)
            }
        }
    }

    /// 每个界面 tick 调一次：跨了天就按保留时间清一次旧日志（常驻几天不关也能按期删）。
    pub(crate) fn daily_log_cleanup(&self) {
        if self.tick % 200 != 0 {
            // 每 10 秒看一眼日期就够，不用每个 tick 都取系统时间
            return;
        }
        let today = app_log::today();
        let mut last = LAST_CLEANUP_DAY
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if *last == Some(today) {
            return;
        }
        *last = Some(today);
        app_log::reconfigure(&self.chrome.local_prefs.log_config());
    }
}
