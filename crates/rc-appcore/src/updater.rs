//! Windows 共享更新引擎与 `rc_client_core::platform::ClientUpdateHooks` 实现。
//!
//! 同时服务于：
//! - 主界面（`rc-ui`）本机检查更新与自更新；
//! - 后台被控进程（`rc-host-agent`）与主界面托管的远程静默更新（接收 macOS 等主控端指令，
//!   下载或中转接收 `.exe` 安装包，校验 SHA-256 与 PE 版本防降级后交由 `rc-daemon` 或提权进程静默安装）。
//!
//! 本模块保持零 `unsafe`（Win32 FFI 边界统一收敛于 `rc-win32core`）。

use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

/// 仓库标识（GitHub `owner/repo`）。
pub const REPO: &str = "TokenBoom/rabbitcontrol-win";
/// 查询 Windows 最新 Release 的 API 地址。
pub const API_URL: &str = concat!(
    "https://api.github.com/repos/",
    "TokenBoom/rabbitcontrol-win",
    "/releases/latest"
);
/// 查询 macOS 最新 Release 的 API 地址（供 Windows 主控端检查/推送 macOS 被控端远程更新）。
pub const MACOS_API_URL: &str =
    "https://api.github.com/repos/TokenBoom/rabbitcontrol-macos/releases/latest";

/// 支持通过 Windows 主控端检查更新与远程升级的目标桌面平台。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UpdateTargetPlatform {
    /// Windows（`TokenBoom/rabbitcontrol-win`，`.exe` 安装程序）。
    Windows,
    /// macOS（`TokenBoom/rabbitcontrol-macos`，`.dmg` 安装包）。
    Macos,
}

impl UpdateTargetPlatform {
    /// 将远端上报的操作系统标识归一化为支持的桌面更新平台（未知/移动端返回 `None`）。
    pub fn from_os(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "windows" | "win" | "win32" => Some(Self::Windows),
            "macos" | "darwin" => Some(Self::Macos),
            _ => None,
        }
    }

    /// 返回该平台对应的 GitHub Releases `/releases/latest` API 地址。
    pub const fn latest_release_api_url(self) -> &'static str {
        match self {
            Self::Windows => API_URL,
            Self::Macos => MACOS_API_URL,
        }
    }

    /// 返回缺失 `SHA256SUMS.txt` 条目时需要回退拉取 `.sha256` sidecar 的安装包扩展名。
    pub const fn sidecar_asset_extension(self) -> &'static str {
        match self {
            Self::Windows => ".exe",
            Self::Macos => ".dmg",
        }
    }

    /// 面向界面文案与日志展示的平台名称。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Windows => "Windows",
            Self::Macos => "macOS",
        }
    }
}

fn is_arm64_asset_name(lower_name: &str) -> bool {
    lower_name.contains("arm64") || lower_name.contains("aarch64")
}

