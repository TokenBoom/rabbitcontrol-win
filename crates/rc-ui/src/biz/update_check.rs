//! Windows 主界面本机自动更新包装层（复用 `rc_appcore::updater` 共享下载、校验与目录管理核心）。

#![deny(missing_docs)]

use std::path::{Path, PathBuf};

pub use rc_appcore::updater::{
    cleanup_stale_installers, download_update_package, format_bytes, prepare_download_path,
    CURRENT_VERSION, ISSUES_URL, REPO_URL,
};

/// 更新说明在弹窗里最多显示这么多字符。
const NOTES_LIMIT: usize = 1200;

/// 一次检查的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCheck {
    /// 最新发布版本号（不含前导 `v`）；仓库尚无 Release 时为 `None`。
    pub latest: Option<String>,
    /// Releases 页面地址。
    pub url: String,
    /// 是否比当前版本新。
    pub is_newer: bool,
    /// 发布标题（Release 没填标题时是 tag）。
    pub title: String,
    /// 更新说明（Markdown 原文）。
    pub notes: String,
    /// 发布时间（RFC 3339 原文；没取到为空串）。
    pub published_at: String,
    /// 本机对应的安装包下载地址；Release 里没有就为 `None`，改开发布页面。
    pub download_url: Option<String>,
    /// 选中安装包的文件名（用于扩展名判定与临时文件命名）。
    pub asset_name: Option<String>,
    /// 选中安装包的文件字节数。
    pub asset_size: u64,
    /// 选中安装包对应的 64 位小写 SHA-256 校验摘要（来自 `SHA256SUMS.txt` 或 `.sha256`）。
    pub sha256: Option<String>,
}

/// 校验并执行安装动作后的结果分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    /// 已拉起安装程序，主进程应立即优雅退出以释放可执行文件占用。
    InstallerLaunched,
    /// 已打开便携包所在目录，由用户手动解压覆盖。
    PortableReady(PathBuf),
}

impl UpdateCheck {
    /// 设置页「更新」行显示的状态文案。
    pub fn status_text(&self) -> String {
        match &self.latest {
            None => format!("尚无发布版本（当前 {CURRENT_VERSION}）"),
            Some(version) if self.is_newer => format!("新版本 {version} 可用：{}", self.url),
            Some(_) => format!("已是最新版本 {CURRENT_VERSION}"),
        }
    }

    /// 弹窗里的发布日期（`2026-11-28`）：取 RFC 3339 时间的前 10 位，取不到就原样显示。
    pub fn published_date(&self) -> String {
        self.published_at
            .get(..10)
            .unwrap_or(&self.published_at)
            .to_string()
    }

    /// 结合「更新加速镜像前缀」后的有效安装包下载地址；无安装包直链时回退发布页面。
    pub fn effective_install_url(&self, mirror_url: &str) -> String {
        match &self.download_url {
            Some(url) => rc_client_core::updater::apply_mirror_prefix(mirror_url, url)
                .unwrap_or_else(|_| url.to_string()),
            None => self.url.clone(),
        }
    }

    /// 选中的安装包是否为可直接静默拉起的 `.exe` 安装程序。
    pub fn is_setup_exe(&self) -> bool {
        self.asset_name
            .as_deref()
            .is_some_and(|name| name.to_ascii_lowercase().ends_with(".exe"))
    }
}

/// 检查 GitHub Releases 是否有新版本（支持直连失败后按镜像前缀回退重试，并拉取 SHA-256 摘要）。
pub fn check_with_mirror(mirror_url: &str) -> Result<UpdateCheck, String> {
    match rc_appcore::updater::fetch_latest_release(mirror_url)? {
        Some(info) => Ok(build_update_check(info)),
        None => Ok(empty_release_check()),
    }
}

fn empty_release_check() -> UpdateCheck {
    UpdateCheck {
        latest: None,
        url: format!("https://github.com/{}/releases", rc_appcore::updater::REPO),
        is_newer: false,
        title: String::new(),
        notes: String::new(),
        published_at: String::new(),
        download_url: None,
        asset_name: None,
        asset_size: 0,
        sha256: None,
    }
}

