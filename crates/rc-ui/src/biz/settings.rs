use std::path::Path;

use rc_client_core::auth_client::AuthHttpClient;
use rc_client_core::server_config::{self, ServerConfig};

use crate::biz::auth;

/// 首次配置时的默认服务器输入地址。
pub const DEFAULT_ORIGIN_INPUT: &str = "https://127.0.0.1:21118";

/// 解析后的服务器 API 接入端点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerOrigin {
    pub host: String,
    pub api_port: u16,
    pub use_https: bool,
}

/// 门禁预检探测结果（未写入磁盘）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbePreview {
    pub origin: ServerOrigin,
    pub status: String,
    pub version: String,
    pub latency_ms: u64,
    pub ca_fingerprint_sha256: Option<String>,
    pub tls_leaf_fingerprint_sha256: Option<String>,
    pub allow_registration: bool,
}

/// 解析用户输入的服务器地址，规范化协议、主机名与端口。
#[cfg(test)]
pub fn parse_origin(input: &str) -> Result<ServerOrigin, String> {
    parse_origin_with_options(input, None)
}

/// 解析用户输入的服务器地址，支持显式覆盖 API 端口。
///
/// HTTPS 已全生态强制（core v0.2.75 起 `ServerConfig` 归一化 + 客户端 fail-closed）：
/// 明文 `http://` 在解析这一层就直接拒绝，不再放行本机回环调试地址。
pub(crate) fn parse_origin_with_options(
    input: &str,
    api_port: Option<u16>,
) -> Result<ServerOrigin, String> {
    if api_port == Some(0) {
        return Err("API 端口必须是 1-65535 之间的整数。".to_string());
    }
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("请输入有效的服务器地址，例如 https://example.com:21118。".to_string());
    }
    if trimmed.chars().any(char::is_whitespace) || trimmed.chars().any(char::is_control) {
        return Err("服务器地址不能包含空白或控制字符。".to_string());
    }

    let (_, default_port, remainder) =
        if let Some(rest) = strip_prefix_ignore_case(trimmed, "https://") {
            (true, 443, rest)
        } else if strip_prefix_ignore_case(trimmed, "http://").is_some() {
            return Err("已强制启用 HTTPS (TLS 1.3)：请使用 https:// 服务器地址。".to_string());
        } else if trimmed.contains("://") {
            return Err("仅支持 HTTPS 服务器地址。".to_string());
        } else {
            (false, server_config::DEFAULT_API_PORT, trimmed)
        };

    let host_port = remainder.trim_end_matches('/');
    if host_port.is_empty() {
        return Err("请输入有效的服务器地址，例如 https://example.com:21118。".to_string());
    }
    if host_port.contains(['/', '?', '#', '@']) {
        return Err("仅填写协议、主机和端口，请移除路径、账号或查询参数。".to_string());
    }

    let (host, parsed_port) = server_config::parse_server_input(host_port, default_port)?;
    // 裸主机名或未显式指定端口时，允许外部表单覆盖 API 端口
    let has_explicit_port = if host_port.starts_with('[') {
        host_port.contains("]:")
    } else {
        host_port.contains(':')
    };
    let effective_port = if has_explicit_port {
        parsed_port
    } else {
        api_port.unwrap_or(parsed_port)
    };

    Ok(ServerOrigin {
        host,
        api_port: effective_port,
        use_https: true,
    })
}

fn strip_prefix_ignore_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &value[prefix.len()..])
}

/// 格式化用于状态栏显示的服务器地址。
pub fn format_origin(cfg: &ServerConfig) -> String {
    if !cfg.is_configured() {
        return "未配置服务器".to_string();
    }
    cfg.api_base_url()
        .unwrap_or_else(|| "未配置服务器".to_string())
}

/// 解析端口输入框内容；留空回退默认端口，非空需为 1..=65535 的整数。
pub fn parse_port(input: &str, default_port: u16, label: &str) -> Result<u16, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(default_port);
    }
    match trimmed.parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => Err(format!("{label}必须是 1-65535 之间的整数。")),
    }
}

