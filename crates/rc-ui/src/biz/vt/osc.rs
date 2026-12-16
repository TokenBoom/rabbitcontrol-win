//! OSC 0/2（窗口标题）与 OSC 7（当前工作目录 `file://...`）解析器。

/// OSC 负载缓冲上限（防失控 OSC 串撑爆内存）。
pub(super) const OSC_CAP: usize = 4096;

/// 解析后的 OSC 元数据更新。
pub(super) enum OscUpdate {
    /// 窗口标题（OSC 0 / 2）。
    Title(String),
    /// 当前工作目录（OSC 7）。
    Cwd(String),
}

/// 解析一条完整 OSC 序列；若该序列在采集阶段超出 [`OSC_CAP`] 则直接丢弃，避免截断污染状态。
pub(super) fn parse_osc(raw: &str, overflowed: bool) -> Option<OscUpdate> {
    if overflowed {
        return None;
    }
    let (code, payload) = raw.split_once(';')?;
    match code {
        "0" | "2" => {
            let clean: String = payload
                .chars()
                .filter(|c| !c.is_control())
                .take(256)
                .collect();
            Some(OscUpdate::Title(clean.trim().to_string()))
        }
        "7" => parse_osc7_cwd(payload).map(OscUpdate::Cwd),
        _ => None,
    }
}

/// 解析 OSC 7 负载（`file://hostname/path%20name`），返回去控制字符后的解码路径。
fn parse_osc7_cwd(payload: &str) -> Option<String> {
    let trimmed = payload.trim();
    let rest = trimmed
        .strip_prefix("file://")
        .or_else(|| trimmed.strip_prefix("FILE://"))?;
    let slash = rest.find('/')?;
    let raw_path = &rest[slash..];
    let bytes = percent_decode_bytes(raw_path.as_bytes());
    let decoded = String::from_utf8_lossy(&bytes);
    let clean: String = decoded
        .chars()
        .filter(|c| !c.is_control())
        .take(512)
        .collect();
    let clean = clean.trim();
    (!clean.is_empty()).then(|| clean.to_string())
}

fn percent_decode_bytes(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%' && i + 2 < input.len() {
            if let (Some(hi), Some(lo)) = (hex_val(input[i + 1]), hex_val(input[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
