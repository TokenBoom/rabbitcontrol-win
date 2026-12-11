//! 运行日志（设置页「日志」）：主界面、后台被控进程、守护服务共用的一套。
//!
//! - **分级**：`tracing` 事件按 [`LogLevel`] 过滤（错误 / 警告 / 信息 / 调试），运行期可改。
//!   「调试」只放开 RabbitControl 自己的模块（目标名以 `rc_` 开头）；第三方库（tokio /
//!   quinn / rustls…）最多记到「信息」，免得刷屏。
//! - **落盘**：`<配置目录>\logs\<程序>.log`，本地时间戳。当前文件写满 [`MAX_FILE_BYTES`]
//!   或者跨了天就另起一个，旧文件改名带上时间戳；调试构建同时打到标准错误。
//! - **保留**：[`cleanup_in`] 按保留天数删除旧的轮转文件（当前文件不动），每个程序另有份数
//!   上限，两个条件一起把磁盘占用封顶。
//! - **开关**：关着时事件不落盘（文件句柄留着，重新打开就续写），不用重启。
//! - **一键清空**：[`clear_all`] 把三个程序的当前日志截成空文件、轮转文件全删。别的进程正
//!   写着的文件只能截断不能删（它还要接着写）。
//!
//! 日志里不写令牌、密码、证书内容；各处打点时要守住这条。

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing_subscriber::fmt::format::Writer as FmtWriter;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::{Context, Filter};
use tracing_subscriber::prelude::*;

/// 会写日志的程序（也是日志文件名的前缀）。
pub const KINDS: [&str; 3] = ["gui", "agent", "daemon"];
/// 单个日志文件写满这么多字节就另起一个。
pub const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// 每个程序最多留多少个轮转文件（当前文件不算）。
pub const MAX_ROTATED_PER_KIND: usize = 10;
/// 默认保留天数。
pub const DEFAULT_RETENTION_DAYS: u32 = 7;
/// 启动时发现当前日志这么久没写过了，就归档另起一份（不让一次运行横跨太多天）。
const STALE_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// 日志级别；数值越大越啰嗦。
///
/// 读偏好时宽容处理：文件里写了不认识的值按默认（信息），不该因此读不出整个偏好文件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase", from = "String")]
pub enum LogLevel {
    /// 只记错误。
    Error,
    /// 错误和警告。
    Warn,
    /// 常规运行信息（默认）。
    #[default]
    Info,
    /// 细节；只放开自己的模块。
    Debug,
}

impl From<String> for LogLevel {
    fn from(raw: String) -> Self {
        Self::parse(&raw)
    }
}

impl LogLevel {
    /// 全部级别，从低到高（下拉框的顺序）。
    pub const ALL: [LogLevel; 4] = [Self::Error, Self::Warn, Self::Info, Self::Debug];

    /// 设置页下拉框里的文案。
    pub fn label(self) -> &'static str {
        match self {
            Self::Error => "错误",
            Self::Warn => "警告",
            Self::Info => "信息",
            Self::Debug => "调试",
        }
    }

    /// 级别的高低（用于比较）；`tracing` 的级别也用这套换算。
    fn rank(self) -> u8 {
        match self {
            Self::Error => 0,
            Self::Warn => 1,
            Self::Info => 2,
            Self::Debug => 3,
        }
    }

    /// 从保存的字符串读回来；不认识的按默认（信息）。
    fn parse(raw: &str) -> Self {
        match raw.trim() {
            "error" => Self::Error,
            "warn" | "warning" => Self::Warn,
            "debug" => Self::Debug,
            _ => Self::Info,
        }
    }
}

fn rank_of(level: &tracing::Level) -> u8 {
    match *level {
        tracing::Level::ERROR => 0,
        tracing::Level::WARN => 1,
        tracing::Level::INFO => 2,
        tracing::Level::DEBUG => 3,
        tracing::Level::TRACE => 4,
    }
}

