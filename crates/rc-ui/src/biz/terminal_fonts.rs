//! W3 远程终端字体管理：本地/远程字体选择状态机、按设备隔离的磁盘缓存（LRU 16）、
//! SFNT 魔数校验与 XAML `FontFamily` 安全拼接。
//!
//! 纯逻辑无 GUI 依赖，与 macOS 端 `terminal.js` / `tools_terminal.rs` 口径完全对齐：
//! - 字体来源：`default` / `local` / `remote`；
//! - 字号范围：持久化支持 `10..=28`（默认 `13`），UI 滑块范围 `11..=24`；
//! - 磁盘缓存：`<config_dir>/terminal-fonts/`，按 `(device_key, font_id)` 隔离，最多保留 16 个文件。

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rc_client_core::app_prefs::{
    AppPrefs, TerminalPrefsPatch, DEFAULT_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE,
    MIN_TERMINAL_FONT_SIZE,
};
use rc_tools::fonts::{TerminalFontInfo, MAX_REMOTE_FONT_BYTES};
use sha2::{Digest, Sha256};

/// 默认终端等宽字体回退栈（Windows 原生等宽字体，与旧 `TerminalView` 一致）。
pub const DEFAULT_TERMINAL_FONT_STACK: &str = "Cascadia Mono, Consolas, Courier New";
/// UI 滑块允许的最小字号（与 macOS 终端设置弹窗一致）。
pub const UI_MIN_TERMINAL_FONT_SIZE: u16 = 11;
/// UI 滑块允许的最大字号（与 macOS 终端设置弹窗一致）。
pub const UI_MAX_TERMINAL_FONT_SIZE: u16 = 24;
/// 远程字体本地磁盘缓存上限（与 macOS `MAX_DISK_CACHED_TERMINAL_FONTS = 16` 一致）。
pub const MAX_DISK_CACHED_FONTS: usize = 16;

const RENAME_MAX_ATTEMPTS: usize = 6;
const RENAME_RETRY_DELAY: Duration = Duration::from_millis(15);

static FONT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// 终端字体来源（对齐 core `AppPrefs::terminal_font_source`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TerminalFontSource {
    /// 默认系统等宽字体栈。
    #[default]
    Default,
    /// 本机已安装字体。
    Local,
    /// 从被控端拉取并缓存的远程字体。
    Remote,
}

impl TerminalFontSource {
    /// 从 `AppPrefs` 持久化字符串解析（未知值安全回落 `Default`）。
    pub fn from_pref(raw: &str) -> Self {
        match raw.trim() {
            "local" => Self::Local,
            "remote" => Self::Remote,
            _ => Self::Default,
        }
    }
}

/// 校验单个不透明字体缓存标识（拒绝空串、超长与路径穿越字符）。
pub fn sanitize_cached_font_id(font_id: &str) -> Result<String, String> {
    let clean = font_id.trim();
    if clean.is_empty()
        || clean.len() > 64
        || !clean
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("非法的终端字体缓存标识".to_string());
    }
    Ok(clean.to_string())
}

/// 生成按设备键隔离的远程字体磁盘缓存键（SHA-256 截断 128 位小写十六进制，命名空间互斥，防跨设备碰撞与大小写歧义）。
pub fn device_scoped_font_cache_key(
    device_key: Option<&str>,
    font_id: &str,
) -> Result<String, String> {
    let clean_id = sanitize_cached_font_id(font_id)?;
    let mut hasher = Sha256::new();
    let prefix = match device_key.map(str::trim).filter(|s| !s.is_empty()) {
        Some(dk) => {
            hasher.update(b"dev\0");
            hasher.update(dk.as_bytes());
            hasher.update(b"\0");
            hasher.update(clean_id.as_bytes());
            "d_"
        }
        None => {
            hasher.update(b"unscoped\0");
            hasher.update(clean_id.as_bytes());
            "u_"
        }
    };
    let digest = hasher.finalize();
    let mut out = String::with_capacity(34);
    out.push_str(prefix);
    for b in &digest[..16] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

/// 校验远程字体原始字节的 SFNT/OpenType 魔数与体积边界，返回对应标准扩展名（`"ttf"` 或 `"otf"`）。
pub fn validate_sfnt_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 12 || (bytes.len() as u64) > MAX_REMOTE_FONT_BYTES {
        return None;
    }
    match &bytes[0..4] {
        [0x00, 0x01, 0x00, 0x00] | b"true" => Some("ttf"),
        b"OTTO" => Some("otf"),
        _ => None,
    }
}