fn build_update_check(info: rc_client_core::updater::ReleaseInfo) -> UpdateCheck {
    let selected = rc_appcore::updater::pick_installer(&info.assets).cloned();
    UpdateCheck {
        is_newer: rc_client_core::updater::is_newer_version(&info.version, CURRENT_VERSION),
        url: info.html_url.clone(),
        latest: Some(info.version.clone()),
        title: if info.title.trim().is_empty() {
            info.tag.clone()
        } else {
            info.title.clone()
        },
        notes: info.notes.clone(),
        published_at: info.published_at.clone(),
        download_url: selected.as_ref().map(|a| a.download_url.clone()),
        asset_name: selected.as_ref().map(|a| a.name.clone()),
        asset_size: selected.as_ref().map_or(0, |a| a.size),
        sha256: selected.and_then(|a| a.sha256),
    }
}

/// 启动已完成 SHA-256 校验的安装包（`.exe` 经重解析点、PE 防降级与 Authenticode 策略复核后静默升级，`.zip` 打开资源管理器定位）。
pub fn install_verified_package(path: &Path, is_setup_exe: bool) -> Result<InstallOutcome, String> {
    if is_setup_exe {
        rc_win32core::wintrust::validate_local_disk_path(path)?;
        rc_win32core::session_probe::verify_no_reparse_points(path)?;
        let pe_raw = rc_win32core::pe_version::read_pe_file_version(path)?;
        let _ = rc_appcore::updater::check_pe_version_upgrade(&pe_raw, CURRENT_VERSION, None)?;
        rc_win32core::wintrust::verify_installer_authenticode_policy(path, None)?;
        crate::ui::shell::launch_installer(path, "/SP- /SILENT /NORESTART /RC_AUTOUPDATE")?;
        Ok(InstallOutcome::InstallerLaunched)
    } else {
        crate::ui::shell::reveal_in_explorer(path)?;
        Ok(InstallOutcome::PortableReady(path.to_path_buf()))
    }
}

/// 把 Release 的 Markdown 更新说明整理成适合纯文本显示的样子。
pub fn plain_notes(markdown: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut in_code = false;
    for raw in markdown.lines() {
        let line = raw.trim();
        if line.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            lines.push(line.to_string());
            continue;
        }
        if line.is_empty() {
            if lines.last().is_some_and(|last| !last.is_empty()) {
                lines.push(String::new());
            }
            continue;
        }
        let text = strip_links(line);
        let text = text.trim();
        let heading = ["### ", "## ", "# "].iter().find_map(|marker| {
            text.strip_prefix(marker)
                .map(|rest| format!("【{}】", rest.trim()))
        });
        let body = heading.unwrap_or_else(|| text.to_string());
        let body = body
            .strip_prefix("- ")
            .or_else(|| body.strip_prefix("* "))
            .map_or(body.clone(), |item| format!("• {item}"));
        lines.push(body);
    }
    while lines.last().is_some_and(|last| last.is_empty()) {
        lines.pop();
    }
    truncate_chars(&lines.join("\n"), NOTES_LIMIT)
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(limit).collect();
    cut.push('…');
    cut
}

fn strip_links(line: &str) -> String {
    let mut out = String::new();
    let mut index = 0;
    while index < line.len() {
        let rest = &line[index..];
        if rest.starts_with("![") {
            if let Some((_, end)) = bracket_link(rest) {
                index += end;
                continue;
            }
        }
        if rest.starts_with('[') {
            if let Some((text, end)) = bracket_link(rest) {
                out.push_str(&text);
                index += end;
                continue;
            }
        }
        let ch = rest.chars().next().unwrap_or(' ');
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn bracket_link(text: &str) -> Option<(String, usize)> {
    let close = text.find(']')?;
    let after = &text[close + 1..];
    if !after.starts_with('(') {
        return None;
    }
    let paren = after.find(')')?;
    Some((text[1..close].to_string(), close + 1 + paren + 1))
}

#[cfg(test)]
#[path = "update_check_tests.rs"]
mod tests;
