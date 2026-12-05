//! 导出日志（设置页「日志 → 导出日志」）：把 `logs\` 下的全部日志和一份系统信息打成一个
//! zip，用户选地方保存，方便连同问题反馈一起发出来。
//!
//! zip 用「只打包、不压缩」的写法（日志本身有大小上限，不值得为此引入压缩库）；文件名走
//! UTF-8（系统信息那份是中文名），常见的解压工具都认。系统信息里只有版本、硬件、日志与
//! 代理设置这类排查要用的概况——不含账号、令牌、代理密码。

use std::path::Path;

use crate::app_log::logs_dir;
use crate::local_prefs::{retention_label, LocalPrefs};

/// 系统信息在 zip 里的名字（和日志放在同一个 `logs/` 目录下）。
const INFO_NAME: &str = "logs/系统信息.txt";

/// 导出到 `dest`（调用方已经问过保存位置）。返回打进去的文件名列表，用来提示用户。
pub fn export_to(dest: &Path) -> Result<Vec<String>, String> {
    let entries = collect_entries()?;
    if entries.len() <= 1 {
        return Err("日志目录里还没有日志".to_string());
    }
    let bytes = build_zip(&entries);
    // 先写临时文件再改名：不会留下一个写了一半的 zip
    let tmp = dest.with_extension("zip.tmp");
    std::fs::write(&tmp, &bytes).map_err(|err| format!("写入导出文件失败：{err}"))?;
    std::fs::rename(&tmp, dest).map_err(|err| format!("保存导出文件失败：{err}"))?;
    Ok(entries.iter().map(|(name, _)| name.clone()).collect())
}