/// 终端远程字体缓存根目录（`<config_dir>/terminal-fonts`）。
pub fn terminal_font_cache_dir() -> PathBuf {
    rc_client_core::config_paths::config_dir().join("terminal-fonts")
}

/// 原子写入远程字体到指定缓存目录并执行 16 文件 LRU 淘汰；返回落盘路径。
pub fn save_cached_remote_font_to_dir(
    dir: &Path,
    scoped_key: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    let clean_key = sanitize_cached_font_id(scoped_key)?;
    let ext =
        validate_sfnt_magic(bytes).ok_or_else(|| "远程字体格式不受支持或数据损坏".to_string())?;
    fs::create_dir_all(dir).map_err(|e| format!("创建终端字体缓存目录失败：{e}"))?;

    let target = dir.join(format!("{clean_key}.{ext}"));
    let alt_ext = if ext == "ttf" { "otf" } else { "ttf" };
    let sibling = dir.join(format!("{clean_key}.{alt_ext}"));

    let seq = FONT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(
        "{clean_key}.{ext}.tmp.{}.{seq}",
        std::process::id()
    ));
    fs::write(&tmp, bytes).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("写入远程字体缓存失败：{e}")
    })?;
    if let Err(e) = rename_with_retry(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("提交远程字体缓存失败：{e}"));
    }
    let _ = fs::remove_file(&sibling);
    evict_excess_cached_fonts(dir, &target);
    Ok(target)
}

/// 在指定缓存目录查找已落盘且魔数与扩展名匹配的远程字体文件，并刷新 mtime 维持真实 LRU。
pub fn find_cached_remote_font_in_dir(dir: &Path, scoped_key: &str) -> Option<PathBuf> {
    let clean_key = sanitize_cached_font_id(scoped_key).ok()?;
    for ext in ["ttf", "otf"] {
        let candidate = dir.join(format!("{clean_key}.{ext}"));
        let Ok(mut file) = File::open(&candidate) else {
            continue;
        };
        let Ok(meta) = file.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() < 12 || meta.len() > MAX_REMOTE_FONT_BYTES {
            continue;
        }
        let mut header = [0u8; 12];
        if file.read_exact(&mut header).is_ok() && validate_sfnt_magic(&header) == Some(ext) {
            drop(file);
            if let Ok(w) = OpenOptions::new().write(true).open(&candidate) {
                let _ = w.set_modified(SystemTime::now());
            }
            return Some(candidate);
        }
    }
    None
}

