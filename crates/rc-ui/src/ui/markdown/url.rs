//! 外链安全白名单校验（严格仅放行规范化的 `https://` URL，防御 `ShellExecuteW` 协议/参数/欺骗字符注入）。

use std::net::{Ipv4Addr, Ipv6Addr};

/// 安全超链接最大字节长度（对齐 Win32 `INTERNET_MAX_URL_LENGTH`）。
const MAX_URL_BYTES: usize = 2048;

/// 严格校验外链地址：仅允许规范化的安全 `https://` URL。
pub(crate) fn is_safe_https_url(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if s.len() >= 2 && s.starts_with('<') && s.ends_with('>') {
        s = s[1..s.len() - 1].trim();
    }
    if s.is_empty() || s.len() > MAX_URL_BYTES {
        return None;
    }
    if s.chars().any(is_disallowed_url_char) {
        return None;
    }
    if s.len() < 8 || !s.is_char_boundary(8) || !s[..8].eq_ignore_ascii_case("https://") {
        return None;
    }
    let rest = &s[8..];
    let (authority, tail) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if !is_valid_authority(authority) || !is_valid_percent_encoding(tail) {
        return None;
    }
    Some(format!("https://{authority}{tail}"))
}

fn is_disallowed_url_char(ch: char) -> bool {
    ch.is_control()
        || ch.is_whitespace()
        || matches!(
            ch,
            '"' | '\''
                | '<'
                | '>'
                | '\\'
                | '`'
                | '{'
                | '}'
                | '|'
                | '^'
                | '\u{00AD}'
                | '\u{061C}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{FEFF}'
                | '\u{E0000}'..='\u{E007F}'
        )
}

fn is_valid_percent_encoding(tail: &str) -> bool {
    let bytes = tail.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return false;
            }
            let Some(hi) = hex_nibble(bytes[i + 1]) else {
                return false;
            };
            let Some(lo) = hex_nibble(bytes[i + 2]) else {
                return false;
            };
            let decoded = (hi << 4) | lo;
            // 禁止编码后的 ASCII 控制字符（如 %00、%0D、%0A、%7F），放行合法 %20 与 UTF-8 字节
            if decoded < 0x20 || decoded == 0x7F {
                return false;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    true
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_valid_authority(authority: &str) -> bool {
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close) = after_open.find(']') else {
            return false;
        };
        let ipv6_str = &after_open[..close];
        if ipv6_str.parse::<Ipv6Addr>().is_err() {
            return false;
        }
        let remainder = &after_open[close + 1..];
        if remainder.is_empty() {
            return true;
        }
        return remainder.strip_prefix(':').is_some_and(is_valid_port);
    }

    let (host, port_opt) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if let Some(port) = port_opt {
        if !is_valid_port(port) {
            return false;
        }
    }
    is_valid_hostname(host)
}

fn is_valid_port(port: &str) -> bool {
    !port.is_empty()
        && !port.starts_with('0')
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p >= 1)
}

fn is_valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 || host.starts_with('.') || host.ends_with('.') {
        return false;
    }
    if host.parse::<Ipv4Addr>().is_ok() {
        return true;
    }
    let mut last_label = "";
    for label in host.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return false;
        }
        last_label = label;
    }
    // RFC 1123 / WHATWG：非标准点分十进制 IPv4 时，禁止末级 TLD 全为数字（拦 999.999.999.999 / 0177.0.0.1 / 2130706433）
    !last_label.bytes().all(|b| b.is_ascii_digit())
}