/// 为指定目标平台与 CPU 架构挑选远程自动更新安装包（Windows 严格仅匹配 `.exe`，绝不回退 `.zip`）。
pub fn select_asset_for_platform(
    release: &rc_client_core::updater::ReleaseInfo,
    platform: UpdateTargetPlatform,
    arch: &str,
) -> Option<rc_client_core::updater::ReleaseAsset> {
    match platform {
        UpdateTargetPlatform::Macos => {
            rc_client_core::updater::select_asset_for_target(release, "macos", arch)
        }
        UpdateTargetPlatform::Windows => {
            let norm_arch = rc_client_core::updater::normalize_arch(arch);
            if norm_arch == "x86_64" {
                let exact_v = format!("rabbitcontrol-win-v{}-setup.exe", release.version);
                let exact_plain = format!("rabbitcontrol-win-{}-setup.exe", release.version);
                if let Some(a) = release.assets.iter().find(|a| {
                    a.name.eq_ignore_ascii_case(&exact_v)
                        || a.name.eq_ignore_ascii_case(&exact_plain)
                }) {
                    return Some(a.clone());
                }
                if let Some(a) = release.assets.iter().find(|a| {
                    let lower = a.name.to_ascii_lowercase();
                    lower.starts_with("rabbitcontrol-win")
                        && lower.ends_with(".exe")
                        && !is_arm64_asset_name(&lower)
                }) {
                    return Some(a.clone());
                }
                return release
                    .assets
                    .iter()
                    .find(|a| {
                        let lower = a.name.to_ascii_lowercase();
                        lower.ends_with(".exe") && !is_arm64_asset_name(&lower)
                    })
                    .cloned();
            }
            if norm_arch == "arm64" {
                if let Some(a) = release.assets.iter().find(|a| {
                    let lower = a.name.to_ascii_lowercase();
                    lower.starts_with("rabbitcontrol-win")
                        && lower.ends_with(".exe")
                        && is_arm64_asset_name(&lower)
                }) {
                    return Some(a.clone());
                }
                return release
                    .assets
                    .iter()
                    .find(|a| {
                        let lower = a.name.to_ascii_lowercase();
                        lower.ends_with(".exe") && is_arm64_asset_name(&lower)
                    })
                    .cloned();
            }
            None
        }
    }
}
/// 起子进程时不开控制台窗口（`CREATE_NO_WINDOW`）。
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// 当前版本（Cargo 工作区版本）。
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
/// 问题反馈页面。
pub const ISSUES_URL: &str = "https://github.com/TokenBoom/rabbitcontrol-win/issues";
/// 开源仓库首页。
pub const REPO_URL: &str = "https://github.com/TokenBoom/rabbitcontrol-win";
/// 更新安装包体积硬上限（200 MiB，复用 core 常量供 `rc-daemon` 等下游直接引用）。
pub const MAX_UPDATE_PACKAGE_BYTES: u64 = rc_client_core::updater::MAX_UPDATE_PACKAGE_BYTES;
/// 安装目录下的更新临时子目录名。
pub const UPDATE_DIR_NAME: &str = "Update";

const REQUEST_TIMEOUT_SECS: u32 = 20;
const DOWNLOAD_TIMEOUT_SECS: u32 = 600;
const CONNECT_TIMEOUT_SECS: u32 = 15;
const MAX_RESPONSE_BYTES: u32 = 1024 * 1024;
const MAX_SHA256_TEXT_BYTES: u32 = 256 * 1024;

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

/// 远程升级重启前的平滑停机回调（向控制端发送 `ByeReason::SessionSwitching`）。
static PRE_RESTART_HOOK: OnceLock<Arc<dyn Fn() + Send + Sync>> = OnceLock::new();

/// 注册升级重启前的平滑停机回调（幂等，仅首次调用生效）。
pub fn register_pre_restart_hook(hook: Arc<dyn Fn() + Send + Sync>) -> bool {
    PRE_RESTART_HOOK.set(hook).is_ok()
}