fn rename_with_retry(src: &Path, dst: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..RENAME_MAX_ATTEMPTS {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e)
                if matches!(e.kind(), ErrorKind::PermissionDenied)
                    || matches!(e.raw_os_error(), Some(5 | 32 | 33)) =>
            {
                last_err = Some(e);
                if attempt + 1 < RENAME_MAX_ATTEMPTS {
                    std::thread::sleep(RENAME_RETRY_DELAY);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

fn same_cache_filename(a: &Path, b: &Path) -> bool {
    match (a.file_name(), b.file_name()) {
        (Some(na), Some(nb)) => na
            .to_string_lossy()
            .eq_ignore_ascii_case(&nb.to_string_lossy()),
        _ => a == b,
    }
}

fn evict_excess_cached_fonts(dir: &Path, keep: &Path) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = rd
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let ext = path.extension().and_then(|s| s.to_str())?;
            if !matches!(ext, "ttf" | "otf" | "font") {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            Some((mtime, path))
        })
        .collect();
    if files.len() <= MAX_DISK_CACHED_FONTS {
        return;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut to_remove = files.len() - MAX_DISK_CACHED_FONTS;
    for (_, old_path) in files {
        if to_remove == 0 {
            break;
        }
        if same_cache_filename(&old_path, keep) {
            continue;
        }
        if fs::remove_file(&old_path).is_ok() {
            to_remove -= 1;
        }
    }
}

/// 净化 XAML `FontFamily` 家族名称（去除控制字符、URI 路径分隔符、XAML 标记/扩展字符，防止注入与解析错误）。
pub fn sanitize_xaml_font_family(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let clean: String = s
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    c,
                    ',' | ';' | '#' | '/' | '\\' | ':' | '"' | '\'' | '<' | '>' | '&' | '{' | '}'
                )
        })
        .take(128)
        .collect();
    let trimmed = clean.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// 构造传给 XAML `FontFamily` 的安全字体栈字符串。
pub fn build_xaml_font_family_stack(
    source: TerminalFontSource,
    family: Option<&str>,
    remote_ready: bool,
) -> String {
    match source {
        TerminalFontSource::Default => DEFAULT_TERMINAL_FONT_STACK.to_string(),
        TerminalFontSource::Local => match sanitize_xaml_font_family(family) {
            Some(fam) => format!("{fam}, {DEFAULT_TERMINAL_FONT_STACK}"),
            None => DEFAULT_TERMINAL_FONT_STACK.to_string(),
        },
        TerminalFontSource::Remote => {
            if !remote_ready {
                return DEFAULT_TERMINAL_FONT_STACK.to_string();
            }
            match sanitize_xaml_font_family(family) {
                Some(fam) => format!("{fam}, {DEFAULT_TERMINAL_FONT_STACK}"),
                None => DEFAULT_TERMINAL_FONT_STACK.to_string(),
            }
        }
    }
}

/// 在已扫描的本机字体列表里查找同名家族（用于远程字体与本机已有字体无缝命中或回退提示）。
pub fn has_local_font_family(local_fonts: &[TerminalFontInfo], family: &str) -> bool {
    let needle = family.trim();
    !needle.is_empty()
        && local_fonts
            .iter()
            .any(|info| info.family.eq_ignore_ascii_case(needle))
}

/// W3 终端字体配置与应用状态（单一真相源：已应用配置 + 弹窗草稿 + 拉取防重/反乱序状态）。
#[derive(Debug, Clone)]
pub struct TerminalFontState {
    // ── 已生效配置（来自 AppPrefs） ──
    pub source: TerminalFontSource,
    pub family: Option<String>,
    pub font_id: Option<String>,
    pub size: u16,

    // ── 弹窗编辑草稿 ──
    pub modal_open: bool,
    pub draft_source: TerminalFontSource,
    pub draft_family: Option<String>,
    pub draft_font_id: Option<String>,
    pub draft_size: u16,
    pub search_query: String,
    pub monospace_only: bool,

    // ── 字体目录与远程拉取状态 ──
    pub local_fonts: Vec<TerminalFontInfo>,
    pub local_loaded: bool,
    pub local_loading: bool,
    pub remote_fonts: Vec<TerminalFontInfo>,
    pub remote_loaded: bool,
    pub remote_loading: bool,
    pub remote_fetch_seq: u64,
    /// 当前在途远程字体拉取：`(seq, font_id, family)`。
    pub remote_fetch_in_flight: Option<(u64, String, String)>,
    /// 当前已在本进程成功加载的远程字体 `(font_id, family)`。
    pub loaded_remote_font: Option<(String, String)>,
    /// 非阻塞降级提示（如 XAML Islands 未能直接绑定 GDI 私有字体时引导打开字体目录）。
    pub fallback_notice: Option<String>,
    /// 弹窗内状态/错误提示。
    pub status_message: Option<String>,
}

