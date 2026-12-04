//! 自动更新检测（M6.3a）：查询 GitHub Releases 最新版。
//!
//! 用系统自带的 `curl.exe`（`%SystemRoot%\System32`，Windows 10 1803 起都有）请求 GitHub API，
//! 不给 rc-ui 增加 HTTP 客户端依赖；再用 core 的版本解析与比较。出站代理与信令 / REST /
//! 中继共用同一份配置（`AppPrefs.proxy`，经 `updater::resolve_updater_proxy` 解析，含 Bypass
//! 与 `NO_PROXY`）：HTTP 与 SOCKS5 都支持，凭据经 stdin 的 `--config -` 传给 curl，不出现在
//! 进程命令行上——做法与 macOS 的更新器一致。没有 curl.exe 的系统退回 PowerShell
//! `Invoke-WebRequest`（只有系统代理生效）。
//!
//! 当前只做「检测 + 提示」：下载与自替换未实现，「立即更新」打开安装包的下载地址。
//!
//! 仓库没有任何 Release 时 GitHub 对 `releases/latest` 返回 404——这是正常
//! 状态而不是故障，文案上要和网络错误区分开。

#![deny(missing_docs)]

use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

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
/// 主界面自己没有控制台时（被托盘拉起、发布版），不加这个标志 Windows 会给 PowerShell 新开一个
/// 黑色命令行窗口，请求跑完才消失——每次检查更新都闪一下。
const CREATE_NO_WINDOW: u32 = 0x0800;
/// 当前版本（Cargo 包版本）。
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
/// 问题反馈页面（「提交反馈」打开的地址）。
pub const ISSUES_URL: &str = "https://github.com/TokenBoom/rabbitcontrol-win/issues";
/// 开源仓库首页（「关于」里打开的地址）。
pub const REPO_URL: &str = "https://github.com/TokenBoom/rabbitcontrol-win";
/// 单次请求超时（秒）。
const REQUEST_TIMEOUT_SECS: u32 = 20;
/// 建立连接的超时（秒）：连不上（含连不上代理）别等满整个超时。
const CONNECT_TIMEOUT_SECS: u32 = 15;
/// 响应正文上限（字节）：一条 Release 的 JSON 不到 100 KiB，超了就当响应异常掐掉。
const MAX_RESPONSE_BYTES: u32 = 1024 * 1024;
/// 更新说明在弹窗里最多显示这么多字符。
const NOTES_LIMIT: usize = 1200;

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

    /// 弹窗里的更新说明：去掉 Markdown 符号的纯文本（见 [`plain_notes`]）。
    pub fn plain_notes(&self) -> String {
        plain_notes(&self.notes)
    }
}

/// 检查 GitHub Releases 是否有新版本。
///
/// 会发起一次网络请求（≤ 20 秒），调用方须在工作线程执行。
/// 网络错误或被 API 拒绝时返回 `Err(可直接展示的原因)`。
pub fn check() -> Result<UpdateCheck, String> {
    match system_curl() {
        Some(curl) => fetch_with_curl(&curl, API_URL, &curl_proxy_config(API_URL)?),
        None => fetch_with_powershell(API_URL),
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
    let authority = if proxy.host.contains(':') && !proxy.host.starts_with('[') {
        format!("[{}]:{}", proxy.host, proxy.port)
    } else {
        format!("{}:{}", proxy.host, proxy.port)
    };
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

/// 用 curl 取一次 Release 信息。
fn fetch_with_curl(
    curl: &std::path::Path,
    url: &str,
    proxy_config: &str,
) -> Result<UpdateCheck, String> {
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
        &MAX_RESPONSE_BYTES.to_string(),
        "--user-agent",
        &format!("rabbitcontrol-win/{CURRENT_VERSION}"),
        "--header",
        "Accept: application/vnd.github+json",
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
    // 配置只有几十字节，先写 stdin 再等输出不会互相等（管道装得下）
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        stdin
            .write_all(proxy_config.as_bytes())
            .map_err(|err| format!("更新检查未能运行：{err}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|err| format!("更新检查未能运行：{err}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (body, status) = split_curl_output(&stdout);
    parse_response(status, body)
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

/// 没有 curl.exe 时的退路：PowerShell `Invoke-WebRequest`，只有系统代理生效
/// （手动代理、含 SOCKS5 的都不生效）。
fn fetch_with_powershell(url: &str) -> Result<UpdateCheck, String> {
    let script = PS_SCRIPT
        .replace("__URL__", url)
        .replace("__VERSION__", CURRENT_VERSION)
        .replace("__TIMEOUT__", &REQUEST_TIMEOUT_SECS.to_string());
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|err| format!("无法启动更新检查：{err}"))?;
    if !output.status.success() {
        return Err("更新检查未能运行".into());
    }
    // 脚本的输出：首行 `STATUS:<码>` + 正文
    let raw = String::from_utf8_lossy(&output.stdout);
    let raw = raw.trim();
    let (status_line, body) = raw.split_once('\n').unwrap_or((raw, ""));
    let status: u16 = status_line
        .trim()
        .strip_prefix("STATUS:")
        .and_then(|code| code.trim().parse().ok())
        .ok_or("更新检查返回了无法识别的内容")?;
    parse_response(status, body.trim())
}

/// 按 HTTP 状态码与正文得出检查结果。
fn parse_response(status: u16, body: &str) -> Result<UpdateCheck, String> {
    match status {
        200 => {
            let info = rc_client_core::updater::parse_github_release_json(body.trim())
                .map_err(|err| format!("解析 Release 信息失败：{err}"))?;
            Ok(UpdateCheck {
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
                download_url: pick_installer(&info.assets),
            })
        }
        404 => Ok(UpdateCheck {
            latest: None,
            url: format!("https://github.com/{REPO}/releases"),
            is_newer: false,
            title: String::new(),
            notes: String::new(),
            published_at: String::new(),
            download_url: None,
        }),
        403 | 429 => Err("GitHub API 请求过于频繁，请稍后再试".into()),
        0 => Err("无法连接 GitHub，请检查网络或代理设置".into()),
        other => Err(format!("GitHub API 返回 HTTP {other}")),
    }
}

/// 挑出本机对应的安装包：优先匹配直接安装程序（`rabbitcontrol-win-*.exe` / `.exe`），
/// 没有时回退便携包（`rabbitcontrol-win-*.zip` / `.zip`），都没有就交给发布页面。
fn pick_installer(assets: &[rc_client_core::updater::ReleaseAsset]) -> Option<String> {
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
    pick_by_ext(".exe")
        .or_else(|| pick_by_ext(".zip"))
        .map(|asset| asset.download_url.clone())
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
        let result = check();
        println!("LIVE update check: {result:?}");
        let check = result.expect("真实请求应成功返回（包括 404 表示尚无 Release）");
        println!("LIVE status text: {}", check.status_text());
    }
}
