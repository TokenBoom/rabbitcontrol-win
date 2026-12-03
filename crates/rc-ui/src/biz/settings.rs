use std::net::IpAddr;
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
    parse_origin_with_options(input, None, None)
}

/// 解析用户输入的服务器地址，支持显式覆盖 API 端口与 HTTPS 开关。
pub fn parse_origin_with_options(
    input: &str,
    api_port: Option<u16>,
    use_https: Option<bool>,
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

    let (scheme_https, default_port, remainder) =
        if let Some(rest) = strip_prefix_ignore_case(trimmed, "https://") {
            (Some(true), 443, rest)
        } else if let Some(rest) = strip_prefix_ignore_case(trimmed, "http://") {
            (Some(false), 80, rest)
        } else if trimmed.contains("://") {
            return Err("仅支持 HTTPS 或本机 HTTP 调试地址。".to_string());
        } else {
            (None, server_config::DEFAULT_API_PORT, trimmed)
        };

    let host_port = remainder.trim_end_matches('/');
    if host_port.is_empty() {
        return Err("请输入有效的服务器地址，例如 https://example.com:21118。".to_string());
    }
    if host_port.contains(['/', '?', '#', '@']) {
        return Err("仅填写协议、主机和端口，请移除路径、账号或查询参数。".to_string());
    }

    let (host, parsed_port) = server_config::parse_server_input(host_port, default_port)?;
    let resolved_https = match (scheme_https, use_https) {
        (Some(explicit), _) => explicit,
        (None, Some(checked)) => checked,
        (None, None) => true,
    };
    // 裸主机名或未显式指定端口时，允许外部表单覆盖 API 端口
    let has_explicit_port = if host_port.starts_with('[') {
        host_port.contains("]:")
    } else {
        host_port.contains(':')
    };
    let effective_port = if has_explicit_port {
        parsed_port
    } else if let Some(override_port) = api_port {
        override_port
    } else if scheme_https.is_some() {
        parsed_port
    } else {
        default_port
    };

    if !resolved_https {
        let is_loopback = host.eq_ignore_ascii_case("localhost")
            || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
        if !is_loopback {
            return Err("远程服务器需使用 HTTPS。本机调试可使用 HTTP。".to_string());
        }
    }

    Ok(ServerOrigin {
        host,
        api_port: effective_port,
        use_https: resolved_https,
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
pub fn probe_server_only(
    input: &str,
    api_port: Option<u16>,
    use_https: Option<bool>,
) -> Result<ProbePreview, String> {
    let origin = parse_origin_with_options(input, api_port, use_https)?;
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

/// 探测目标服务器（支持显式 API 端口、HTTPS 与期望 CA 指纹校验）并写入配置；
/// 返回 `(新配置, 端点是否变更, 是否允许注册)`。
#[allow(clippy::too_many_arguments)]
pub fn probe_and_save_server_with_options(
    current: &ServerConfig,
    input: &str,
    api_port: Option<u16>,
    signal_port: Option<u16>,
    relay_port: Option<u16>,
    use_https: Option<bool>,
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

    let origin = parse_origin_with_options(input, api_port, use_https)?;
    let client = AuthHttpClient::new(origin.host.clone(), origin.api_port, origin.use_https, None)
        .map_err(auth::format_auth_error)?;
    let probe = client
        .probe_server(expected_ca_fingerprint_sha256)
        .map_err(auth::format_auth_error)?;

    let ca_fp = probe
        .ca_bundle
        .as_ref()
        .map(|b| b.ca_fingerprint_sha256.clone())
        .or_else(|| probe.health.ca_fingerprint_sha256.clone());

    let endpoint_changed = !current.enabled
        || current.server_host != origin.host
        || current.api_port != origin.api_port
        || current.use_https != origin.use_https
        || current.ca_fingerprint_sha256 != ca_fp;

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
        ca_fingerprint_sha256: ca_fp,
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
        assert_eq!(
            parse_origin("http://[::1]:32100").unwrap(),
            ServerOrigin {
                host: "::1".to_string(),
                api_port: 32100,
                use_https: false,
            }
        );
        assert_eq!(
            parse_origin("http://localhost").unwrap(),
            ServerOrigin {
                host: "localhost".to_string(),
                api_port: 80,
                use_https: false,
            }
        );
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

        let saved = ServerConfig {
            enabled: true,
            server_host: "127.0.0.1".to_string(),
            signal_port: 21116,
            relay_port: 21117,
            api_port: 21118,
            use_https: false,
            ca_fingerprint_sha256: None,
            ca_cert_pem: None,
            server_auth_pubkey_hex: None,
            device_key: default_cfg.device_key.clone(),
            cached_device_id: Some("604928235".to_string()),
        };
        server_config::save_to_path(&path, &saved).unwrap();

        let loaded = load_config_from(&path);
        assert_eq!(loaded, saved);
        assert_eq!(format_origin(&loaded), "http://127.0.0.1:21118");
        assert_eq!(editable_origin(&loaded), "http://127.0.0.1:21118");
        assert_eq!(
            format_server_summary(&loaded),
            "http://127.0.0.1:21118（信令 21116 / 中继 21117）"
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
    fn parse_origin_with_options_respects_https_and_custom_api_port() {
        assert_eq!(
            parse_origin_with_options("rc.example.com", Some(28443), Some(true)).unwrap(),
            ServerOrigin {
                host: "rc.example.com".to_string(),
                api_port: 28443,
                use_https: true,
            }
        );
        assert_eq!(
            parse_origin_with_options("127.0.0.1", Some(21188), Some(false)).unwrap(),
            ServerOrigin {
                host: "127.0.0.1".to_string(),
                api_port: 21188,
                use_https: false,
            }
        );
        assert!(parse_origin_with_options("rc.example.com", Some(21118), Some(false)).is_err());
        assert!(parse_origin_with_options("rc.example.com", Some(0), Some(true)).is_err());
    }
}