impl Default for TerminalFontState {
    fn default() -> Self {
        Self {
            source: TerminalFontSource::Default,
            family: None,
            font_id: None,
            size: DEFAULT_TERMINAL_FONT_SIZE,
            modal_open: false,
            draft_source: TerminalFontSource::Default,
            draft_family: None,
            draft_font_id: None,
            draft_size: DEFAULT_TERMINAL_FONT_SIZE,
            search_query: String::new(),
            monospace_only: true,
            local_fonts: Vec::new(),
            local_loaded: false,
            local_loading: false,
            remote_fonts: Vec::new(),
            remote_loaded: false,
            remote_loading: false,
            remote_fetch_seq: 0,
            remote_fetch_in_flight: None,
            loaded_remote_font: None,
            fallback_notice: None,
            status_message: None,
        }
    }
}

impl TerminalFontState {
    /// 创建默认字体状态。
    pub fn new() -> Self {
        Self::default()
    }

    /// 从 `AppPrefs` 同步已持久化字体偏好；若来源或 `font_id` 发生变化则自动作废旧远程拉取态。
    pub fn sync_from_prefs(&mut self, prefs: &AppPrefs) {
        let next_source = TerminalFontSource::from_pref(&prefs.terminal_font_source);
        let next_family = if next_source == TerminalFontSource::Default {
            None
        } else {
            sanitize_xaml_font_family(prefs.terminal_font_family.as_deref())
        };
        let next_font_id = if next_source == TerminalFontSource::Default {
            None
        } else {
            prefs
                .terminal_font_id
                .as_deref()
                .and_then(|id| sanitize_cached_font_id(id).ok())
        };

        let target_changed = self.source != next_source || self.font_id != next_font_id;
        self.source = next_source;
        self.family = next_family;
        self.font_id = next_font_id;
        self.size = prefs
            .terminal_font_size
            .clamp(MIN_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE);

        if target_changed {
            self.remote_fetch_seq = self.remote_fetch_seq.wrapping_add(1);
            self.remote_fetch_in_flight = None;
            self.fallback_notice = None;
            if self.source != TerminalFontSource::Remote
                || self
                    .loaded_remote_font
                    .as_ref()
                    .is_none_or(|(loaded_id, _)| {
                        Some(loaded_id.as_str()) != self.font_id.as_deref()
                    })
            {
                self.loaded_remote_font = None;
            }
        }
    }

    /// 切换目标设备或新会话时清理远端字体目录与在途拉取（保留本机字体缓存与用户偏好）。
    pub fn reset_remote_for_session(&mut self) {
        self.remote_fonts.clear();
        self.remote_loaded = false;
        self.remote_loading = false;
        self.remote_fetch_seq = self.remote_fetch_seq.wrapping_add(1);
        self.remote_fetch_in_flight = None;
        self.loaded_remote_font = None;
        self.fallback_notice = None;
        self.status_message = None;
    }

    /// 打开字体设置弹窗：以当前生效配置初始化草稿。
    pub fn open_modal(&mut self) {
        self.modal_open = true;
        self.draft_source = self.source;
        self.draft_family = self.family.clone();
        self.draft_font_id = self.font_id.clone();
        self.draft_size = self
            .size
            .clamp(UI_MIN_TERMINAL_FONT_SIZE, UI_MAX_TERMINAL_FONT_SIZE);
        self.search_query.clear();
        self.status_message = None;
    }

    /// 关闭字体设置弹窗并丢弃未保存草稿。
    pub fn close_modal(&mut self) {
        self.modal_open = false;
        self.status_message = None;
    }

