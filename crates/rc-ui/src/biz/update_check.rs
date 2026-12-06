//! 自动更新检查、SHA-256 校验与静默安装升级。
//!
//! 优先通过系统自带的 `curl.exe`（`%SystemRoot%\System32`）发起 HTTPS 请求并复用全局代理配置
//! （HTTP / SOCKS5，凭据经 stdin `--config -` 传递，不暴露在进程命令行上）；
//! 检查更新阶段在缺少 `curl.exe` 时退回 PowerShell。
//! 仓库尚无 Release 时 GitHub 对 `releases/latest` 返回 404，视为正常的空状态而非故障。

#![deny(missing_docs)]

use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

/// 仓库标识（GitHub `owner/repo`）。
const REPO: &str = "TokenBoom/rabbitcontrol-win";
/// 查询最新 Release 的 API 地址。
const API_URL: &str = concat!(
    "https://api.github.com/repos/",
    "TokenBoom/rabbitcontrol-win",
    "/releases/latest"
);
/// 起子进程时不开控制台窗口（`CREATE_NO_WINDOW`）。
///
/// 主界面没有独立控制台时，若不加该标志会短暂闪烁黑色命令行窗口。
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// 当前版本（Cargo 包版本）。
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
/// 问题反馈页面（「提交反馈」打开的地址）。
pub const ISSUES_URL: &str = "https://github.com/TokenBoom/rabbitcontrol-win/issues";
/// 开源仓库首页（「关于」里打开的地址）。
pub const REPO_URL: &str = "https://github.com/TokenBoom/rabbitcontrol-win";
/// 元数据请求超时（秒）。
const REQUEST_TIMEOUT_SECS: u32 = 20;
/// 安装包下载总超时（秒）。
const DOWNLOAD_TIMEOUT_SECS: u32 = 600;
/// 建立连接的超时（秒）。
const CONNECT_TIMEOUT_SECS: u32 = 15;
/// Release JSON 响应正文上限（1 MiB）。
const MAX_RESPONSE_BYTES: u32 = 1024 * 1024;
/// 校验摘要文本响应正文上限（256 KiB）。
const MAX_SHA256_TEXT_BYTES: u32 = 256 * 1024;
/// 更新说明在弹窗里最多显示这么多字符。
const NOTES_LIMIT: usize = 1200;
/// 安装目录下的更新临时子目录名。
const UPDATE_DIR_NAME: &str = "Update";

/// PowerShell 5.1 兼容的请求脚本：首行输出 `STATUS:<HTTP 状态码>`（连不上为 0），
/// 其后是响应正文。
const PS_SCRIPT: &str = r"
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$ErrorActionPreference = 'Stop'
try {
  $r = Invoke-WebRequest -Uri '__URL__' -Headers @{ Accept = 'application/vnd.github+json'; 'User-Agent' = 'rabbitcontrol-win/__VERSION__' } -UseBasicParsing -TimeoutSec __TIMEOUT__
  'STATUS:' + [int]$r.StatusCode
  $r.Content
} catch {
  $code = 0
  if ($_.Exception.Response) { $code = [int]$_.Exception.Response.StatusCode }
  'STATUS:' + $code
}
";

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

    /// 弹窗里的更新说明：去掉 Markdown 符号的纯文本。
    pub fn plain_notes(&self) -> String {
        plain_notes(&self.notes)
    }
}

/// 检查 GitHub Releases 是否有新版本（支持直连失败后按镜像前缀回退重试，并拉取 SHA-256 摘要）。
///
/// 会发起阻塞网络请求，调用方须在工作线程执行。
pub fn check_with_mirror(mirror_url: &str) -> Result<UpdateCheck, String> {
    let clean_mirror = rc_client_core::updater::sanitize_update_mirror_url(mirror_url)?;
    let fetched = match fetch_release_outcome(API_URL) {
        Ok(res) => res,
        Err(direct_err) => {
            if clean_mirror.is_empty() {
                return Err(direct_err);
            }
            let mirrored = rc_client_core::updater::apply_mirror_prefix(&clean_mirror, API_URL)?;
            fetch_release_outcome(&mirrored).map_err(|mirror_err| {
                format!(
                    "直连与镜像均无法获取最新版本信息（直连: {direct_err}；镜像: {mirror_err}）"
                )
            })?
        }
    };

    let Some(mut info) = fetched else {
        return Ok(empty_release_check());
    };

    // 优先拉取 SHA256SUMS.txt 批量关联各资产摘要，缺失时再回退拉取单文件 .sha256
    if let Some(sums_asset) = rc_client_core::updater::find_sha256sums_asset(&info).cloned() {
        if let Ok(sums_text) =
            fetch_text_with_optional_mirror(&clean_mirror, &sums_asset.download_url)
        {
            rc_client_core::updater::attach_sha256sums(&mut info, &sums_text);
        }
    }
    if let Some(selected_name) = pick_installer(&info.assets)
        .filter(|asset| asset.sha256.is_none())
        .map(|asset| asset.name.clone())
    {
        if let Some(sidecar) =
            rc_client_core::updater::find_sidecar_sha256_asset(&info, &selected_name).cloned()
        {
            if let Ok(text) = fetch_text_with_optional_mirror(&clean_mirror, &sidecar.download_url)
            {
                if let Some(hash) = parse_single_sha256_sidecar(&text) {
                    if let Some(target) = info.assets.iter_mut().find(|a| a.name == selected_name) {
                        target.sha256 = Some(hash);
                    }
                }
            }
        }
    }

    Ok(build_update_check(info))
}