/// 返回有效的信令与中继端口（为 0 时回退默认值）。
pub fn effective_ports(cfg: &ServerConfig) -> (u16, u16) {
    (
        if cfg.signal_port == 0 {
            server_config::DEFAULT_SIGNAL_PORT
        } else {
            cfg.signal_port
        },
        if cfg.relay_port == 0 {
            server_config::DEFAULT_RELAY_PORT
        } else {
            cfg.relay_port
        },
    )
}

/// 格式化用于设置页展示的完整服务器摘要（含信令与中继端口）。
pub fn format_server_summary(cfg: &ServerConfig) -> String {
    if !cfg.is_configured() {
        return "未配置服务器".to_string();
    }
    format!(
        "{}（信令 {} / 中继 {}）",
        format_origin(cfg),
        cfg.signal_port,
        cfg.relay_port
    )
}

/// 生成设置页输入框的初始可编辑服务器地址。
pub fn editable_origin(cfg: &ServerConfig) -> String {
    cfg.api_base_url()
        .unwrap_or_else(|| DEFAULT_ORIGIN_INPUT.to_string())
}

/// 从指定路径加载服务器配置，失败或缺失时回退默认配置。
pub fn load_config_from(path: &Path) -> ServerConfig {
    server_config::load_from_path(path)
}

/// 仅探测目标服务器健康状态、CA 指纹与注册策略，不写入配置文件。
pub fn probe_server_only(input: &str, api_port: Option<u16>) -> Result<ProbePreview, String> {
    let origin = parse_origin_with_options(input, api_port)?;
    let client = AuthHttpClient::new(origin.host.clone(), origin.api_port, origin.use_https, None)
        .map_err(auth::format_auth_error)?;
    let probe = client.probe_server(None).map_err(auth::format_auth_error)?;
    let ca_fingerprint_sha256 = probe
        .ca_bundle
        .as_ref()
        .map(|b| b.ca_fingerprint_sha256.clone())
        .or_else(|| probe.health.ca_fingerprint_sha256.clone());
    Ok(ProbePreview {
        origin,
        status: probe.health.status,
        version: probe.health.version,
        latency_ms: probe.latency_ms,
        ca_fingerprint_sha256,
        tls_leaf_fingerprint_sha256: probe.tls_leaf_fingerprint_sha256,
        allow_registration: probe.allow_registration,
    })
}

/// 规范化 64 位十六进制 SHA-256 CA 证书指纹（忽略空白与冒号，统一小写）；格式非法返回 `None`。
pub fn normalize_ca_fingerprint(raw: Option<&str>) -> Option<String> {
    let cleaned: String = raw?
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != ':')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if cleaned.len() == 64 && cleaned.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(cleaned)
    } else {
        None
    }
}