    /// 切换草稿来源页签（默认 / 本地 / 远程），切换不同来源时清空草稿选定项防跨源污染。
    pub fn set_draft_source(&mut self, source: TerminalFontSource) {
        if self.draft_source == source {
            return;
        }
        self.draft_source = source;
        if source == self.source {
            self.draft_family = self.family.clone();
            self.draft_font_id = self.font_id.clone();
        } else {
            self.draft_family = None;
            self.draft_font_id = None;
        }
        self.status_message = None;
    }

    /// 在草稿中选中某项本地或远程字体。
    pub fn select_draft_font(
        &mut self,
        source: TerminalFontSource,
        font_id: String,
        family: String,
    ) {
        self.draft_source = source;
        self.draft_font_id = sanitize_cached_font_id(&font_id).ok();
        self.draft_family = sanitize_xaml_font_family(Some(&family));
        self.status_message = None;
    }

    /// 调整草稿字号（限制在 UI 范围 `11..=24`）。
    pub fn set_draft_size(&mut self, size: u16) {
        self.draft_size = size.clamp(UI_MIN_TERMINAL_FONT_SIZE, UI_MAX_TERMINAL_FONT_SIZE);
    }

    /// 恢复默认草稿（系统等宽 + 13px）。
    pub fn reset_draft_to_default(&mut self) {
        self.draft_source = TerminalFontSource::Default;
        self.draft_family = None;
        self.draft_font_id = None;
        self.draft_size = DEFAULT_TERMINAL_FONT_SIZE;
        self.status_message = None;
    }

    /// 按当前搜索词与等宽过滤条件筛选当前来源的字体列表。
    pub fn filtered_draft_fonts(&self) -> Vec<&TerminalFontInfo> {
        let list = match self.draft_source {
            TerminalFontSource::Local => &self.local_fonts,
            TerminalFontSource::Remote => &self.remote_fonts,
            TerminalFontSource::Default => return Vec::new(),
        };
        let q = self.search_query.trim().to_ascii_lowercase();
        list.iter()
            .filter(|info| !self.monospace_only || info.monospace)
            .filter(|info| q.is_empty() || info.family.to_ascii_lowercase().contains(&q))
            .collect()
    }

    /// 校验草稿并构造用于持久化的 [`TerminalPrefsPatch`]。
    pub fn build_draft_patch(&self) -> Result<TerminalPrefsPatch, String> {
        let size = self
            .draft_size
            .clamp(MIN_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE);
        match self.draft_source {
            TerminalFontSource::Default => Ok(TerminalPrefsPatch {
                terminal_font_source: Some("default".to_string()),
                terminal_font_family: None,
                terminal_font_id: None,
                clear_font: Some(true),
                terminal_font_size: Some(size),
            }),
            TerminalFontSource::Local => {
                let family = sanitize_xaml_font_family(self.draft_family.as_deref())
                    .ok_or_else(|| "请先从本机字体列表中选择一款字体".to_string())?;
                // 显式传空串让 AppPrefs 清空旧 remote font_id，避免残留陈旧标识
                let id_value = self.draft_font_id.clone().unwrap_or_default();
                Ok(TerminalPrefsPatch {
                    terminal_font_source: Some("local".to_string()),
                    terminal_font_family: Some(family),
                    terminal_font_id: Some(id_value),
                    clear_font: Some(false),
                    terminal_font_size: Some(size),
                })
            }
            TerminalFontSource::Remote => {
                let family = sanitize_xaml_font_family(self.draft_family.as_deref())
                    .ok_or_else(|| "请先从远程字体列表中选择一款字体".to_string())?;
                let font_id = self
                    .draft_font_id
                    .as_deref()
                    .and_then(|id| sanitize_cached_font_id(id).ok())
                    .ok_or_else(|| "请先从远程字体列表中选择一款有效字体".to_string())?;
                Ok(TerminalPrefsPatch {
                    terminal_font_source: Some("remote".to_string()),
                    terminal_font_family: Some(family),
                    terminal_font_id: Some(font_id),
                    clear_font: Some(false),
                    terminal_font_size: Some(size),
                })
            }
        }
    }