fn fetch_release_outcome(
    url: &str,
) -> Result<Option<rc_client_core::updater::ReleaseInfo>, String> {
    let (status, body) = fetch_http_status_and_body(
        url,
        Some("Accept: application/vnd.github+json"),
        MAX_RESPONSE_BYTES,
    )?;
    parse_release_status(status, &body)
}

fn fetch_text_with_optional_mirror(clean_mirror: &str, raw_url: &str) -> Result<String, String> {
    if !clean_mirror.is_empty() {
        if let Ok(mirrored) = rc_client_core::updater::apply_mirror_prefix(clean_mirror, raw_url) {
            if let Ok((200, body)) =
                fetch_http_status_and_body(&mirrored, None, MAX_SHA256_TEXT_BYTES)
            {
                return Ok(body);
            }
        }
    }
    let (status, body) = fetch_http_status_and_body(raw_url, None, MAX_SHA256_TEXT_BYTES)?;
    if status == 200 {
        Ok(body)
    } else {
        Err(format!("获取校验文件失败（HTTP {status}）"))
    }
}

fn fetch_http_status_and_body(
    url: &str,
    accept: Option<&str>,
    max_bytes: u32,
) -> Result<(u16, String), String> {
    rc_client_core::updater::validate_update_https_url(url)?;
    match system_curl() {
        Some(curl) => {
            let proxy_cfg = curl_proxy_config(url)?;
            fetch_status_with_curl(&curl, url, accept, max_bytes, &proxy_cfg)
        }
        None => fetch_status_with_powershell(url, accept),
    }
}

/// 系统自带的 curl：只认 `%SystemRoot%\System32` 下那一份（不从 `PATH` 找，免得被同名程序顶包）。
fn system_curl() -> Option<std::path::PathBuf> {
    let system_root = std::env::var_os("SystemRoot")?;
    let curl = std::path::PathBuf::from(system_root)
        .join("System32")
        .join("curl.exe");
    curl.is_file().then_some(curl)
}

/// 这次请求经哪个代理出去，写成 curl 配置（经 stdin 传给 `--config -`）。
fn curl_proxy_config(url: &str) -> Result<String, String> {
    let resolved = rc_client_core::updater::resolve_updater_proxy(url)
        .map_err(|err| format!("更新请求代理配置无效：{err}"))?;
    build_curl_proxy_config(resolved.as_ref())
}

/// 把解析出的代理写成 curl 配置指令（凭据只走 stdin，不进命令行）。
///
/// - 有生效代理：`proxy = "…"`（SOCKS5 用 `socks5h://`，域名在代理那头解析）与可选的
///   `proxy-user = "…"`；
/// - 没有代理或目标命中 Bypass：`noproxy = "*"`——不继承环境变量里残留的代理；
/// - 代理用户名含冒号（与 `proxy-user` 的分隔符冲突）：直接报错，不回显凭据。
fn build_curl_proxy_config(
    proxy: Option<&rc_client_core::proxy::ResolvedProxy>,
) -> Result<String, String> {
    let Some(proxy) = proxy else {
        return Ok("noproxy = \"*\"\n".to_string());
    };
    let scheme = match proxy.protocol {
        rc_client_core::proxy::ProxyProtocol::Socks5 => "socks5h",
        rc_client_core::proxy::ProxyProtocol::Http => "http",
    };
    let authority = rc_client_core::server_config::format_host_port(&proxy.host, proxy.port);
    let mut config = format!(
        "proxy = \"{}\"\n",
        escape_curl_config_value(&format!("{scheme}://{authority}"))
    );
    if proxy.username.is_some() || proxy.password.is_some() {
        let user = proxy.username.as_deref().unwrap_or("");
        if user.contains(':') {
            return Err(
                "更新器暂不支持包含冒号 ':' 的代理用户名，请修改代理凭据后重试".to_string(),
            );
        }
        let credentials = format!("{user}:{}", proxy.password.as_deref().unwrap_or(""));
        config.push_str(&format!(
            "proxy-user = \"{}\"\n",
            escape_curl_config_value(&credentials)
        ));
    }
    Ok(config)
}

/// 写进 curl 配置的值：转义 `\` 与 `"`，剔除控制字符（防注入）。
fn escape_curl_config_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control() {
            continue;
        }
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out
}