/// 日志设置（来自主界面自己的偏好文件；后台进程启动时读同一份）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogConfig {
    /// 是否记录。
    pub enabled: bool,
    /// 最低级别。
    pub level: LogLevel,
    /// 轮转文件保留几天；`0` = 一直留着。
    pub retention_days: u32,
}

/// 日志目录：配置目录下的 `logs`。
pub fn logs_dir() -> PathBuf {
    rc_client_core::app_prefs::default_prefs_path().with_file_name("logs")
}

/// 某个程序当前的日志文件。
pub fn current_file(kind: &str) -> PathBuf {
    logs_dir().join(format!("{kind}.log"))
}

// ===== 过滤 =====

struct FilterState {
    enabled: Arc<AtomicBool>,
    min_level: Arc<AtomicU8>,
}

static STATE: OnceLock<FilterState> = OnceLock::new();

fn state() -> &'static FilterState {
    STATE.get_or_init(|| FilterState {
        enabled: Arc::new(AtomicBool::new(true)),
        min_level: Arc::new(AtomicU8::new(LogLevel::Info.rank())),
    })
}

/// 按进程内的两个原子量实时过滤；每次事件都问一遍，改了设置立刻生效。
#[derive(Clone)]
struct DynamicFilter {
    enabled: Arc<AtomicBool>,
    min_level: Arc<AtomicU8>,
}

impl<S: tracing::Subscriber> Filter<S> for DynamicFilter {
    // `callsite_enabled` 用默认实现（每次都来问）：设置运行期会变，不能让 callsite 把结果缓存死
    fn enabled(&self, metadata: &tracing::Metadata<'_>, _ctx: &Context<'_, S>) -> bool {
        if !self.enabled.load(Ordering::Relaxed) {
            return false;
        }
        let min = self.min_level.load(Ordering::Relaxed);
        let event = rank_of(metadata.level());
        // 「调试 / 跟踪」只放开自己的模块：第三方库最多记到「信息」
        event <= min && (event < 3 || is_own_target(metadata.target()))
    }
}

/// 是不是本工作区自己的代码。库 crate 都是 `rc_` 开头；可执行文件的 crate 名跟的是二进制名
/// （主界面是 `rabbitcontrol_win`，不是 `rc_ui`）——以前只认 `rc_`，主界面自己打的「调试」级
/// 日志一条也进不了日志文件，只有编码 / 解码那些库的能进去。
fn is_own_target(target: &str) -> bool {
    target.starts_with("rc_") || target.starts_with("rabbitcontrol")
}

// ===== 写文件 =====

/// 当前正在写的那份日志。
struct Active {
    kind: String,
    dir: PathBuf,
    path: PathBuf,
    file: File,
    /// 当前文件已经写了多少字节。
    written: u64,
    /// 当前文件是哪一天开始写的；跨天就另起一个。
    day: (u32, u32, u32),
}