    /// 当前生效的 XAML `FontFamily` 字符串。
    pub fn effective_xaml_font_family(&self) -> String {
        let remote_ready = match (&self.font_id, &self.family, &self.loaded_remote_font) {
            (Some(id), _, Some((loaded_id, _))) if id == loaded_id => true,
            (_, Some(fam), _) if has_local_font_family(&self.local_fonts, fam) => true,
            _ => false,
        };
        build_xaml_font_family_stack(self.source, self.family.as_deref(), remote_ready)
    }

    /// 当前生效字号（浮点，供 XAML `FontSize` 使用）。
    pub fn effective_font_size(&self) -> f64 {
        f64::from(
            self.size
                .clamp(MIN_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE),
        )
    }

    /// 标记开始异步拉取一款远程字体（同 `font_id` 已在途时返回 `None` 防重复拉取风暴）。
    pub fn begin_remote_font_fetch(&mut self, font_id: &str, family: &str) -> Option<u64> {
        let clean_id = sanitize_cached_font_id(font_id).ok()?;
        let clean_fam = sanitize_xaml_font_family(Some(family))?;
        if self
            .remote_fetch_in_flight
            .as_ref()
            .is_some_and(|(_, inflight_id, _)| inflight_id == &clean_id)
        {
            return None;
        }
        self.remote_fetch_seq = self.remote_fetch_seq.wrapping_add(1);
        let seq = self.remote_fetch_seq;
        self.remote_fetch_in_flight = Some((seq, clean_id, clean_fam));
        Some(seq)
    }

    /// 处理异步远程字体拉取完成事件；严格按 `(seq, font_id)` 门禁，彻底杜绝跨会话/切字体乱序污染。
    pub fn on_remote_font_loaded(
        &mut self,
        seq: u64,
        font_id: &str,
        family: &str,
        ok: bool,
        gdi_loaded: bool,
        error: Option<&str>,
    ) -> bool {
        if seq != self.remote_fetch_seq {
            return false;
        }
        let matches_inflight =
            self.remote_fetch_in_flight
                .as_ref()
                .is_some_and(|(inflight_seq, inflight_id, _)| {
                    *inflight_seq == seq && inflight_id == font_id
                });
        if !matches_inflight {
            return false;
        }
        self.remote_fetch_in_flight = None;
        if !ok {
            self.status_message = Some(
                error
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("远程字体拉取失败，已回退系统等宽字体")
                    .to_string(),
            );
            return false;
        }
        self.commit_remote_font_result(font_id, family, gdi_loaded)
    }

    fn commit_remote_font_result(&mut self, font_id: &str, family: &str, gdi_loaded: bool) -> bool {
        let clean_fam = sanitize_xaml_font_family(Some(family))
            .or_else(|| self.family.clone())
            .unwrap_or_default();
        let has_local = has_local_font_family(&self.local_fonts, &clean_fam);
        if has_local {
            self.loaded_remote_font = Some((font_id.to_string(), clean_fam));
            self.fallback_notice = None;
            self.status_message = None;
            true
        } else if gdi_loaded {
            self.loaded_remote_font = Some((font_id.to_string(), clean_fam));
            self.fallback_notice = Some(
                "已缓存并注册远程字体；若 XAML 渲染未立即切换，可点击「打开字体目录」安装到系统"
                    .to_string(),
            );
            self.status_message = None;
            true
        } else {
            self.loaded_remote_font = None;
            self.fallback_notice = Some(format!(
                "已缓存远程字体「{clean_fam}」，当前回退至默认等宽字体（可打开字体目录安装）"
            ));
            false
        }
    }
}

#[cfg(test)]
#[path = "terminal_fonts_tests.rs"]
mod tests;