/// 用系统 curl 发起一次受限大小的小文本请求，返回 HTTP 状态码与响应体。
fn fetch_status_with_curl(
    curl: &Path,
    url: &str,
    accept: Option<&str>,
    max_bytes: u32,
    proxy_config: &str,
) -> Result<(u16, String), String> {
    let mut command = Command::new(curl);
    // `-q` 必须是第一个参数：不读用户的 .curlrc
    command.args([
        "-q",
        "--config",
        "-",
        "--globoff",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--tlsv1.2",
        "--location",
        "--max-redirs",
        "5",
        "--silent",
        "--show-error",
        "--connect-timeout",
        &CONNECT_TIMEOUT_SECS.to_string(),
        "--max-time",
        &REQUEST_TIMEOUT_SECS.to_string(),
        "--max-filesize",
        &max_bytes.to_string(),
        "--user-agent",
        &format!("rabbitcontrol-win/{CURRENT_VERSION}"),
    ]);
    if let Some(header) = accept {
        command.args(["--header", header]);
    }
    command.args([
        // 正文之后另起一行给出 HTTP 状态码（连不上时没有这一行）
        "--write-out",
        "\\nSTATUS:%{http_code}",
        "--",
        url,
    ]);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|err| format!("无法启动更新检查：{err}"))?;
    // 配置只有几十字节，先写 stdin 再等输出不会死锁
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(proxy_config.as_bytes())
            .map_err(|err| format!("更新检查未能运行：{err}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|err| format!("更新检查未能运行：{err}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (body, status) = split_curl_output(&stdout);
    Ok((status, body.to_string()))
}

/// 拆开 curl 的输出：正文，与末尾 `STATUS:<码>` 一行给出的状态码（没有按 0 算：没连上）。
fn split_curl_output(stdout: &str) -> (&str, u16) {
    match stdout.rfind("\nSTATUS:") {
        Some(index) => (
            &stdout[..index],
            stdout[index + "\nSTATUS:".len()..]
                .trim()
                .parse()
                .unwrap_or(0),
        ),
        None => ("", 0),
    }
}

/// 没有 curl.exe 时的退路：PowerShell `Invoke-WebRequest`（仅系统代理生效）。
fn fetch_status_with_powershell(url: &str, accept: Option<&str>) -> Result<(u16, String), String> {
    let mut script = PS_SCRIPT
        .replace("__URL__", url)
        .replace("__VERSION__", CURRENT_VERSION)
        .replace("__TIMEOUT__", &REQUEST_TIMEOUT_SECS.to_string());
    if accept.is_none() {
        script = script.replace("Accept = 'application/vnd.github+json'; ", "");
    }
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("无法启动更新检查：{err}"))?;
    if !output.status.success() {
        return Err("更新检查未能运行".into());
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let raw = raw.trim();
    let (status_line, body) = raw.split_once('\n').unwrap_or((raw, ""));
    let status: u16 = status_line
        .trim()
        .strip_prefix("STATUS:")
        .and_then(|code| code.trim().parse().ok())
        .ok_or("更新检查返回了无法识别的内容")?;
    Ok((status, body.trim().to_string()))
}

fn parse_release_status(
    status: u16,
    body: &str,
) -> Result<Option<rc_client_core::updater::ReleaseInfo>, String> {
    match status {
        200 => {
            let info = rc_client_core::updater::parse_github_release_json(body.trim())
                .map_err(|err| format!("解析 Release 信息失败：{err}"))?;
            Ok(Some(info))
        }
        404 => Ok(None),
        403 | 429 => Err("GitHub API 请求过于频繁，请稍后再试".into()),
        0 => Err("无法连接 GitHub，请检查网络或代理设置".into()),
        other => Err(format!("GitHub API 返回 HTTP {other}")),
    }
}

fn empty_release_check() -> UpdateCheck {
    UpdateCheck {
        latest: None,
        url: format!("https://github.com/{REPO}/releases"),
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
    let selected = pick_installer(&info.assets).cloned();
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

/// 按 HTTP 状态码与正文构造检查结果（供单测直接覆盖解析与分支逻辑）。
#[cfg(test)]
fn parse_response(status: u16, body: &str) -> Result<UpdateCheck, String> {
    match parse_release_status(status, body)? {
        Some(info) => Ok(build_update_check(info)),
        None => Ok(empty_release_check()),
    }
}

/// 挑出本机对应的安装包：优先匹配直接安装程序（`rabbitcontrol-win-*.exe` / `.exe`），
/// 没有时回退便携包（`rabbitcontrol-win-*.zip` / `.zip`），都没有就交给发布页面。
fn pick_installer(
    assets: &[rc_client_core::updater::ReleaseAsset],
) -> Option<&rc_client_core::updater::ReleaseAsset> {
    let pick_by_ext = |ext: &str| {
        let matches_ext = |asset: &&rc_client_core::updater::ReleaseAsset| {
            asset.name.to_ascii_lowercase().ends_with(ext)
        };
        assets
            .iter()
            .filter(matches_ext)
            .find(|asset| {
                asset
                    .name
                    .to_ascii_lowercase()
                    .starts_with("rabbitcontrol-win")
            })
            .or_else(|| assets.iter().find(matches_ext))
    };
    pick_by_ext(".exe").or_else(|| pick_by_ext(".zip"))
}

/// 解析 `.sha256` sidecar 单行校验文件中的 64 位 SHA-256 十六进制串。
pub fn parse_single_sha256_sidecar(text: &str) -> Option<String> {
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let first = line.split_whitespace().next()?;
        let lower = first.to_ascii_lowercase();
        if rc_client_core::updater::is_valid_sha256_hex(&lower) {
            return Some(lower);
        }
    }
    None
}

/// 从 `curl -D` 响应头文件中解析最后一次（重定向后的）`Content-Length`。
///
/// 每次遇到新的 `HTTP/` 状态行时归零，避免后续响应采用 chunked 传输时误继承前序长度。
pub fn parse_last_content_length(headers_text: &str) -> u64 {
    let mut last = 0u64;
    for line in headers_text.lines() {
        let trimmed = line.trim();
        if trimmed
            .as_bytes()
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"HTTP/"))
        {
            last = 0;
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                if let Ok(val) = v.trim().parse::<u64>() {
                    if val > 0 {
                        last = val;
                    }
                }
            }
        }
    }
    last
}

/// 格式化字节数为人类可读字符串（`B` / `KB` / `MB`）。
pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    if bytes < 1024 * 1024 {
        return format!("{:.1} KB", bytes as f64 / 1024.0);
    }
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

