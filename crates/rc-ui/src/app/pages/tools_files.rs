//! M4 文件传输远端目录浏览与管理（浏览、返回上级、刷新、点击下载、新建目录、重命名、二次确认删除、清理已结束队列）。

use rc_tools::file_transfer::{FileEntry, FileEvent, TransferStatus};
use windows::core::{Result, HSTRING};
use windows::UI::Xaml::Controls::{StackPanel, TextBox};
use windows::UI::Xaml::RoutedEventHandler;

use super::super::actions::*;
use super::super::App;
use crate::app::{as_ui_element, panel_children};
use crate::biz::session::SessionView;
use crate::ui::widgets;

/// 提示浮层当前的业务模式（替代魔法数字，防跨会话串用）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum FilePromptMode {
    #[default]
    None,
    /// 手动输入远端文件路径下载。
    DownloadPath,
    /// 在当前远端目录新建子目录。
    Mkdir { parent_dir: String },
    /// 重命名指定远端文件或目录。
    Rename { path: String },
}

/// 远端目录浏览面板状态。
#[derive(Debug, Default)]
pub(crate) struct RemoteFileBrowserState {
    /// 远端已规范化的当前目录路径（空表示尚未加载过，上传默认落回 `~`）。
    pub(crate) current_path: String,
    /// 当前目录条目（目录优先、忽略大小写字典序）。
    pub(crate) entries: Vec<FileEntry>,
    /// 是否已完成过至少一次目录加载（避免首次开面板重复拉取风暴）。
    pub(crate) loaded_once: bool,
    /// 当前是否存在在途目录列举请求（单飞门禁）。
    pub(crate) loading: bool,
    /// 最近一次目录加载错误（用于空列表时准确区分「目录为空」与「加载失败」）。
    pub(crate) last_error: Option<String>,
    /// 目录列表视图脏标志（在 tick 末统一渲染）。
    pub(crate) dirty: bool,
    /// 待二次确认删除的目标 `(path, display_name)`。
    pub(crate) pending_delete: Option<(String, String)>,
    /// `PromptOverlay` 当前模式。
    pub(crate) prompt_mode: FilePromptMode,
}

impl RemoteFileBrowserState {
    pub(crate) fn reset(&mut self) {
        self.current_path.clear();
        self.entries.clear();
        self.loaded_once = false;
        self.loading = false;
        self.last_error = None;
        self.dirty = true;
        self.pending_delete = None;
        self.prompt_mode = FilePromptMode::None;
    }

    pub(crate) fn clear_transient_interactions(&mut self) {
        self.loading = false;
        self.pending_delete = None;
        self.prompt_mode = FilePromptMode::None;
        self.dirty = true;
    }
}

/// 计算上传目标远端目录：优先当前浏览目录，尚未浏览过时回落 `"~"`。
pub(crate) fn effective_upload_remote_dir(current_path: &str) -> String {
    let trimmed = current_path.trim();
    if trimmed.is_empty() {
        "~".to_string()
    } else {
        trimmed.to_string()
    }
}

fn parent_windows_drive_path(prefix: &str, drive_path: &str) -> Option<String> {
    let bytes = drive_path.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return None;
    }
    let trimmed = drive_path.trim_end_matches(['\\', '/']);
    if trimmed.len() <= 2 {
        return None;
    }
    let sep = if drive_path.contains('\\') || !prefix.is_empty() {
        '\\'
    } else {
        '/'
    };
    let idx = trimmed.rfind(['\\', '/'])?;
    if idx <= 2 {
        Some(format!("{prefix}{}{sep}", &trimmed[..2]))
    } else {
        Some(format!("{prefix}{}", &trimmed[..idx]))
    }
}

