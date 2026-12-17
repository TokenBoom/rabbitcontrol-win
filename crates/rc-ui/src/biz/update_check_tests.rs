use std::fs;

use rc_appcore::updater::{
    build_curl_proxy_config, cleanup_stale_files_in, curl_proxy_config, parse_last_content_length,
    parse_release_status, parse_single_sha256_sidecar, prepare_download_path_in, split_curl_output,
    verify_file_sha256, API_URL, CREATE_NO_WINDOW, REPO, UPDATE_DIR_NAME,
};

use super::*;

fn parse_response(status: u16, body: &str) -> Result<UpdateCheck, String> {
    match parse_release_status(status, body)? {
        Some(info) => Ok(build_update_check(info)),
        None => Ok(empty_release_check()),
    }
}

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
    );
    assert_eq!(
        check.effective_install_url("https://mirror.example.com/"),
        "https://mirror.example.com/https://example.com/rabbitcontrol-win-v99.0.0.zip",
    );
    assert_eq!(
        plain_notes(&check.notes),
        "【更新内容】\n• 真终端\n• 界面改版"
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
    let headers =
        "HTTP/1.1 302 Found\r\nContent-Length: 148\r\n\r\nHTTP/2 200\r\ncontent-length: 41943040\r\n\r\n";
    assert_eq!(parse_last_content_length(headers), 41943040);

    let chunked =
        "HTTP/1.1 302 Found\r\nContent-Length: 148\r\n\r\nHTTP/2 200\r\nTransfer-Encoding: chunked\r\n\r\n";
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
        format!("https://github.com/{REPO}/releases").as_str(),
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
    assert_eq!(split_curl_output(""), ("", 0));
    let (body, status) = split_curl_output("x\nSTATUS:000\nSTATUS:404");
    assert_eq!((body, status), ("x\nSTATUS:000", 404));
}

#[test]
fn curl_proxy_config_covers_direct_http_socks_and_credentials() {
    use rc_client_core::proxy::ProxyProtocol;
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

    let next_path = prepare_download_path_in(&dir, "rabbitcontrol-win-v1.0.0-setup.exe").unwrap();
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

#[test]
#[ignore]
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