/// 检查目标目录是否可创建并写入临时探针文件。
fn is_dir_writable(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".write-probe-{}", std::process::id()));
    if File::create(&probe).is_err() {
        return false;
    }
    let _ = fs::remove_file(&probe);
    true
}

/// 返回当前可执行文件所在安装目录下的 `Update` 目录路径。
fn install_update_dir() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序路径: {e}"))?;
    let install_dir = exe
        .parent()
        .ok_or_else(|| "无法解析当前程序所在安装目录".to_string())?;
    Ok(install_dir.join(UPDATE_DIR_NAME))
}

/// 在指定目录下生成更新包保存路径，并清理目录内遗留的旧文件。
fn prepare_download_path_in(dir: &Path, asset_name: &str) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| format!("创建更新目录失败 {}: {e}", dir.display()))?;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                let _ = fs::remove_file(path);
            }
        }
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let safe_name = Path::new(asset_name)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| rc_client_core::updater::is_safe_asset_name(n))
        .unwrap_or("rabbitcontrol-win-update.exe");
    Ok(dir.join(format!("{}-{stamp}-{safe_name}", std::process::id())))
}

/// 在安装目录的 `Update` 文件夹下准备更新包保存路径，并清理上次遗留的旧文件。
pub fn prepare_download_path(asset_name: &str) -> Result<PathBuf, String> {
    let dir = install_update_dir()?;
    if !is_dir_writable(&dir) {
        return Err(format!(
            "安装更新目录不可写（请检查目录权限或以管理员身份运行）: {}",
            dir.display()
        ));
    }
    prepare_download_path_in(&dir, asset_name)
}

/// 清理指定目录中残留的 `.exe` 安装程序与响应头临时文件，保留 `.zip` 便携包；返回是否已全部清理完成。
///
/// 目录清空且父目录可写时一并删除该目录；父目录不可写时保留空目录以维持安装期授予的写权限。
fn cleanup_stale_files_in(dir: &Path) -> bool {
    if !dir.exists() {
        return true;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut all_removed = true;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_exe = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
        let is_header = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("rc-update-hdr-"));
        if (is_exe || is_header) && fs::remove_file(&path).is_err() {
            all_removed = false;
        }
    }
    if all_removed
        && fs::read_dir(dir).is_ok_and(|mut it| it.next().is_none())
        && dir.parent().is_some_and(is_dir_writable)
    {
        let _ = fs::remove_dir(dir);
    }
    all_removed
}