/// 探测目标服务器（支持显式端口与期望 CA 指纹校验）并写入配置；
/// 返回 `(新配置, 端点是否变更, 是否允许注册)`。HTTPS 与 CA 指纹核验已强制（fail-closed）。
pub fn probe_and_save_server_with_options(
    current: &ServerConfig,
    input: &str,
    api_port: Option<u16>,
    signal_port: Option<u16>,
    relay_port: Option<u16>,
    expected_ca_fingerprint_sha256: Option<&str>,
    path: &Path,
) -> Result<(ServerConfig, bool, bool), String> {
    for (port, label) in [
        (api_port, "API 端口"),
        (signal_port, "信令端口"),
        (relay_port, "中继端口"),
    ] {
        if port == Some(0) {
            return Err(format!("{label}必须是 1-65535 之间的整数。"));
        }
    }

    let raw_expected = expected_ca_fingerprint_sha256
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "首次连接服务器前请先点击「检测连接」并核对服务器 CA 证书指纹。".to_string()
        })?;
    let expected_fp = normalize_ca_fingerprint(Some(raw_expected)).ok_or_else(|| {
        "期望的服务器 CA 证书指纹格式无效（应为 64 位 SHA-256 十六进制串）。".to_string()
    })?;

    let origin = parse_origin_with_options(input, api_port)?;
    let client = AuthHttpClient::new(origin.host.clone(), origin.api_port, origin.use_https, None)
        .map_err(auth::format_auth_error)?;
    let probe = client
        .probe_server(Some(&expected_fp))
        .map_err(auth::format_auth_error)?;

    let ca_fp = probe
        .ca_bundle
        .as_ref()
        .map(|b| b.ca_fingerprint_sha256.clone())
        .or_else(|| probe.health.ca_fingerprint_sha256.clone());
    let norm_server_fp = normalize_ca_fingerprint(ca_fp.as_deref()).ok_or_else(|| {
        "服务器未返回有效的 Root CA 证书指纹，无法信任并保存该服务器。".to_string()
    })?;
    if norm_server_fp != expected_fp {
        return Err(format!(
            "服务器 CA 证书指纹不匹配（期望 {expected_fp}，实际 {norm_server_fp}）。"
        ));
    }

    let endpoint_changed = !current.enabled
        || current.server_host != origin.host
        || current.api_port != origin.api_port
        || current.use_https != origin.use_https
        || normalize_ca_fingerprint(current.ca_fingerprint_sha256.as_deref()).as_deref()
            != Some(norm_server_fp.as_str());

    let (cur_signal, cur_relay) = effective_ports(current);
    let effective_signal_port = signal_port.unwrap_or(if endpoint_changed {
        server_config::DEFAULT_SIGNAL_PORT
    } else {
        cur_signal
    });
    let effective_relay_port = relay_port.unwrap_or(if endpoint_changed {
        server_config::DEFAULT_RELAY_PORT
    } else {
        cur_relay
    });

    let next = ServerConfig {
        enabled: true,
        server_host: origin.host,
        signal_port: effective_signal_port,
        relay_port: effective_relay_port,
        api_port: origin.api_port,
        use_https: origin.use_https,
        ca_fingerprint_sha256: Some(norm_server_fp),
        ca_cert_pem: probe.ca_bundle.as_ref().map(|b| b.ca_cert_pem.clone()),
        server_auth_pubkey_hex: probe.ca_bundle.as_ref().map(|b| b.auth_pubkey_hex.clone()),
        device_key: current.device_key.clone(),
        cached_device_id: if endpoint_changed {
            None
        } else {
            current.cached_device_id.clone()
        },
    };

    server_config::save_to_path(path, &next)?;
    Ok((next, endpoint_changed, probe.allow_registration))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn resolves_server_origins() {
        assert_eq!(
            parse_origin("host.local").unwrap(),
            ServerOrigin {
                host: "host.local".to_string(),
                api_port: 21118,
                use_https: true,
            }
        );
        assert_eq!(
            parse_origin("host.local:443").unwrap(),
            ServerOrigin {
                host: "host.local".to_string(),
                api_port: 443,
                use_https: true,
            }
        );
        assert_eq!(
            parse_origin("https://host.local").unwrap(),
            ServerOrigin {
                host: "host.local".to_string(),
                api_port: 443,
                use_https: true,
            }
        );
        assert_eq!(
            parse_origin("https://host.local:8443/").unwrap(),
            ServerOrigin {
                host: "host.local".to_string(),
                api_port: 8443,
                use_https: true,
            }
        );
        // HTTPS 已强制：明文 http://（含本机回环）在解析层一律拒绝
        for http_input in [
            "http://[::1]:32100",
            "http://localhost",
            "http://127.0.0.1:21118",
            "http://one.test",
        ] {
            assert!(
                parse_origin(http_input).is_err(),
                "{http_input} 应被强制 HTTPS 拒绝"
            );
        }
        for invalid in [
            "",
            "   ",
            "https://one.test/api",
            "http://one.test",
            "https://user:pass@one.test",
            "https://one.test/#f",
            "https://one.test?a=1",
            "tcp://one.test:21118",
        ] {
            assert!(parse_origin(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn load_and_save_server_config_roundtrip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rc-win-settings-test-{nanos}"));
        let path = dir.join("server.json");

        let default_cfg = load_config_from(&path);
        assert!(!default_cfg.is_configured());
        assert_eq!(format_origin(&default_cfg), "未配置服务器");
        assert_eq!(editable_origin(&default_cfg), DEFAULT_ORIGIN_INPUT);

        // 写入 use_https = false 也会被归一化成 true（core v0.2.75 fail-closed）
        let mut saved = ServerConfig {
            enabled: true,
            server_host: "127.0.0.1".to_string(),
            signal_port: 21116,
            relay_port: 21117,
            api_port: 21118,
            use_https: false,
            ca_fingerprint_sha256: None,
            // is_configured（core v0.2.75）要求 Root CA 已锚定
            ca_cert_pem: Some(
                "-----BEGIN CERTIFICATE-----
test-ca
-----END CERTIFICATE-----"
                    .to_string(),
            ),
            server_auth_pubkey_hex: None,
            device_key: default_cfg.device_key.clone(),
            cached_device_id: Some("604928235".to_string()),
        };
        server_config::save_to_path(&path, &saved).unwrap();
        saved.use_https = true;

        let loaded = load_config_from(&path);
        assert_eq!(loaded, saved);
        assert_eq!(format_origin(&loaded), "https://127.0.0.1:21118");
        assert_eq!(editable_origin(&loaded), "https://127.0.0.1:21118");
        assert_eq!(
            format_server_summary(&loaded),
            "https://127.0.0.1:21118（信令 21116 / 中继 21117）"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_port_validates_and_falls_back_to_default() {
        assert_eq!(parse_port("", 21116, "信令端口").unwrap(), 21116);
        assert_eq!(parse_port("   ", 21117, "中继端口").unwrap(), 21117);
        assert_eq!(parse_port(" 41116 ", 21116, "信令端口").unwrap(), 41116);
        assert_eq!(parse_port("65535", 21117, "中继端口").unwrap(), 65535);

        for invalid in ["0", "-1", "65536", "abc", "21116a"] {
            assert!(parse_port(invalid, 21116, "信令端口").is_err(), "{invalid}");
        }
    }

    #[test]
    fn parse_origin_with_options_respects_custom_api_port_and_forces_https() {
        assert_eq!(
            parse_origin_with_options("rc.example.com", Some(28443)).unwrap(),
            ServerOrigin {
                host: "rc.example.com".to_string(),
                api_port: 28443,
                use_https: true,
            }
        );
        assert_eq!(
            parse_origin_with_options("127.0.0.1", Some(21188)).unwrap(),
            ServerOrigin {
                host: "127.0.0.1".to_string(),
                api_port: 21188,
                use_https: true,
            }
        );
        assert!(parse_origin_with_options("http://rc.example.com", Some(21118)).is_err());
        assert!(parse_origin_with_options("rc.example.com", Some(0)).is_err());
    }

    #[test]
    fn normalize_ca_fingerprint_accepts_colon_upper_and_rejects_invalid() {
        let raw = "AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:\
                   AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99";
        let norm = normalize_ca_fingerprint(Some(raw)).expect("valid 64-hex fingerprint");
        assert_eq!(norm.len(), 64);
        assert_eq!(
            norm,
            "aabbccddeeff00112233445566778899aabbccddeeff00112233445566778899"
        );
        assert_eq!(normalize_ca_fingerprint(None), None);
        assert_eq!(normalize_ca_fingerprint(Some("")), None);
        assert_eq!(normalize_ca_fingerprint(Some("deadbeef")), None);
        assert_eq!(normalize_ca_fingerprint(Some(&"g".repeat(64))), None);
    }

    #[test]
    fn probe_and_save_server_fails_closed_without_expected_ca_fingerprint() {
        let cfg = ServerConfig::default();
        let path = std::env::temp_dir().join("rc-win-tofu-fail-closed.json");
        let err = probe_and_save_server_with_options(
            &cfg,
            "https://127.0.0.1:21118",
            None,
            None,
            None,
            None,
            &path,
        )
        .expect_err("saving server without expected CA fingerprint must fail closed");
        assert!(err.contains("CA 证书指纹"), "unexpected error: {err}");

        let bad_fmt = probe_and_save_server_with_options(
            &cfg,
            "https://127.0.0.1:21118",
            None,
            None,
            None,
            Some("not-a-valid-sha256"),
            &path,
        )
        .expect_err("malformed CA fingerprint must fail closed");
        assert!(bad_fmt.contains("格式无效"), "unexpected error: {bad_fmt}");
    }
}