fn parent_unc_path(prefix: &str, rest: &str) -> Option<String> {
    let trimmed = rest.trim_end_matches('\\');
    let parts: Vec<&str> = trimmed.split('\\').filter(|s| !s.is_empty()).collect();
    if parts.len() <= 2 {
        return None;
    }
    Some(format!("{prefix}{}", parts[..parts.len() - 1].join(r"\")))
}

/// 计算远端目录的父路径（兼容 POSIX `/a/b`、Windows `C:\a\b`、UNC `\\host\share\sub`，
/// 以及 Windows `std::fs::canonicalize` 返回的 verbatim 前缀 `\\?\C:\a\b` 与 `\\?\UNC\host\share\sub`）。
pub(crate) fn parent_remote_path(current: &str) -> Option<String> {
    let raw = current.trim();
    if raw.is_empty() || raw == "~" || raw == "/" {
        return None;
    }
    // 1) Windows verbatim UNC: `\\?\UNC\server\share\...`
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return parent_unc_path(r"\\?\UNC\", rest);
    }
    // 2) Windows verbatim drive: `\\?\C:\...`
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return parent_windows_drive_path(r"\\?\", rest);
    }
    // 3) Standard Windows drive: `C:\...` or `C:/...`
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return parent_windows_drive_path("", raw);
    }
    // 4) Standard UNC: `\\server\share\...`
    if let Some(rest) = raw.strip_prefix(r"\\") {
        return parent_unc_path(r"\\", rest);
    }
    // 5) POSIX path: `/a/b`
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.rfind('/') {
        Some(0) => Some("/".to_string()),
        Some(idx) => Some(trimmed[..idx].to_string()),
        None => None,
    }
}

/// 校验远端新建目录名 / 重命名目标名（严禁路径分隔符、`.`、`..`、NUL 与超 POSIX 255 字节上限）。
pub(crate) fn validate_remote_entry_name(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("名称不能为空".to_string());
    }
    if trimmed == "." || trimmed == ".." {
        return Err("名称不能为 . 或 ..".to_string());
    }
    if trimmed.chars().any(|c| c == '/' || c == '\\' || c == '\0') {
        return Err("名称不能包含路径分隔符或空字符".to_string());
    }
    if trimmed.len() > 255 {
        return Err("名称长度不能超过 255 字节".to_string());
    }
    Ok(trimmed.to_string())
}

/// 目录排前，同类按名称忽略大小写升序排序（稳定次序）。
pub(crate) fn sort_remote_entries(entries: &mut [FileEntry]) {
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
}

fn entry_display_name(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
}

impl App {
    /// 检查当前会话是否已协商就绪且允许文件浏览与传输操作（连接中/重连中/已结束均拒收）。
    pub(crate) fn can_operate_remote_files(&self) -> bool {
        if !self.session_seen_connected
            || !matches!(self.session_view, SessionView::Negotiated { .. })
        {
            return false;
        }
        let Some(active) = self.session.as_ref() else {
            return false;
        };
        active.handle.is_running() && !active.watch_only && self.tool_perms.allow_file_transfer
    }

    /// 首次打开文件面板或权限放开时按需触发一次初始目录列举（单飞门禁防风暴）。
    pub(crate) fn maybe_fetch_initial_remote_dir(&mut self) {
        if self.file_browser.loaded_once || self.file_browser.loading {
            return;
        }
        if !self.can_operate_remote_files() {
            return;
        }
        let _ = self.request_remote_dir_inner(None, false);
    }

    /// 向远端发起目录列举请求（`silent_hint = true` 时保留刚完成操作的结果文案不被「正在读取…」覆盖）。
    pub(crate) fn request_remote_dir_inner(
        &mut self,
        path: Option<String>,
        silent_hint: bool,
    ) -> Result<()> {
        if !self.can_operate_remote_files() {
            return Ok(());
        }
        let Some(active) = self.session.as_ref() else {
            return Ok(());
        };
        self.file_browser.loading = true;
        self.file_browser.last_error = None;
        self.file_browser.pending_delete = None;
        let _ = self.sync_delete_confirm_bar();
        match active.handle.tools().file_list_remote(path) {
            Ok(()) => {
                if !silent_hint {
                    self.label("FileHint", "正在读取远端目录…")?;
                }
            }
            Err(err) => {
                self.file_browser.loading = false;
                self.file_browser.last_error = Some(err.clone());
                self.file_browser.dirty = true;
                self.label("FileHint", &format!("读取远端目录失败：{err}"))?;
            }
        }
        Ok(())
    }

    /// 返回上级远端目录。
    pub(crate) fn on_file_dir_up(&mut self) -> Result<()> {
        let Some(parent) = parent_remote_path(&self.file_browser.current_path) else {
            return Ok(());
        };
        self.request_remote_dir_inner(Some(parent), false)
    }

    /// 刷新当前远端目录。
    pub(crate) fn on_file_dir_refresh(&mut self) -> Result<()> {
        let path = if self.file_browser.current_path.trim().is_empty() {
            None
        } else {
            Some(self.file_browser.current_path.clone())
        };
        self.request_remote_dir_inner(path, false)
    }

    /// 静默刷新当前远端目录（供新建/删除/重命名成功后刷新列表但不覆盖成功提示）。
    pub(crate) fn refresh_remote_dir_silent(&mut self) -> Result<()> {
        let path = if self.file_browser.current_path.trim().is_empty() {
            None
        } else {
            Some(self.file_browser.current_path.clone())
        };
        self.request_remote_dir_inner(path, true)
    }

    /// 进入选中的远端目录。
    pub(crate) fn on_file_dir_open(&mut self, path: String) -> Result<()> {
        if path.trim().is_empty() {
            return Ok(());
        }
        self.request_remote_dir_inner(Some(path), false)
    }

    /// 直接下载点击的远端文件（走既有冲突策略与乱序对账）。
    pub(crate) fn on_file_entry_download(&mut self, remote_path: String) -> Result<()> {
        self.start_remote_file_download(remote_path)
    }

    /// 打开「新建远端目录」输入浮层。
    pub(crate) fn on_file_mkdir_open(&mut self) -> Result<()> {
        if !self.can_operate_remote_files() {
            return Ok(());
        }
        self.release_pressed_input();
        let parent_dir = effective_upload_remote_dir(&self.file_browser.current_path);
        self.file_browser.prompt_mode = FilePromptMode::Mkdir { parent_dir };
        self.label("PromptTitle", "新建远端目录（输入文件夹名）")?;
        if let Some(box_) = self.find_opt::<TextBox>("PromptInput") {
            let _ = box_.SetText(HSTRING::new());
        }
        self.set_visible("PromptOverlay", true)
    }

    /// 打开「重命名远端文件/目录」输入浮层。
    pub(crate) fn on_file_rename_open(&mut self, path: String, current_name: String) -> Result<()> {
        if !self.can_operate_remote_files() || path.trim().is_empty() {
            return Ok(());
        }
        self.release_pressed_input();
        self.file_browser.prompt_mode = FilePromptMode::Rename { path };
        self.label("PromptTitle", "重命名远端文件或目录")?;
        if let Some(box_) = self.find_opt::<TextBox>("PromptInput") {
            let _ = box_.SetText(HSTRING::from(current_name));
        }
        self.set_visible("PromptOverlay", true)
    }

    /// 展示内联删除二次确认条（防误点直接删远端文件）。
    pub(crate) fn on_file_delete_ask(&mut self, path: String, name: String) -> Result<()> {
        if !self.can_operate_remote_files() || path.trim().is_empty() {
            return Ok(());
        }
        self.file_browser.pending_delete = Some((path, name));
        self.sync_delete_confirm_bar()
    }

    /// 确认删除远端文件/目录。
    pub(crate) fn on_file_delete_confirm(&mut self) -> Result<()> {
        let Some((path, name)) = self.file_browser.pending_delete.take() else {
            return self.sync_delete_confirm_bar();
        };
        self.sync_delete_confirm_bar()?;
        if !self.can_operate_remote_files() {
            return Ok(());
        }
        let Some(active) = self.session.as_ref() else {
            return Ok(());
        };
        match active.handle.tools().file_delete_remote(path) {
            Ok(()) => self.label("FileHint", &format!("正在删除：{name}…"))?,
            Err(err) => self.label("FileHint", &format!("删除失败：{err}"))?,
        }
        Ok(())
    }

    /// 取消待删除确认。
    pub(crate) fn on_file_delete_cancel(&mut self) -> Result<()> {
        self.file_browser.pending_delete = None;
        self.sync_delete_confirm_bar()
    }

    /// 清空已结束（完成/失败/取消）的传输队列记录。
    pub(crate) fn on_file_clear_finished(&mut self) -> Result<()> {
        if let Some(active) = self.session.as_ref() {
            if let Err(err) = active.handle.tools().file_clear_finished() {
                self.label("FileHint", &format!("清理传输记录失败：{err}"))?;
                return Ok(());
            }
            self.transfers = active.handle.tools().file_list_transfers();
        } else {
            self.transfers
                .retain(|t| t.status == TransferStatus::Active);
        }
        // 只保留当前仍活跃任务的 suppressed 占位（已终态记录均已被 core 清除）
        let active_ids: std::collections::HashSet<u64> =
            self.transfers.iter().map(|t| t.id).collect();
        self.transfer_suppressed
            .retain(|id| active_ids.contains(id));
        self.transfers_dirty = true;
        self.label("FileHint", "已清空已结束的传输记录")?;
        self.render_transfers()
    }

    /// 处理非 `TransferUpdated` 的目录与管理结果事件；返回 `Ok(true)` 表示本事件修改了远端目录需要合并刷新。
    pub(crate) fn handle_remote_file_browser_event(&mut self, ev: FileEvent) -> Result<bool> {
        let mut needs_refresh = false;
        match ev {
            FileEvent::RemoteDir {
                path,
                mut entries,
                error,
            } => {
                self.file_browser.loading = false;
                self.file_browser.loaded_once = true;
                if let Some(err) = error {
                    self.file_browser.last_error = Some(err.clone());
                    self.label("FileHint", &format!("读取远端目录失败：{err}"))?;
                    if self.file_browser.current_path.is_empty() && !path.is_empty() {
                        self.file_browser.current_path = path;
                    }
                    self.file_browser.dirty = true;
                } else {
                    self.file_browser.last_error = None;
                    sort_remote_entries(&mut entries);
                    self.file_browser.current_path = path;
                    self.file_browser.entries = entries;
                    self.file_browser.dirty = true;
                    let count = self.file_browser.entries.len();
                    self.label("FileHint", &format!("当前目录共 {count} 项"))?;
                }
            }
            FileEvent::MkdirResult { path, ok, error } => {
                if ok {
                    self.label(
                        "FileHint",
                        &format!("已创建目录：{}", entry_display_name(&path)),
                    )?;
                    needs_refresh = true;
                } else {
                    let msg = error.unwrap_or_else(|| "未知错误".to_string());
                    self.label("FileHint", &format!("新建目录失败：{msg}"))?;
                }
            }
            FileEvent::DeleteResult { path, ok, error } => {
                if self
                    .file_browser
                    .pending_delete
                    .as_ref()
                    .is_some_and(|(p, _)| p == &path)
                {
                    self.file_browser.pending_delete = None;
                    let _ = self.sync_delete_confirm_bar();
                }
                if ok {
                    self.label(
                        "FileHint",
                        &format!("已删除：{}", entry_display_name(&path)),
                    )?;
                    needs_refresh = true;
                } else {
                    let msg = error.unwrap_or_else(|| "未知错误".to_string());
                    self.label("FileHint", &format!("删除失败：{msg}"))?;
                }
            }
            FileEvent::RenameResult {
                path,
                new_path,
                ok,
                error,
            } => {
                if ok {
                    let shown = new_path.as_deref().unwrap_or(&path);
                    self.label(
                        "FileHint",
                        &format!("已重命名为：{}", entry_display_name(shown)),
                    )?;
                    needs_refresh = true;
                } else {
                    let msg = error.unwrap_or_else(|| "未知错误".to_string());
                    self.label("FileHint", &format!("重命名失败：{msg}"))?;
                }
            }
            FileEvent::TransferUpdated(_) => {}
        }
        Ok(needs_refresh)
    }

    /// 同步内联删除确认条显隐与文案。
    pub(crate) fn sync_delete_confirm_bar(&self) -> Result<()> {
        if self.session_host.is_none() {
            return Ok(());
        }
        if let Some((_, name)) = self.file_browser.pending_delete.as_ref() {
            self.label("FileDeleteConfirmText", &format!("确认删除「{name}」？"))?;
            self.set_visible("FileDeleteConfirmBar", true)
        } else {
            self.set_visible("FileDeleteConfirmBar", false)
        }
    }

    /// 渲染远端目录路径栏与条目列表。
    pub(crate) fn render_remote_dir(&mut self) -> Result<()> {
        self.file_browser.dirty = false;
        if self.session_host.is_none() {
            return Ok(());
        }
        let path_display = if self.file_browser.current_path.trim().is_empty() {
            "~".to_string()
        } else {
            self.file_browser.current_path.clone()
        };
        self.label("FileDirPath", &path_display)?;
        let can_operate = self.can_operate_remote_files();
        let has_parent = parent_remote_path(&self.file_browser.current_path).is_some();
        self.set_enabled("FileDirUpBtn", can_operate && has_parent)?;
        self.set_enabled("FileDirRefreshBtn", can_operate)?;
        self.sync_delete_confirm_bar()?;

        let Some(panel) = self.find_opt::<StackPanel>("RemoteDirList") else {
            return Ok(());
        };
        let children = panel_children(&panel)?;
        children.Clear()?;

        if self.file_browser.entries.is_empty() {
            let (title, caption) = if self.file_browser.loading {
                ("正在加载远端目录…", "请稍候")
            } else if self.file_browser.last_error.is_some() {
                ("远端目录加载失败", "可点击右上角刷新重试")
            } else if !self.file_browser.loaded_once {
                (
                    "点击刷新浏览远端目录",
                    "可直接进入目录、下载、新建、重命名或删除",
                )
            } else {
                ("此目录为空", "可点击上方 ↑ 上传文件至此目录，或新建目录")
            };
            children.Append(&as_ui_element(&widgets::empty_hint(title, caption)?)?)?;
            return Ok(());
        }

        // 单次最多渲染 200 条防止超大目录卡顿 UI 线程
        for entry in self.file_browser.entries.iter().take(200) {
            let subtitle = if entry.is_dir {
                "文件夹".to_string()
            } else {
                super::tools::fmt_bytes(entry.size)
            };
            let (row, open_btn, rename_btn, delete_btn) =
                widgets::remote_file_row(entry.is_dir, &entry.name, &subtitle, can_operate)?;
            {
                let sender = self.sender();
                let path = entry.path.clone();
                let is_dir = entry.is_dir;
                open_btn.Click(RoutedEventHandler::new(move |_, _| {
                    let act = if is_dir {
                        Action::FileDirOpen(path.clone())
                    } else {
                        Action::FileEntryDownload(path.clone())
                    };
                    sender.send(Event::Click(act));
                    Ok(())
                }))?;
            }
            {
                let sender = self.sender();
                let path = entry.path.clone();
                let name = entry.name.clone();
                rename_btn.Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::FileRenameOpen(
                        path.clone(),
                        name.clone(),
                    )));
                    Ok(())
                }))?;
            }
            {
                let sender = self.sender();
                let path = entry.path.clone();
                let name = entry.name.clone();
                delete_btn.Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::FileDeleteAsk(
                        path.clone(),
                        name.clone(),
                    )));
                    Ok(())
                }))?;
            }
            children.Append(&as_ui_element(&row)?)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tools_files_tests.rs"]
mod tests;