impl Active {
    fn open(kind: &str, dir: &Path) -> Result<Self, String> {
        let path = dir.join(format!("{kind}.log"));
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|err| format!("打开日志文件失败（{}）：{err}", path.display()))?;
        let written = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        // 上次留下且已经放了一阵子的：归档，这次运行从新文件开始；刚写过的接着写
        let stale = file
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > STALE_AFTER);
        let mut active = Self {
            kind: kind.to_string(),
            dir: dir.to_path_buf(),
            path,
            file,
            written,
            day: rc_win32core::sysinfo::local_date(),
        };
        if written > 0 && stale {
            let _ = active.rotate();
        }
        Ok(active)
    }

    /// 把当前文件改名归档，再开一份新的。改名不成（比如被别的程序占着）就接着写原来那份，
    /// 过一阵再试。
    fn rotate(&mut self) -> io::Result<()> {
        let stamp = export_stamp();
        let mut archived = self.dir.join(format!("{}-{stamp}.log", self.kind));
        let mut series = 1u32;
        while archived.exists() {
            archived = self.dir.join(format!("{}-{stamp}-{series}.log", self.kind));
            series += 1;
        }
        // Rust 打开文件时带 FILE_SHARE_DELETE，自己正写着的文件也能改名
        let renamed = std::fs::rename(&self.path, &archived);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.file = file;
        self.day = rc_win32core::sysinfo::local_date();
        // 没改成名就还是原来那份：记下它真实的大小，再写约一半才重试，别每行都试
        self.written = if renamed.is_ok() {
            0
        } else {
            self.file
                .metadata()
                .map(|meta| meta.len().max(MAX_FILE_BYTES / 2))
                .unwrap_or(MAX_FILE_BYTES / 2)
        };
        renamed
    }

    fn write_line(&mut self, line: &[u8]) -> io::Result<()> {
        let today = rc_win32core::sysinfo::local_date();
        let full = self.written > 0 && self.written + line.len() as u64 > MAX_FILE_BYTES;
        let new_day = self.written > 0 && today != self.day;
        if full || new_day {
            let _ = self.rotate();
        }
        self.file.write_all(line)?;
        self.written += line.len() as u64;
        Ok(())
    }
}

/// 给 `tracing` 的写入器：一次事件调一次 `make_writer`，攒够一行再落盘（轮转不会把一行劈开）。
#[derive(Clone)]
struct LogWriter {
    active: Arc<Mutex<Active>>,
}

impl<'a> MakeWriter<'a> for LogWriter {
    type Writer = LineWriter;

    fn make_writer(&'a self) -> Self::Writer {
        LineWriter {
            active: Arc::clone(&self.active),
            pending: Vec::new(),
        }
    }
}

struct LineWriter {
    active: Arc<Mutex<Active>>,
    pending: Vec<u8>,
}

impl Write for LineWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        for &byte in buf {
            self.pending.push(byte);
            if byte == b'\n' {
                self.flush_line()?;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            self.flush_line()?;
        }
        Ok(())
    }
}

impl LineWriter {
    fn flush_line(&mut self) -> io::Result<()> {
        let line = std::mem::take(&mut self.pending);
        if line.is_empty() {
            return Ok(());
        }
        self.active
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .write_line(&line)
    }
}

/// 时间戳用本地时间：读日志的人不用再换算。
struct LocalTimer;

impl FormatTime for LocalTimer {
    fn format_time(&self, writer: &mut FmtWriter<'_>) -> std::fmt::Result {
        let (year, month, day, hour, minute, second, millis) = rc_win32core::sysinfo::local_time();
        write!(
            writer,
            "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{millis:03}"
        )
    }
}

// ===== 对外接口 =====

/// 启动时调用一次：建目录、清过期文件、打开 `<kind>.log`、接管 `tracing`。
///
/// 一个进程只能初始化一次（`tracing` 的全局订阅器只能设一次）；之后改设置用 [`reconfigure`]。
pub fn init(kind: &str, cfg: &LogConfig) -> Result<(), String> {
    init_in_dir(&logs_dir(), kind, cfg)
}