/// 将 Windows PE 版本字符串（如 `"0.2.20.0"`、`"0.2.20"`、`"v0.2.20-rc.1"`）归一化为 Core 可解析的 3 段 SemVer。
pub fn normalize_pe_semver(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']).trim();
    if trimmed.is_empty() {
        return None;
    }
    let no_build = trimmed.split('+').next().unwrap_or("").trim();
    let (core, pre) = match no_build.split_once('-') {
        Some((c, p)) => {
            let p_trim = p.trim();
            (c.trim(), (!p_trim.is_empty()).then_some(p_trim))
        }
        None => (no_build, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    let normalized_core = match parts.as_slice() {
        [a, b, c] => {
            let _ = (
                a.parse::<u64>().ok()?,
                b.parse::<u64>().ok()?,
                c.parse::<u64>().ok()?,
            );
            format!("{a}.{b}.{c}")
        }
        [a, b, c, d] => {
            let _ = (
                a.parse::<u64>().ok()?,
                b.parse::<u64>().ok()?,
                c.parse::<u64>().ok()?,
            );
            let build = d.parse::<u64>().ok()?;
            if build != 0 {
                return None;
            }
            format!("{a}.{b}.{c}")
        }
        _ => return None,
    };
    let candidate = match pre {
        Some(p) => format!("{normalized_core}-{p}"),
        None => normalized_core,
    };
    rc_client_core::updater::SemVer::parse(&candidate)?;
    Some(candidate)
}

/// 校验安装包的 PE 版本严格高于当前版本（防降级），并可选核验与声明目标版本一致。
pub fn check_pe_version_upgrade(
    pe_version_raw: &str,
    current_version: &str,
    expected_target: Option<&str>,
) -> Result<String, String> {
    let normalized = normalize_pe_semver(pe_version_raw)
        .ok_or_else(|| format!("安装包 PE 版本号无效或无法解析（{pe_version_raw}），已拒绝安装"))?;
    if !rc_client_core::updater::is_newer_version(&normalized, current_version) {
        return Err(format!(
            "拒绝降级或重复安装：安装包版本 v{normalized} 不高于当前运行版本 v{current_version}"
        ));
    }
    if let Some(target_raw) = expected_target {
        let norm_target = normalize_pe_semver(target_raw)
            .ok_or_else(|| format!("目标版本号无效（{target_raw}）"))?;
        let pe_sv = rc_client_core::updater::SemVer::parse(&normalized);
        let tgt_sv = rc_client_core::updater::SemVer::parse(&norm_target);
        if pe_sv != tgt_sv {
            return Err(format!(
                "安装包实际 PE 版本（v{normalized}）与请求目标版本（v{norm_target}）不一致，已拒绝安装"
            ));
        }
    }
    Ok(normalized)
}

/// 从 GitHub Releases 拉取 Windows 最新 Release 元数据并附带 SHA-256（404 返回 `Ok(None)`）。
///
/// 本机自更新同时支持 `.exe` 安装程序与便携 `.zip` 包，因此除 `.exe` 外亦保留 `pick_installer`
/// 选中资产（含便携 `.zip`）的 `.sha256` sidecar 补齐语义。
pub fn fetch_latest_release(
    mirror_url: &str,
) -> Result<Option<rc_client_core::updater::ReleaseInfo>, String> {
    let clean_mirror = rc_client_core::updater::sanitize_update_mirror_url(mirror_url)?;
    let Some(mut info) =
        fetch_latest_release_for_platform(UpdateTargetPlatform::Windows, mirror_url)?
    else {
        return Ok(None);
    };
    if let Some(selected_name) = pick_installer(&info.assets)
        .filter(|asset| asset.sha256.is_none())
        .map(|asset| asset.name.clone())
    {
        attach_sidecar_sha256_for_asset(&mut info, &clean_mirror, &selected_name);
    }
    Ok(Some(info))
}

/// 从 GitHub Releases 拉取指定目标平台（Windows / macOS）最新 Release 元数据并附带 SHA-256（404 返回 `Ok(None)`）。
pub fn fetch_latest_release_for_platform(
    platform: UpdateTargetPlatform,
    mirror_url: &str,
) -> Result<Option<rc_client_core::updater::ReleaseInfo>, String> {
    let api_url = platform.latest_release_api_url();
    let clean_mirror = rc_client_core::updater::sanitize_update_mirror_url(mirror_url)?;
    let fetched = match fetch_release_outcome(api_url) {
        Ok(res) => res,
        Err(direct_err) => {
            if clean_mirror.is_empty() {
                return Err(direct_err);
            }
            let mirrored = rc_client_core::updater::apply_mirror_prefix(&clean_mirror, api_url)?;
            fetch_release_outcome(&mirrored).map_err(|mirror_err| {
                format!(
                    "直连与镜像均无法获取 {} 最新版本信息（直连: {direct_err}；镜像: {mirror_err}）",
                    platform.display_name()
                )
            })?
        }
    };

    let Some(mut info) = fetched else {
        return Ok(None);
    };

    if let Some(sums_asset) = rc_client_core::updater::find_sha256sums_asset(&info).cloned() {
        if let Ok(sums_text) =
            fetch_text_with_optional_mirror(&clean_mirror, &sums_asset.download_url)
        {
            rc_client_core::updater::attach_sha256sums(&mut info, &sums_text);
        }
    }
    let ext = platform.sidecar_asset_extension();
    let missing_names: Vec<String> = info
        .assets
        .iter()
        .filter(|asset| asset.sha256.is_none() && asset.name.to_ascii_lowercase().ends_with(ext))
        .map(|asset| asset.name.clone())
        .collect();
    for selected_name in missing_names {
        attach_sidecar_sha256_for_asset(&mut info, &clean_mirror, &selected_name);
    }

    Ok(Some(info))
}

fn attach_sidecar_sha256_for_asset(
    info: &mut rc_client_core::updater::ReleaseInfo,
    clean_mirror: &str,
    asset_name: &str,
) {
    if let Some(sidecar) =
        rc_client_core::updater::find_sidecar_sha256_asset(info, asset_name).cloned()
    {
        if let Ok(text) = fetch_text_with_optional_mirror(clean_mirror, &sidecar.download_url) {
            if let Some(hash) = parse_single_sha256_sidecar(&text) {
                if let Some(target) = info.assets.iter_mut().find(|a| a.name == asset_name) {
                    target.sha256 = Some(hash);
                }
            }
        }
    }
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

/// 系统自带的 curl：仅认 `%SystemRoot%\System32\curl.exe`，防 `PATH` 劫持。
pub fn system_curl() -> Option<PathBuf> {
    let system_root = std::env::var_os("SystemRoot")?;
    let curl = PathBuf::from(system_root).join("System32").join("curl.exe");
    curl.is_file().then_some(curl)
}

/// 构造某目标 HTTPS URL 对应的 curl stdin 代理配置。
pub fn curl_proxy_config(url: &str) -> Result<String, String> {
    let resolved = rc_client_core::updater::resolve_updater_proxy(url)
        .map_err(|err| format!("更新请求代理配置无效：{err}"))?;
    build_curl_proxy_config(resolved.as_ref())
}

/// 将已解析的代理配置序列化为 curl `--config -` 配置指令（凭据绝不进入命令行）。
pub fn build_curl_proxy_config(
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

fn fetch_status_with_curl(
    curl: &Path,
    url: &str,
    accept: Option<&str>,
    max_bytes: u32,
    proxy_config: &str,
) -> Result<(u16, String), String> {
    let mut command = Command::new(curl);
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
    command.args(["--write-out", "\\nSTATUS:%{http_code}", "--", url]);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|err| format!("无法启动更新检查：{err}"))?;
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

/// 拆分 `curl --write-out \nSTATUS:%{http_code}` 输出的正文与状态码。
pub fn split_curl_output(stdout: &str) -> (&str, u16) {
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

/// 按 HTTP 状态码解析 GitHub Release JSON 响应。
pub fn parse_release_status(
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

/// 挑出本机更新安装包：优先 `.exe` 安装程序，其次 `.zip` 便携包。
pub fn pick_installer(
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

/// 解析 `.sha256` sidecar 文本中的 64 位 SHA-256 十六进制串。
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

/// 从 `curl -D` 响应头文件中解析最后一次（重定向后）的 `Content-Length`。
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

fn install_update_dir() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序路径: {e}"))?;
    let install_dir = exe
        .parent()
        .ok_or_else(|| "无法解析当前程序所在安装目录".to_string())?;
    Ok(install_dir.join(UPDATE_DIR_NAME))
}

/// 在指定目录下生成更新包保存路径，并清理遗留旧文件。
pub fn prepare_download_path_in(dir: &Path, asset_name: &str) -> Result<PathBuf, String> {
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

/// 清理指定目录中残留的 `.exe` 安装程序与响应头临时文件，保留 `.zip` 便携包。
pub fn cleanup_stale_files_in(dir: &Path) -> bool {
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

/// 异步清理安装目录 `Update` 中残留的旧安装程序与临时头文件。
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

/// 流式校验指定常规文件（拒绝重解析点/软链）的 SHA-256 摘要及字节体积范围，返回实际字节大小。
pub fn verify_file_sha256(
    path: &Path,
    expected_sha256: &str,
    max_bytes: u64,
) -> Result<u64, String> {
    if !rc_client_core::updater::is_valid_sha256_hex(expected_sha256) {
        return Err("期望 SHA-256 摘要格式无效".to_string());
    }
    if rc_win32core::pe_version::is_reparse_point(path)? {
        return Err("安装包路径不能为符号链接或重解析点".to_string());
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

/// 通过系统 `curl.exe` 下载单个已解析 HTTPS URL 至 `dest_path` 并完成 SHA-256 校验（默认上限 200 MiB）。
pub fn download_once_with_curl(
    url: &str,
    expected_sha256: &str,
    dest_path: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<u64, String> {
    download_verified_https_file_with_limit(
        url,
        expected_sha256,
        rc_client_core::updater::MAX_UPDATE_PACKAGE_BYTES,
        dest_path,
        cancel,
        on_progress,
    )
}

/// 通过系统 `curl.exe` 下载单个已解析 HTTPS URL 至 `dest_path`，强制执行自定义体积上限与 SHA-256 校验。
pub fn download_verified_https_file_with_limit(
    url: &str,
    expected_sha256: &str,
    max_bytes: u64,
    dest_path: &Path,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<u64, String> {
    if max_bytes == 0 {
        return Err("下载体积上限无效".to_string());
    }
    rc_client_core::updater::validate_update_https_url(url)?;
    if !rc_client_core::updater::is_valid_sha256_hex(expected_sha256) {
        return Err("期望 SHA-256 摘要格式无效".to_string());
    }
    let Some(curl) = system_curl() else {
        return Err("当前系统缺少 curl.exe，请使用手动下载".to_string());
    };
    if cancel.load(Ordering::Acquire) {
        return Err("已取消下载".to_string());
    }
    if let Some(parent) = dest_path.parent() {
        rc_win32core::session_probe::verify_no_reparse_points(parent)?;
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
        .ok_or_else(|| format!("下载路径缺少父目录: {}", dest_path.display()))?;
    let header_path = header_dir.join(format!("rc-update-hdr-{}-{stamp}.txt", std::process::id()));
    struct CleanupFile(PathBuf);
    impl Drop for CleanupFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let _hdr_guard = CleanupFile(header_path.clone());

    let resolved_proxy = rc_client_core::updater::resolve_updater_proxy(url)
        .map_err(|e| format!("下载代理配置无效：{e}"))?;
    let curl_proxy_cfg = build_curl_proxy_config(resolved_proxy.as_ref())?;

    let mut child = Command::new(&curl)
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
            &max_bytes.to_string(),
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
        .map_err(|e| format!("启动 curl 下载失败：{e}"))?;
    let child_job = rc_win32core::job::ChildJobGuard::attach(&child);
    let kill_child = |child: &mut std::process::Child,
                      job: &Option<rc_win32core::job::ChildJobGuard>| {
        if let Some(ref g) = job {
            g.terminate(1);
        }
        let _ = child.kill();
        let _ = child.wait();
    };

    if let Some(mut stdin) = child.stdin.take() {
        if let Err(e) = stdin.write_all(curl_proxy_cfg.as_bytes()) {
            drop(stdin);
            kill_child(&mut child, &child_job);
            let _ = fs::remove_file(dest_path);
            return Err(format!("向 curl 写入下载代理配置失败：{e}"));
        }
    }

    let mut total_bytes = 0u64;
    let mut last_reported = 0u64;
    let mut last_tick = Instant::now();

    loop {
        if cancel.load(Ordering::Acquire) {
            kill_child(&mut child, &child_job);
            let _ = fs::remove_file(dest_path);
            return Err("已取消下载".to_string());
        }

        if let Ok(hdr) = fs::read_to_string(&header_path) {
            total_bytes = parse_last_content_length(&hdr);
        }

        if let Ok(meta) = fs::symlink_metadata(dest_path) {
            let cur = meta.len();
            if cur > max_bytes {
                kill_child(&mut child, &child_job);
                let _ = fs::remove_file(dest_path);
                return Err(format!(
                    "下载文件体积超出安全上限（{}）",
                    format_bytes(max_bytes)
                ));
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
                        format!("下载失败（退出码 {:?}）", status.code())
                    } else {
                        format!("下载失败：{detail}")
                    });
                }
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(120)),
            Err(e) => {
                kill_child(&mut child, &child_job);
                let _ = fs::remove_file(dest_path);
                return Err(format!("等待下载进程失败：{e}"));
            }
        }
    }

    if cancel.load(Ordering::Acquire) {
        let _ = fs::remove_file(dest_path);
        return Err("已取消下载".to_string());
    }

    let final_size = match verify_file_sha256(dest_path, expected_sha256, max_bytes) {
        Ok(sz) => sz,
        Err(e) => {
            let _ = fs::remove_file(dest_path);
            return Err(e);
        }
    };
    on_progress(final_size, final_size);
    Ok(final_size)
}

/// 下载并双重校验官方虚拟显示器驱动安装包至 `%LOCALAPPDATA%\RabbitControl\VddStage`。
///
/// 安全不变量：
/// - 绝不叠加 GitHub 更新镜像前缀（严格直连或遵循系统/App 代理下载官方直链）；
/// - 创建目录前先调用 `verify_no_reparse_points` 防止 Junction 劫持，并自动清理历史残留；
/// - 强制执行 `max_bytes` 体积上限 + 固定 SHA-256 校验 + Win32 `WinVerifyTrust` Authenticode 离线签名复核。
pub fn download_verified_vdd_installer(
    url: &str,
    expected_sha256: &str,
    max_bytes: u64,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf, String> {
    const PINNED_PARSEC_VDD_URL: &str = "https://builds.parsec.app/vdd/parsec-vdd-0.45.0.0.exe";
    const MAX_ALLOWED_VDD_BYTES: u64 = 16 * 1024 * 1024;
    if url.trim() != PINNED_PARSEC_VDD_URL {
        return Err("驱动下载地址未命中官方锁定白名单，已拒绝下载".to_string());
    }
    if max_bytes == 0 || max_bytes > MAX_ALLOWED_VDD_BYTES {
        return Err("驱动安装包体积上限参数异常，已拒绝下载".to_string());
    }
    let base_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or_else(|| "无法读取 LOCALAPPDATA 环境变量，无法暂存驱动安装包".to_string())?;
    let stage_dir = base_dir.join("RabbitControl").join("VddStage");
    rc_win32core::session_probe::verify_no_reparse_points(&stage_dir)?;
    let dest_path = prepare_download_path_in(&stage_dir, "parsec-vdd-0.45.0.0.exe")?;

    let _size = download_verified_https_file_with_limit(
        PINNED_PARSEC_VDD_URL,
        expected_sha256,
        max_bytes,
        &dest_path,
        cancel,
        on_progress,
    )?;

    if let Err(err) = rc_win32core::wintrust::verify_authenticode_signature(&dest_path) {
        let _ = fs::remove_file(&dest_path);
        return Err(err);
    }
    if cancel.load(Ordering::Acquire) {
        let _ = fs::remove_file(&dest_path);
        return Err("已取消下载".to_string());
    }
    Ok(dest_path)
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
    let clean_mirror = rc_client_core::updater::sanitize_update_mirror_url(mirror_url)?;
    let effective_url = if clean_mirror.is_empty() {
        raw_url.to_string()
    } else {
        rc_client_core::updater::apply_mirror_prefix(&clean_mirror, raw_url)
            .unwrap_or_else(|_| raw_url.to_string())
    };

    match download_once_with_curl(
        &effective_url,
        expected_sha256,
        dest_path,
        cancel,
        on_progress,
    ) {
        Ok(size) => Ok(size),
        Err(first_err) if effective_url != raw_url && !cancel.load(Ordering::Acquire) => {
            download_once_with_curl(raw_url, expected_sha256, dest_path, cancel, on_progress)
                .map_err(|direct_err| {
                    format!("镜像与直连下载均失败（镜像: {first_err}；直连: {direct_err}）")
                })
        }
        Err(err) => Err(err),
    }
}

fn schedule_pre_restart_session_switch() {
    let _ = std::thread::Builder::new()
        .name("rc-win-upd-pre-restart".to_string())
        .spawn(|| {
            // 等待 HostUpdateWorker 将 UpdateStatus(Restarting) 送达控制端后再优雅告别，
            // 避免控制端在 installing 阶段误收到连接断开。
            std::thread::sleep(Duration::from_millis(650));
            if let Some(hook) = PRE_RESTART_HOOK.get() {
                hook();
            }
        });
}

fn install_verified_remote_exe(
    package_path: &Path,
    expected_sha256: &str,
    restart_after: bool,
) -> Result<(), String> {
    let is_exe = package_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return Err("Windows 远程自动更新仅支持 .exe 安装程序".to_string());
    }
    let _ = verify_file_sha256(
        package_path,
        expected_sha256,
        rc_client_core::updater::MAX_UPDATE_PACKAGE_BYTES,
    )?;
    let pe_raw = rc_win32core::pe_version::read_pe_file_version(package_path)?;
    let target_ver = check_pe_version_upgrade(&pe_raw, CURRENT_VERSION, None)?;

    if crate::daemon_ipc::reachable_fast() {
        // 同步交由 LocalSystem 守护服务隔离拷贝、二次核验并排程静默升级（/RC_REMOTE_UPDATE）。
        crate::daemon_ipc::install_update(package_path, expected_sha256, &target_ver)?;
        if restart_after {
            schedule_pre_restart_session_switch();
        }
        return Ok(());
    }

    if rc_win32core::token::is_current_process_elevated() {
        // 严禁暂存至 `{app}\Update`（普通用户可写，900ms 延迟存在管理员 LPE TOCTOU），
        // 统一隔离拷贝至 `SYSTEM + Administrators` 保护性 DACL 目录 `%ProgramData%\RabbitControl\UpdateStage`。
        let programdata = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        let root_dir = programdata.join("RabbitControl");
        let stage_dir = rc_win32core::wintrust::ensure_protected_system_admin_dir(
            &root_dir,
            &root_dir.join("UpdateStage"),
        )?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let staged_path = stage_dir.join(format!("rc-elev-{}-{stamp}.exe", std::process::id()));
        rc_win32core::wintrust::safe_copy_regular_file_capped(
            package_path,
            &staged_path,
            rc_client_core::updater::MAX_UPDATE_PACKAGE_BYTES,
        )?;
        let verify_staged = (|| -> Result<(), String> {
            let _ = verify_file_sha256(
                &staged_path,
                expected_sha256,
                rc_client_core::updater::MAX_UPDATE_PACKAGE_BYTES,
            )?;
            let staged_pe = rc_win32core::pe_version::read_pe_file_version(&staged_path)?;
            let _ = check_pe_version_upgrade(&staged_pe, CURRENT_VERSION, Some(&target_ver))?;
            rc_win32core::wintrust::verify_installer_authenticode_policy(&staged_path, None)
        })();
        if let Err(err) = verify_staged {
            let _ = fs::remove_file(&staged_path);
            return Err(err);
        }
        let staged_for_thread = staged_path.clone();
        std::thread::Builder::new()
            .name("rc-win-elevated-upd".to_string())
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(900));
                if let Err(err) = rc_win32core::pe_version::spawn_detached_exe(
                    &staged_for_thread,
                    "/SP- /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /RC_AUTOUPDATE",
                ) {
                    tracing::error!("[updater] 提权模式启动安装程序失败：{err}");
                    let _ = fs::remove_file(&staged_for_thread);
                }
            })
            .map_err(|e| {
                let _ = fs::remove_file(&staged_path);
                format!("创建提权安装拉起线程失败：{e}")
            })?;
        if restart_after {
            schedule_pre_restart_session_switch();
        }
        return Ok(());
    }

    Err(
        "当前 Windows 被控端未安装系统后台服务且非管理员权限，无法远程静默安装更新；请先在被控端「设置 → 常规」安装系统后台服务后重试"
            .to_string(),
    )
}

/// 注入到 `rc_client_core::platform` 的 Windows 远程更新钩子实现。
pub struct WinUpdateHooks;

impl rc_client_core::platform::ClientUpdateHooks for WinUpdateHooks {
    fn current_app_version(&self) -> String {
        CURRENT_VERSION.to_string()
    }

    fn current_app_arch(&self) -> &'static str {
        if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            std::env::consts::ARCH
        }
    }

    fn can_self_update(&self) -> bool {
        cfg!(all(target_os = "windows", target_arch = "x86_64"))
            && (crate::daemon_ipc::reachable_fast()
                || rc_win32core::token::is_current_process_elevated())
    }

    fn is_system_service_installed(&self) -> bool {
        crate::daemon_ipc::reachable_fast()
    }

    fn fetch_latest_release(
        &self,
        mirror_url: &str,
    ) -> Result<rc_client_core::updater::ReleaseInfo, String> {
        fetch_latest_release(mirror_url)?.ok_or_else(|| "当前尚无发布版本".to_string())
    }

    fn download_update_package(
        &self,
        url: &str,
        expected_sha256: &str,
        dest_path: &Path,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(), String> {
        // Core 已完成 mirror_url 拼接，直接请求入参 url（绝不二次叠加镜像前缀）。
        download_once_with_curl(url, expected_sha256, dest_path, cancel, on_progress).map(|_| ())
    }

    fn install_verified_update(
        &self,
        package_path: &Path,
        expected_sha256: &str,
        restart_after: bool,
        _is_remote_headless: bool,
    ) -> Result<(), String> {
        install_verified_remote_exe(package_path, expected_sha256, restart_after)
    }
}

/// 注入到 `rc_client_core::updater` 的 Windows 安装前更新包验签器。
///
/// 在核心层进入安装流程前强制执行 `.exe` 后缀、非重解析点、SHA-256、PE 版本严格防降级与
/// Authenticode 签名策略校验；失败时核心层会立即删除安装包并终止安装。
pub struct WinUpdatePackageVerifier;

impl rc_client_core::updater::UpdatePackageVerifier for WinUpdatePackageVerifier {
    fn verify_package(
        &self,
        pkg_path: &Path,
        expected_sha256: &str,
        target_version: &str,
    ) -> Result<(), String> {
        let is_exe = pkg_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
        if !is_exe {
            return Err("Windows 远程自动更新仅支持 .exe 安装程序".to_string());
        }
        rc_win32core::session_probe::verify_no_reparse_points(pkg_path)?;
        let _ = verify_file_sha256(
            pkg_path,
            expected_sha256,
            rc_client_core::updater::MAX_UPDATE_PACKAGE_BYTES,
        )?;
        let pe_raw = rc_win32core::pe_version::read_pe_file_version(pkg_path)?;
        let _ = check_pe_version_upgrade(&pe_raw, CURRENT_VERSION, Some(target_version))?;
        rc_win32core::wintrust::verify_installer_authenticode_policy(pkg_path, None)
    }
}

/// 在 `rc-ui` 与 `rc-host-agent` 启动阶段注册 Windows 更新钩子与安装前验签器（幂等）。
pub fn register_win_update_hooks() -> bool {
    let _ = rc_client_core::updater::register_update_package_verifier(Arc::new(
        WinUpdatePackageVerifier,
    ));
    rc_client_core::platform::register_update_hooks(Arc::new(WinUpdateHooks))
}

#[cfg(test)]
#[path = "updater_tests.rs"]
mod tests;