/// 异步清理安装目录 `Update` 中残留的旧安装程序与临时头文件，并在短时间占用时自动重试。
pub fn cleanup_stale_installers() {
    let Ok(dir) = install_update_dir() else {
        return;
    };
    if !dir.is_dir() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("rc-win-update-cleanup".to_string())
        .spawn(move || {
            for attempt in 0..6 {
                if cleanup_stale_files_in(&dir) {
                    break;
                }
                if attempt < 5 {
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        });
}

/// 流式校验指定常规文件的 SHA-256 摘要及字节体积范围，返回实际字节大小。
pub fn verify_file_sha256(
    path: &Path,
    expected_sha256: &str,
    max_bytes: u64,
) -> Result<u64, String> {
    if !rc_client_core::updater::is_valid_sha256_hex(expected_sha256) {
        return Err("期望 SHA-256 摘要格式无效".to_string());
    }
    let file = File::open(path).map_err(|e| format!("打开安装包失败 {}: {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("读取安装包文件属性失败 {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err("安装包路径必须为普通文件".to_string());
    }
    let size = meta.len();
    if size == 0 || size > max_bytes {
        return Err(format!(
            "安装包体积异常（{size} 字节，允许范围 1..={max_bytes}）"
        ));
    }

    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut read_total = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("读取安装包计算 SHA-256 失败: {e}"))?;
        if n == 0 {
            break;
        }
        read_total = read_total.saturating_add(n as u64);
        if read_total > max_bytes {
            return Err("安装包体积超出安全上限".to_string());
        }
        hasher.update(&buf[..n]);
    }

    let digest = hasher.finalize();
    let mut actual = String::with_capacity(64);
    for b in digest {
        actual.push_str(&format!("{b:02x}"));
    }
    if !rc_client_core::updater::constant_time_eq_hex(&actual, expected_sha256) {
        return Err("安装包 SHA-256 校验失败（文件摘要与官方发布清单不一致）".to_string());
    }
    Ok(read_total)
}

fn redact_proxy_secret(text: &str, secret: Option<&str>) -> String {
    match secret {
        Some(s) if !s.is_empty() => text.replace(s, "<redacted>"),
        _ => text.to_string(),
    }
}

fn download_once_with_curl(
    curl: &Path,
    url: &str,
    expected_sha256: &str,
    dest_path: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<u64, String> {
    rc_client_core::updater::validate_update_https_url(url)?;
    if cancel.load(Ordering::Acquire) {
        return Err("已取消更新下载".to_string());
    }
    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建下载目录失败 {}: {e}", parent.display()))?;
    }
    let _ = fs::remove_file(dest_path);

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let header_dir = dest_path
        .parent()
        .ok_or_else(|| format!("更新包路径缺少父目录: {}", dest_path.display()))?;
    let header_path = header_dir.join(format!("rc-update-hdr-{}-{stamp}.txt", std::process::id()));
    struct CleanupFile(PathBuf);
    impl Drop for CleanupFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let _hdr_guard = CleanupFile(header_path.clone());

    let resolved_proxy = rc_client_core::updater::resolve_updater_proxy(url)
        .map_err(|e| format!("更新下载代理配置无效：{e}"))?;
    let curl_proxy_cfg = build_curl_proxy_config(resolved_proxy.as_ref())?;

    let mut child = Command::new(curl)
        .args([
            "-q",
            "--config",
            "-",
            "--globoff",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--tlsv1.2",
            "--fail",
            "--location",
            "--max-redirs",
            "5",
            "--silent",
            "--show-error",
            "--connect-timeout",
            &CONNECT_TIMEOUT_SECS.to_string(),
            "--max-time",
            &DOWNLOAD_TIMEOUT_SECS.to_string(),
            "--max-filesize",
            &rc_client_core::updater::MAX_UPDATE_PACKAGE_BYTES.to_string(),
            "--user-agent",
            &format!("rabbitcontrol-win/{CURRENT_VERSION}"),
            "-D",
        ])
        .arg(&header_path)
        .arg("-o")
        .arg(dest_path)
        .arg("--")
        .arg(url)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("启动 curl 下载更新包失败：{e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        if let Err(e) = stdin.write_all(curl_proxy_cfg.as_bytes()) {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(dest_path);
            return Err(format!("向 curl 写入下载代理配置失败：{e}"));
        }
    }

    let mut total_bytes = 0u64;
    let mut last_reported = 0u64;
    let mut last_tick = Instant::now();

    loop {
        if cancel.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(dest_path);
            return Err("已取消更新下载".to_string());
        }

        if let Ok(hdr) = fs::read_to_string(&header_path) {
            total_bytes = parse_last_content_length(&hdr);
        }

        if let Ok(meta) = fs::symlink_metadata(dest_path) {
            let cur = meta.len();
            if cur > rc_client_core::updater::MAX_UPDATE_PACKAGE_BYTES {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(dest_path);
                return Err("下载文件体积超出 200 MiB 安全上限".to_string());
            }
            if cur != last_reported || last_tick.elapsed() >= Duration::from_millis(500) {
                last_reported = cur;
                last_tick = Instant::now();
                on_progress(cur, total_bytes);
            }
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    let mut err_buf = String::new();
                    if let Some(stderr) = child.stderr.take() {
                        let _ = stderr.take(16 * 1024).read_to_string(&mut err_buf);
                    }
                    let _ = fs::remove_file(dest_path);
                    let detail = redact_proxy_secret(
                        err_buf.trim(),
                        resolved_proxy.as_ref().and_then(|p| p.password.as_deref()),
                    );
                    return Err(if detail.is_empty() {
                        format!("下载更新包失败（退出码 {:?}）", status.code())
                    } else {
                        format!("下载更新包失败：{detail}")
                    });
                }
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(120)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(dest_path);
                return Err(format!("等待下载进程失败：{e}"));
            }
        }
    }

    if cancel.load(Ordering::Acquire) {
        let _ = fs::remove_file(dest_path);
        return Err("已取消更新下载".to_string());
    }

    let final_size = match verify_file_sha256(
        dest_path,
        expected_sha256,
        rc_client_core::updater::MAX_UPDATE_PACKAGE_BYTES,
    ) {
        Ok(sz) => sz,
        Err(e) => {
            let _ = fs::remove_file(dest_path);
            return Err(e);
        }
    };
    on_progress(final_size, final_size);
    Ok(final_size)
}

/// 下载更新安装包至 `dest_path` 并校验 SHA-256（镜像优先，失败且未取消时回退直连重试一次）。
pub fn download_update_package(
    raw_url: &str,
    mirror_url: &str,
    expected_sha256: &str,
    dest_path: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<u64, String> {
    rc_client_core::updater::validate_update_https_url(raw_url)?;
    if !rc_client_core::updater::is_valid_sha256_hex(expected_sha256) {
        return Err("期望 SHA-256 摘要格式无效".to_string());
    }
    let Some(curl) = system_curl() else {
        return Err("当前系统缺少 curl.exe，请点击查看发布页面手动下载".to_string());
    };

    let clean_mirror = rc_client_core::updater::sanitize_update_mirror_url(mirror_url)?;
    let effective_url = if clean_mirror.is_empty() {
        raw_url.to_string()
    } else {
        rc_client_core::updater::apply_mirror_prefix(&clean_mirror, raw_url)
            .unwrap_or_else(|_| raw_url.to_string())
    };

    match download_once_with_curl(
        &curl,
        &effective_url,
        expected_sha256,
        dest_path,
        cancel,
        on_progress,
    ) {
        Ok(size) => Ok(size),
        Err(first_err) if effective_url != raw_url && !cancel.load(Ordering::Acquire) => {
            // 镜像下载失败时自动回退 GitHub 直连重试一次
            download_once_with_curl(
                &curl,
                raw_url,
                expected_sha256,
                dest_path,
                cancel,
                on_progress,
            )
            .map_err(|direct_err| {
                format!("镜像与直连下载均失败（镜像: {first_err}；直连: {direct_err}）")
            })
        }
        Err(err) => Err(err),
    }
}

/// 启动已完成 SHA-256 校验的安装包（`.exe` 走静默升级并重启，`.zip` 打开资源管理器定位）。
pub fn install_verified_package(path: &Path, is_setup_exe: bool) -> Result<InstallOutcome, String> {
    if is_setup_exe {
        crate::ui::shell::launch_installer(path, "/SP- /SILENT /NORESTART /RC_AUTOUPDATE")?;
        Ok(InstallOutcome::InstallerLaunched)
    } else {
        crate::ui::shell::reveal_in_explorer(path)?;
        Ok(InstallOutcome::PortableReady(path.to_path_buf()))
    }
}

/// 把 Release 的 Markdown 更新说明整理成适合纯文本显示的样子：
/// 标题加【】、列表项换成圆点、链接只留文字、图片整行去掉、代码块原样保留、空行最多留一个。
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

/// 超长就按字符截断并补省略号（不会切在半个字符中间）。
fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(limit).collect();
    cut.push('…');
    cut
}