/// 在显式指定的日志目录 `log_dir` 中初始化 `<kind>.log` 与全局 `tracing` 订阅器。
///
/// 供 `rc-daemon`（写 `daemon.log`）与 Session N `desktop-helper`（写 `helper-s{S}.log`）
/// 直接落盘到 `C:\ProgramData\RabbitControl\logs\`，不修改进程全局环境变量 `RC_CONFIG_DIR`。
pub fn init_in_dir(log_dir: &Path, kind: &str, cfg: &LogConfig) -> Result<(), String> {
    let state = state();
    state.enabled.store(cfg.enabled, Ordering::Relaxed);
    state.min_level.store(cfg.level.rank(), Ordering::Relaxed);

    std::fs::create_dir_all(log_dir).map_err(|err| format!("创建日志目录失败：{err}"))?;
    // 清过期文件是附带的事：清不掉不影响记日志
    let _ = cleanup_in(log_dir, today_days(), cfg.retention_days);
    let active = Active::open(kind, log_dir)?;
    let filter = DynamicFilter {
        enabled: Arc::clone(&state.enabled),
        min_level: Arc::clone(&state.min_level),
    };
    let to_file = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_target(true)
        .with_timer(LocalTimer)
        .with_writer(LogWriter {
            active: Arc::new(Mutex::new(active)),
        })
        .with_filter(filter.clone());
    let subscriber = tracing_subscriber::registry().with(to_file);
    // 调试构建有控制台：同时打到标准错误，开发时不用开日志文件
    #[cfg(debug_assertions)]
    let subscriber = subscriber.with(
        tracing_subscriber::fmt::layer()
            .with_target(false)
            .with_writer(io::stderr)
            .with_filter(filter),
    );
    tracing::subscriber::set_global_default(subscriber)
        .map_err(|_| "日志系统已经初始化过".to_string())
}

/// 设置变了：开关和级别立刻生效，并按新的保留天数清一次。
pub fn reconfigure(cfg: &LogConfig) {
    let state = state();
    state.enabled.store(cfg.enabled, Ordering::Relaxed);
    state.min_level.store(cfg.level.rank(), Ordering::Relaxed);
    let _ = cleanup_in(&logs_dir(), today_days(), cfg.retention_days);
}

/// 现在记不记日志。
pub fn is_enabled() -> bool {
    state().enabled.load(Ordering::Relaxed)
}

/// 现在的最低级别。
pub fn level() -> LogLevel {
    let rank = state().min_level.load(Ordering::Relaxed);
    LogLevel::ALL
        .into_iter()
        .find(|level| level.rank() == rank)
        .unwrap_or(LogLevel::Info)
}