/// 要打包的内容：`logs\` 下所有 `.log` 文件（按名字排序）加一份系统信息。读不了的文件跳过。
fn collect_entries() -> Result<Vec<(String, Vec<u8>)>, String> {
    let dir = logs_dir();
    let mut paths: Vec<(String, std::path::PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(&dir)
        .map_err(|err| format!("打不开日志目录（{}）：{err}", dir.display()))?
        .flatten()
    {
        let is_file = entry.file_type().map(|t| t.is_file()).unwrap_or(false);
        let name = entry.file_name();
        let Some(name) = name.to_str().map(str::to_string) else {
            continue;
        };
        if is_file && (name.ends_with(".log") || name.ends_with(".log.1")) {
            paths.push((name, entry.path()));
        }
    }
    paths.sort_by(|a, b| a.0.cmp(&b.0));
    let mut entries = Vec::new();
    for (name, path) in paths {
        match std::fs::read(&path) {
            Ok(bytes) => entries.push((format!("logs/{name}"), bytes)),
            // 正被别的程序独占之类：跳过这一个，其余照常
            Err(_) => continue,
        }
    }
    entries.push((INFO_NAME.to_string(), system_info().into_bytes()));
    Ok(entries)
}

/// 排查用的概况。
fn system_info() -> String {
    use rc_client_core::proxy::ProxyMode;
    let (year, month, day, hour, minute, second, _) = rc_win32core::sysinfo::local_time();
    let core = rc_client_core::version::core_build_info();
    let prefs = LocalPrefs::load_from(&LocalPrefs::path());
    let proxy = rc_client_core::proxy::active_proxy_config();
    let mode = match proxy.mode {
        ProxyMode::None => "不使用".to_string(),
        ProxyMode::System => "跟随系统".to_string(),
        ProxyMode::Manual => format!(
            "手动（{}://{}）",
            proxy
                .protocol
                .map(|protocol| protocol.as_scheme())
                .unwrap_or("http"),
            rc_client_core::server_config::format_host_port(&proxy.host, proxy.port)
        ),
    };
    format!(
        "RabbitControl 日志导出\n\
         导出时间：{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}\n\
         应用版本：{}（{}构建）\n\
         core：版本 {}，提交 {}，构建时间 {}，会话协议 v{}，打洞协议 v{}，局域网发现 v{}\n\
         操作系统：Windows {}\n\
         CPU：{}\n\
         物理内存：{} MB\n\
         日志设置：{}，级别 {}，保留 {}；帧级对账调试日志：{}\n\
        出站代理：{mode}\n\
        导出进程：pid {}\n\
        说明：日志只记本地事件与错误原因，不含账号、令牌、证书内容。\n",
        env!("CARGO_PKG_VERSION"),
        if cfg!(debug_assertions) {
            "调试"
        } else {
            "发布"
        },
        core.core_version,
        core.git_commit,
        core.build_timestamp,
        core.session_protocol_version,
        core.punch_version,
        core.beacon_version,
        rc_win32core::sysinfo::os_version().unwrap_or_else(|| "未知".to_string()),
        rc_win32core::sysinfo::cpu_model().unwrap_or_else(|| "未知".to_string()),
        rc_win32core::sysinfo::total_memory_mb().unwrap_or(0),
        if prefs.log_enabled {
            "开启"
        } else {
            "关闭"
        },
        prefs.log_level.label(),
        retention_label(prefs.log_retention_days),
        if rc_client_core::debug_log::is_debug_log_enabled() {
            "开启"
        } else {
            "关闭"
        },
        std::process::id(),
    )
}

// ===== 只打包不压缩的 zip =====

/// 把 `entries`（zip 内路径 → 内容）写成一段 zip 字节。路径必须是相对路径、用 `/` 分隔。
pub(crate) fn build_zip(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let (year, month, day, hour, minute, second, _) = rc_win32core::sysinfo::local_time();
    let dos_date = u16::try_from(((year - 1980) << 9) | (month << 5) | day).unwrap_or(0);
    let dos_time = u16::try_from((hour << 11) | (minute << 5) | (second / 2)).unwrap_or(0);
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let name = name.replace('\\', "/");
        let name_bytes = name.as_bytes();
        let crc = crc32(data);
        let size = u32::try_from(data.len()).unwrap_or(u32::MAX);
        let offset = u32::try_from(out.len()).unwrap_or(u32::MAX);
        let flags: u16 = 0x0800; // 文件名是 UTF-8
                                 // 本地文件头
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // 不压缩
        out.extend_from_slice(&dos_time.to_le_bytes());
        out.extend_from_slice(&dos_date.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(
            &u16::try_from(name_bytes.len())
                .unwrap_or(u16::MAX)
                .to_le_bytes(),
        );
        out.extend_from_slice(&0u16.to_le_bytes()); // 没有扩展字段
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);
        // 中央目录项
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&flags.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&dos_time.to_le_bytes());
        central.extend_from_slice(&dos_date.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(
            &u16::try_from(name_bytes.len())
                .unwrap_or(u16::MAX)
                .to_le_bytes(),
        );
        central.extend_from_slice(&0u16.to_le_bytes()); // 没有扩展字段
        central.extend_from_slice(&0u16.to_le_bytes()); // 没有注释
        central.extend_from_slice(&0u16.to_le_bytes()); // 起始磁盘号
        central.extend_from_slice(&0u16.to_le_bytes()); // 内部属性
        central.extend_from_slice(&0u32.to_le_bytes()); // 外部属性
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let central_offset = u32::try_from(out.len()).unwrap_or(u32::MAX);
    let central_size = u32::try_from(central.len()).unwrap_or(u32::MAX);
    let count = u16::try_from(entries.len()).unwrap_or(u16::MAX);
    out.extend_from_slice(&central);
    // 中央目录结束记录
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&central_size.to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // 没有注释
    out
}

/// 标准 CRC-32（IEEE 802.3，zip 用的那个）。
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn le_u16(bytes: &[u8], at: usize) -> u16 {
        u16::from_le_bytes([bytes[at], bytes[at + 1]])
    }

    fn le_u32(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    }

    #[test]
    fn crc32_matches_the_reference_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn zip_layout_is_self_consistent() {
        let entries = vec![
            ("logs/gui.log".to_string(), b"hello\n".to_vec()),
            (
                "logs/系统信息.txt".to_string(),
                "版本 0.1.0\n".as_bytes().to_vec(),
            ),
        ];
        let zip = build_zip(&entries);
        // 末尾是中央目录结束记录：两个条目，指回中央目录
        let eocd = zip.len() - 22;
        assert_eq!(le_u32(&zip, eocd), 0x0605_4b50);
        assert_eq!(le_u16(&zip, eocd + 10), 2);
        assert_eq!(le_u16(&zip, eocd + 8), 2);
        let central_size = le_u32(&zip, eocd + 12) as usize;
        let central_offset = le_u32(&zip, eocd + 16) as usize;
        assert_eq!(central_offset + central_size, eocd);
        // 顺着中央目录走一遍：每个条目的本地头偏移、名字、内容、CRC 都对得上
        let mut cursor = central_offset;
        for (name, data) in &entries {
            assert_eq!(le_u32(&zip, cursor), 0x0201_4b50);
            let crc = le_u32(&zip, cursor + 16);
            let size = le_u32(&zip, cursor + 24) as usize;
            let name_len = le_u16(&zip, cursor + 28) as usize;
            let local = le_u32(&zip, cursor + 42) as usize;
            assert_eq!(&zip[cursor + 46..cursor + 46 + name_len], name.as_bytes());
            assert_eq!(le_u32(&zip, local), 0x0403_4b50);
            // 本地文件头：签名 4、版本 2、标志 2、压缩方式 2、时间 2、日期 2、CRC 4 …
            assert_eq!(le_u16(&zip, local + 6) & 0x0800, 0x0800, "文件名按 UTF-8");
            assert_eq!(le_u16(&zip, local + 8), 0, "不压缩");
            assert_eq!(le_u32(&zip, local + 14), crc);
            let local_name_len = le_u16(&zip, local + 26) as usize;
            let content_at = local + 30 + local_name_len;
            assert_eq!(&zip[content_at..content_at + size], data.as_slice());
            assert_eq!(crc, crc32(data));
            cursor += 46 + name_len;
        }
        assert_eq!(cursor, eocd);
    }

    /// 手动验证用：把一个样例 zip 写到 `%TEMP%\rc-log-export-sample.zip`，拿真正的解压工具
    /// 验一遍（`python -m zipfile -t`，或资源管理器直接打开）。
    /// `cargo test -p rc-appcore write_sample_zip -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn write_sample_zip_for_manual_check() {
        let entries = vec![
            (
                "logs/gui.log".to_string(),
                "2026-11-29 10:00:00.000  INFO 第一行\n".as_bytes().to_vec(),
            ),
            (
                "logs/gui-20261128-235959.log".to_string(),
                b"older\n".to_vec(),
            ),
            (INFO_NAME.to_string(), system_info().into_bytes()),
        ];
        let path = std::env::temp_dir().join("rc-log-export-sample.zip");
        std::fs::write(&path, build_zip(&entries)).unwrap();
        println!("sample zip: {}", path.display());
    }
}