/// 去掉一行里的 Markdown 链接：图片 `![说明](地址)` 整段去掉，链接 `[文字](地址)` 只留文字。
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

/// `text` 以 `[` 开头且后面跟着 `(…)` 时，返回方括号里的文字和整个结构之后的下标。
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
mod tests {
    use super::*;

    /// 按 GitHub Releases API 的字段形态构造一条 200 响应。
    /// （正文里有 Markdown 标题 `"## …"`，会提前结束 `r#"` 原始串，所以用三个井号。）
    fn release_json(tag: &str, assets: &str) -> String {
        format!(
            r###"{{"url":"https://api.github.com/repos/{REPO}/releases/1",
                "html_url":"https://github.com/{REPO}/releases/tag/{tag}",
                "tag_name":"{tag}","target_commitish":"main","name":"真终端与界面改版","draft":false,
                "prerelease":false,"created_at":"2026-11-01T00:00:00Z",
                "published_at":"2026-11-28T09:47:35Z","body":"## 更新内容\n- 真终端\n- [界面改版](https://example.com)",
                "assets":{assets}}}"###
        )
    }

    const ASSETS: &str = r#"[{"name":"SHA256SUMS.txt","browser_download_url":"https://example.com/SHA256SUMS.txt","size":10},
        {"name":"rabbitcontrol-win-v99.0.0.zip","browser_download_url":"https://example.com/rabbitcontrol-win-v99.0.0.zip","size":20}]"#;

    #[test]
    fn newer_release_is_reported_with_everything_the_dialog_shows() {
        let check = parse_response(200, &release_json("v99.0.0", ASSETS)).expect("应解析成功");
        assert_eq!(check.latest.as_deref(), Some("99.0.0"));
        assert!(check.is_newer);
        assert!(check
            .status_text()
            .starts_with("新版本 99.0.0 可用：https://github.com/"));
        assert_eq!(check.title, "真终端与界面改版");
        assert_eq!(check.published_date(), "2026-11-28");
        assert_eq!(
            check.effective_install_url(""),
            "https://example.com/rabbitcontrol-win-v99.0.0.zip",
            "空镜像前缀原样透传安装包地址"
        );
        assert_eq!(
            check.effective_install_url("https://mirror.example.com/"),
            "https://mirror.example.com/https://example.com/rabbitcontrol-win-v99.0.0.zip",
            "配置镜像前缀后应拼接加速地址"
        );
        assert_eq!(
            check.plain_notes(),
            "【更新内容】\n• 真终端\n• 界面改版",
            "更新说明整理成纯文本"
        );
    }

    #[test]
    fn same_or_older_release_is_not_newer() {
        let tag = format!("v{CURRENT_VERSION}");
        let same = parse_response(200, &release_json(&tag, "[]")).expect("应解析成功");
        assert!(!same.is_newer);
        assert_eq!(
            same.status_text(),
            format!("已是最新版本 {CURRENT_VERSION}")
        );
        assert_eq!(same.download_url, None);
        assert_eq!(
            same.effective_install_url(""),
            format!("https://github.com/{REPO}/releases/tag/{tag}").as_str(),
            "没有安装包就打开发布页面"
        );
    }

    #[test]
    fn other_zip_is_used_when_the_expected_name_is_missing() {
        let json = release_json(
            "v99.0.0",
            r#"[{"name":"notes.txt","browser_download_url":"https://example.com/notes.txt","size":1},
                {"name":"RabbitControl-other.zip","browser_download_url":"https://example.com/other.zip","size":2}]"#,
        );
        let check = parse_response(200, &json).expect("应解析成功");
        assert_eq!(
            check.download_url.as_deref(),
            Some("https://example.com/other.zip")
        );
    }

    #[test]
    fn setup_exe_is_preferred_over_zip_when_both_exist() {
        let json = release_json(
            "v99.0.0",
            r#"[{"name":"rabbitcontrol-win-v99.0.0.zip","browser_download_url":"https://example.com/app.zip","size":10},
                {"name":"rabbitcontrol-win-v99.0.0-setup.exe","browser_download_url":"https://example.com/setup.exe","size":20}]"#,
        );
        let check = parse_response(200, &json).expect("应解析成功");
        assert_eq!(
            check.download_url.as_deref(),
            Some("https://example.com/setup.exe"),
            "同时存在安装程序与便携包时应优先选中 .exe"
        );
        assert_eq!(
            check.asset_name.as_deref(),
            Some("rabbitcontrol-win-v99.0.0-setup.exe")
        );
        assert_eq!(check.asset_size, 20);
        assert!(check.is_setup_exe());
    }

    #[test]
    fn zip_asset_is_marked_as_non_setup_exe() {
        let check = parse_response(200, &release_json("v99.0.0", ASSETS)).expect("应解析成功");
        assert_eq!(
            check.asset_name.as_deref(),
            Some("rabbitcontrol-win-v99.0.0.zip")
        );
        assert_eq!(check.asset_size, 20);
        assert!(!check.is_setup_exe());
    }

    #[test]
    fn content_length_resets_across_redirects_and_chunked_responses() {
        let headers = "HTTP/1.1 302 Found\r\nContent-Length: 148\r\n\r\nHTTP/2 200\r\ncontent-length: 41943040\r\n\r\n";
        assert_eq!(parse_last_content_length(headers), 41943040);

        let chunked = "HTTP/1.1 302 Found\r\nContent-Length: 148\r\n\r\nHTTP/2 200\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert_eq!(parse_last_content_length(chunked), 0);
    }

    #[test]
    fn sidecar_sha256_parses_hash_and_skips_comments() {
        let hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let text = format!("# comment\n\n{hash}  rabbitcontrol-win-v0.2.2-setup.exe\n");
        assert_eq!(parse_single_sha256_sidecar(&text).as_deref(), Some(hash));
        assert_eq!(parse_single_sha256_sidecar("not-a-hash file.exe"), None);
    }

    #[test]
    fn verify_file_sha256_validates_match_mismatch_empty_and_limit() {
        let dir = std::env::temp_dir().join(format!("rc-sha-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("payload.bin");
        fs::write(&file, b"hello").unwrap();

        let expected = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert_eq!(verify_file_sha256(&file, expected, 1024).unwrap(), 5);
        assert!(verify_file_sha256(
            &file,
            "0000000000000000000000000000000000000000000000000000000000000000",
            1024
        )
        .is_err());
        assert!(verify_file_sha256(&file, expected, 4).is_err());

        fs::write(&file, b"").unwrap();
        assert!(verify_file_sha256(&file, expected, 1024).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_bytes_formats_units_consistently() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(3 * 1024 * 1024), "3.0 MB");
    }

    #[test]
    fn no_release_yet_is_not_an_error() {
        let check = parse_response(404, r#"{"message":"Not Found"}"#).expect("404 不是错误");
        assert_eq!(check.latest, None);
        assert!(!check.is_newer);
        assert_eq!(
            check.status_text(),
            format!("尚无发布版本（当前 {CURRENT_VERSION}）")
        );
        assert_eq!(check.published_date(), "");
        assert_eq!(
            check.effective_install_url(""),
            format!("https://github.com/{REPO}/releases").as_str()
        );
    }

    #[test]
    fn failures_are_distinguished() {
        assert_eq!(
            parse_response(0, "").unwrap_err(),
            "无法连接 GitHub，请检查网络或代理设置"
        );
        assert_eq!(
            parse_response(403, r#"{"message":"API rate limit exceeded"}"#).unwrap_err(),
            "GitHub API 请求过于频繁，请稍后再试"
        );
        assert_eq!(
            parse_response(500, "").unwrap_err(),
            "GitHub API 返回 HTTP 500"
        );
        assert!(parse_response(200, "not json").is_err());
    }

    fn proxy(
        protocol: rc_client_core::proxy::ProxyProtocol,
        host: &str,
        port: u16,
        username: Option<&str>,
        password: Option<&str>,
    ) -> rc_client_core::proxy::ResolvedProxy {
        rc_client_core::proxy::ResolvedProxy {
            protocol,
            host: host.to_string(),
            port,
            username: username.map(str::to_string),
            password: password.map(str::to_string),
        }
    }

    #[test]
    fn curl_output_is_split_into_body_and_status() {
        let (body, status) = split_curl_output("{}\nSTATUS:200");
        assert_eq!((body, status), ("{}", 200));
        // 连不上：没有状态行，按 0 算
        assert_eq!(split_curl_output(""), ("", 0));
        // 正文里恰好出现同样的字样：认最后一个
        let (body, status) = split_curl_output("x\nSTATUS:000\nSTATUS:404");
        assert_eq!((body, status), ("x\nSTATUS:000", 404));
    }

    #[test]
    fn curl_proxy_config_covers_direct_http_socks_and_credentials() {
        use rc_client_core::proxy::ProxyProtocol;
        // 没有代理 / 命中 Bypass：明确直连，不继承环境变量里的代理
        assert_eq!(build_curl_proxy_config(None).unwrap(), "noproxy = \"*\"\n");
        assert_eq!(
            build_curl_proxy_config(Some(&proxy(
                ProxyProtocol::Http,
                "proxy.lan",
                8080,
                None,
                None
            )))
            .unwrap(),
            "proxy = \"http://proxy.lan:8080\"\n"
        );
        // SOCKS5：socks5h（域名交给代理解析）；IPv6 主机加方括号
        assert_eq!(
            build_curl_proxy_config(Some(&proxy(
                ProxyProtocol::Socks5,
                "fd00::1",
                1080,
                None,
                None
            )))
            .unwrap(),
            "proxy = \"socks5h://[fd00::1]:1080\"\n"
        );
        // 带凭据：转义反斜杠与引号、剔除控制字符
        let config = build_curl_proxy_config(Some(&proxy(
            ProxyProtocol::Http,
            "proxy.lan",
            8080,
            Some("a\"lice\\n"),
            Some("p\"ass\rword"),
        )))
        .unwrap();
        assert_eq!(
            config,
            "proxy = \"http://proxy.lan:8080\"\nproxy-user = \"a\\\"lice\\\\n:p\\\"assword\"\n"
        );
        // 用户名含冒号：直接报错，文案里不出现凭据
        let err = build_curl_proxy_config(Some(&proxy(
            ProxyProtocol::Http,
            "proxy.lan",
            8080,
            Some("al:ice"),
            Some("secret"),
        )))
        .unwrap_err();
        assert!(err.contains(':'), "{err}");
        assert!(!err.contains("secret") && !err.contains("al:ice"), "{err}");
    }

    #[test]
    fn current_version_is_comparable() {
        // 当前版本号必须能被 core 的版本比较消费
        assert!(!rc_client_core::updater::is_newer_version(
            "0.0.1",
            CURRENT_VERSION
        ));
        assert!(rc_client_core::updater::is_newer_version(
            "999.0.0",
            CURRENT_VERSION
        ));
    }

    #[test]
    fn notes_drop_markup_but_keep_code_and_plain_links() {
        let notes = "# 标题\n\n正文里有一个[链接](https://example.com/a)和一张图\n![截图](https://example.com/a.png)\n\n```\ncargo build\n```\n\n最后一行\n";
        assert_eq!(
            plain_notes(notes),
            "【标题】\n\n正文里有一个链接和一张图\n\ncargo build\n\n最后一行",
            "图片整行去掉、链接只留文字、代码块保留、空行最多一个"
        );
        assert_eq!(plain_notes(""), "");
    }

    #[test]
    fn long_notes_are_cut_on_a_character_boundary() {
        let long = "字".repeat(NOTES_LIMIT + 10);
        let cut = plain_notes(&long);
        assert_eq!(cut.chars().count(), NOTES_LIMIT + 1);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn create_no_window_flag_matches_win32_constant() {
        assert_eq!(CREATE_NO_WINDOW, 0x0800_0000);
    }

    #[test]
    fn prepare_download_path_in_cleans_old_files_and_cleanup_keeps_zip() {
        let root = std::env::temp_dir().join(format!("rc-update-dir-test-{}", std::process::id()));
        let dir = root.join(UPDATE_DIR_NAME);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&dir).unwrap();

        let old_file = dir.join("old-installer.exe");
        fs::write(&old_file, b"old").unwrap();

        let next_path =
            prepare_download_path_in(&dir, "rabbitcontrol-win-v1.0.0-setup.exe").unwrap();
        assert_eq!(next_path.parent(), Some(dir.as_path()));
        assert!(!old_file.exists(), "准备新下载路径时应清理旧文件");

        let exe_file = dir.join("123-setup.exe");
        let hdr_file = dir.join("rc-update-hdr-1.txt");
        let zip_file = dir.join("456-portable.zip");
        fs::write(&exe_file, b"exe").unwrap();
        fs::write(&hdr_file, b"hdr").unwrap();
        fs::write(&zip_file, b"zip").unwrap();

        assert!(cleanup_stale_files_in(&dir));
        assert!(!exe_file.exists(), "启动清理应删除残留 .exe 安装包");
        assert!(!hdr_file.exists(), "启动清理应删除残留响应头临时文件");
        assert!(zip_file.exists(), "启动清理应保留 .zip 便携包");
        assert!(dir.exists(), "保留便携包时不应删除 Update 目录");

        fs::remove_file(&zip_file).unwrap();
        assert!(cleanup_stale_files_in(&dir));
        assert!(!dir.exists(), "父目录可写且 Update 为空时应删除空目录");

        let _ = fs::remove_dir_all(&root);
    }

    /// 真实网络请求：手动验证用。
    ///
    /// 设了 `RC_TEST_PROXY`（如 `socks5h://10.0.0.1:7890` 或 `http://user:pass@host:port`）时
    /// 先把进程内的出站代理配成手动档，验证更新检查真的走了这个代理。
    #[test]
    #[ignore] // cargo test -p rc-ui check_live -- --ignored --nocapture
    fn check_live() {
        if let Ok(spec) = std::env::var("RC_TEST_PROXY") {
            let (scheme, rest) = spec
                .split_once("://")
                .expect("RC_TEST_PROXY 形如 scheme://host:port");
            let (authority, credentials) = match rest.rsplit_once('@') {
                Some((credentials, authority)) => (authority, Some(credentials)),
                None => (rest, None),
            };
            let (user, pass) = match credentials.and_then(|c| c.split_once(':')) {
                Some((user, pass)) => (Some(user), Some(pass)),
                None => (None, None),
            };
            let (host, port) = authority.rsplit_once(':').expect("host:port");
            let config = rc_client_core::proxy::ProxyConfig {
                mode: rc_client_core::proxy::ProxyMode::Manual,
                protocol: Some(match scheme {
                    "socks5" | "socks5h" => rc_client_core::proxy::ProxyProtocol::Socks5,
                    "http" => rc_client_core::proxy::ProxyProtocol::Http,
                    other => panic!("不认识的代理协议 {other}"),
                }),
                host: host.trim_matches(['[', ']']).to_string(),
                port: port.parse().expect("端口"),
                username: user.map(str::to_string),
                password: pass.map(str::to_string),
            };
            config.validate().expect("代理配置应合法");
            rc_client_core::proxy::set_global_proxy_config(config);
        }
        println!(
            "LIVE proxy config: {}",
            curl_proxy_config(API_URL).unwrap_or_else(|e| format!("({e})"))
        );
        let result = check_with_mirror("");
        println!("LIVE update check: {result:?}");
        let check = result.expect("真实请求应成功返回（包括 404 表示尚无 Release）");
        println!("LIVE status text: {}", check.status_text());
    }
}