/// 按保留天数清理轮转文件，返回删了几个。当前文件不动；清不掉的文件跳过。
///
/// `retention_days` 为 `0` 表示一直留着（只剩份数上限在管）。`today` 是「今天是第几天」，
/// 由调用方给是为了能测。
pub fn cleanup_in(dir: &Path, today: i64, retention_days: u32) -> io::Result<usize> {
    let mut rotated: Vec<(String, i64, u32, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(dir)?.flatten() {
        let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
        if !is_file {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if let Some((kind, stamp, series)) = parse_rotated(name) {
            rotated.push((kind.to_string(), stamp, series, entry.path()));
        }
    }
    let mut deleted = 0usize;
    // 先按时间删
    if retention_days > 0 {
        let keep_from = today - i64::from(retention_days);
        rotated.retain(|(_, stamp, _, path)| {
            if *stamp / 86_400 < keep_from && std::fs::remove_file(path).is_ok() {
                deleted += 1;
                false
            } else {
                true
            }
        });
    }
    // 再按份数删：同一个程序（含 helper-s<N>）只留最新的几个
    let mut kinds: Vec<String> = Vec::new();
    for (k, ..) in &rotated {
        if !kinds.iter().any(|existing| existing == k) {
            kinds.push(k.clone());
        }
    }
    for kind in &kinds {
        let mut mine: Vec<(i64, u32, PathBuf)> = rotated
            .iter()
            .filter(|(k, ..)| k == kind)
            .map(|(_, stamp, series, path)| (*stamp, *series, path.clone()))
            .collect();
        mine.sort_unstable();
        let excess = mine.len().saturating_sub(MAX_ROTATED_PER_KIND);
        for (_, _, path) in mine.into_iter().take(excess) {
            if std::fs::remove_file(path).is_ok() {
                deleted += 1;
            }
        }
    }
    Ok(deleted)
}

/// 清空全部日志：运行日志与帧级对账调试日志的当前文件截成空文件，轮转文件全删。
/// 返回删掉的轮转文件数。
pub fn clear_all() -> Result<usize, String> {
    let dir = logs_dir();
    let entries = std::fs::read_dir(&dir).map_err(|err| format!("打不开日志目录：{err}"))?;
    let mut deleted = 0usize;
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let is_active = name.strip_suffix(".log").is_some_and(is_known_kind)
            || name == rc_client_core::debug_log::HOST_DEBUG_LOG_FILE
            || name == rc_client_core::debug_log::CLIENT_DEBUG_LOG_FILE;
        if is_active {
            // 正被别的进程或后台调试日志线程写着：只能截断，不能删
            OpenOptions::new()
                .write(true)
                .open(entry.path())
                .and_then(|file| file.set_len(0))
                .map_err(|err| format!("清空 {name} 失败：{err}"))?;
        } else if name.ends_with(".log") || name.ends_with(".log.1") {
            // 轮转文件正被别的程序读着之类：跳过，不算失败
            if std::fs::remove_file(entry.path()).is_ok() {
                deleted += 1;
            }
        }
    }
    Ok(deleted)
}

// ===== 时间 =====

/// 今天的本地日期 `(年, 月, 日)`；给界面层判断「跨天了没有」用。
pub fn today() -> (u32, u32, u32) {
    rc_win32core::sysinfo::local_date()
}

/// `YYYYMMDD-HHMMSS`（本地时间）：归档文件名、导出文件的默认名都用它。
pub fn export_stamp() -> String {
    let (year, month, day, hour, minute, second, _) = rc_win32core::sysinfo::local_time();
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

/// 今天是第几天（自 1970-01-01，按本地日历）。
fn today_days() -> i64 {
    let (year, month, day) = rc_win32core::sysinfo::local_date();
    days_from_civil(i64::from(year), month, day)
}

/// 年月日 → 自 1970-01-01 的天数（Howard Hinnant 的算法，`days_from_civil`）。
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let month_index = if month > 2 { month - 3 } else { month + 9 } as i64;
    let doy = (153 * month_index + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 判定日志程序前缀是否合法（内置 `KINDS` 或 `helper-s<数字>`）。
fn is_known_kind(kind: &str) -> bool {
    KINDS.contains(&kind)
        || kind
            .strip_prefix("helper-s")
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// 轮转文件名 `<程序>-YYYYMMDD-HHMMSS[-序号].log` → `(程序, 自 1970 的秒数, 序号)`。
fn parse_rotated(name: &str) -> Option<(&str, i64, u32)> {
    let stem = name.strip_suffix(".log")?;
    let (kind, rest) = if let Some(after_prefix) = stem.strip_prefix("helper-s") {
        let dash = after_prefix.find('-')?;
        let split_at = "helper-s".len() + dash;
        (&stem[..split_at], &stem[split_at + 1..])
    } else {
        stem.split_once('-')?
    };
    if !is_known_kind(kind) {
        return None;
    }
    let mut parts = rest.split('-');
    let date = parts.next()?;
    let time = parts.next()?;
    if date.len() != 8
        || time.len() != 6
        || !date.bytes().all(|b| b.is_ascii_digit())
        || !time.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let series = match parts.next() {
        None => 0,
        Some(extra) => extra.parse().ok()?,
    };
    if parts.next().is_some() {
        return None;
    }
    let year: i64 = date[0..4].parse().ok()?;
    let month: u32 = date[4..6].parse().ok()?;
    let day: u32 = date[6..8].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let hour: i64 = time[0..2].parse().ok()?;
    let minute: i64 = time[2..4].parse().ok()?;
    let second: i64 = time[4..6].parse().ok()?;
    Some((
        kind,
        days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second,
        series,
    ))
}

#[cfg(test)]
#[path = "app_log_tests.rs"]
mod extra_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rc-app-log-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn debug_level_is_open_for_our_libraries_and_binaries_only() {
        assert!(is_own_target("rc_encode_mf::encoder"));
        assert!(is_own_target("rc_appcore"));
        // 可执行文件的 crate 名跟的是二进制名
        assert!(is_own_target("rabbitcontrol_win::ui::cursor"));
        assert!(is_own_target("rc_host_agent::engine"), "后台被控进程");
        assert!(!is_own_target("quinn::connection"));
        assert!(!is_own_target("hyper_util::client"));
    }

    #[test]
    fn level_round_trips_through_strings_and_orders() {
        assert!(LogLevel::Error < LogLevel::Warn && LogLevel::Warn < LogLevel::Info);
        for level in LogLevel::ALL {
            let saved = serde_json::to_string(&level).unwrap();
            assert_eq!(serde_json::from_str::<LogLevel>(&saved).unwrap(), level);
        }
        // 文件里写了不认识的值：按默认（信息）处理，不该读不出偏好
        assert_eq!(
            serde_json::from_str::<LogLevel>("\"nonsense\"").unwrap(),
            LogLevel::Info
        );
    }

    #[test]
    fn rotated_names_parse_and_reject() {
        assert_eq!(
            parse_rotated("gui-20261129-100506.log"),
            Some((
                "gui",
                days_from_civil(2026, 11, 29) * 86_400 + 10 * 3_600 + 5 * 60 + 6,
                0
            ))
        );
        assert_eq!(
            parse_rotated("agent-20261129-100506-2.log").map(|(_, _, series)| series),
            Some(2)
        );
        assert_eq!(parse_rotated("gui.log"), None, "当前文件不是轮转文件");
        assert_eq!(parse_rotated("other-20261129-100506.log"), None);
        assert_eq!(parse_rotated("gui-2026112-100506.log"), None);
        assert_eq!(parse_rotated("gui-20261301-100506.log"), None);
        assert_eq!(parse_rotated("gui-20261129-100506-x.log"), None);
        assert_eq!(parse_rotated("gui-20261129-100506.log.bak"), None);
    }

    #[test]
    fn civil_days_match_known_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(days_from_civil(2026, 11, 29), 20_786);
    }

    #[test]
    fn cleanup_drops_files_past_retention_and_over_the_count_cap() {
        let dir = temp_dir("cleanup");
        let today = days_from_civil(2026, 11, 29);
        let touch = |name: &str| std::fs::write(dir.join(name), b"x").unwrap();
        touch("gui.log");
        touch("agent.log");
        touch("gui-20261129-090000.log"); // 今天
        touch("gui-20261124-090000.log"); // 5 天前
        touch("agent-20261115-090000.log"); // 14 天前
        touch("notes.txt");
        // 保留 7 天：只删 14 天前那个；当前文件和别的文件不动
        assert_eq!(cleanup_in(&dir, today, 7).unwrap(), 1);
        assert!(!dir.join("agent-20261115-090000.log").exists());
        assert!(dir.join("gui-20261124-090000.log").exists());
        assert!(dir.join("gui.log").exists() && dir.join("notes.txt").exists());
        // 一直留着（0）：现在只有 2 个轮转文件，都留
        assert_eq!(cleanup_in(&dir, today, 0).unwrap(), 0);
        // 份数上限：给 agent 再造 12 个，只留最新的 10 个
        for index in 0..12u32 {
            touch(&format!("agent-20261120-{index:02}0000.log"));
        }
        assert_eq!(cleanup_in(&dir, today, 0).unwrap(), 2);
        assert!(!dir.join("agent-20261120-000000.log").exists());
        assert!(dir.join("agent-20261120-020000.log").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_skips_directories_and_missing_dir_reports_error() {
        let dir = temp_dir("cleanup-dir");
        let today = days_from_civil(2026, 11, 29);
        // 名字像轮转文件、实际是目录：跳过，不报错
        std::fs::create_dir(dir.join("gui-20261101-000000.log")).unwrap();
        assert_eq!(cleanup_in(&dir, today, 7).unwrap(), 0);
        assert!(cleanup_in(&dir.join("missing"), today, 7).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
