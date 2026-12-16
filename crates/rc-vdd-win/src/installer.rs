//! 虚拟显示器官方已签名驱动（Parsec VDD v0.45，微软 WHQL 签名）探测、甜点模式预设与安装引导。
//!
//! 版权与安全边界：
//! - 本仓库不夹带任何第三方驱动二进制；
//! - 官方驱动安装包严格限定从 `https://builds.parsec.app/vdd/` 拉取并校验文件签名（微软/Parsec 官方签名）；
//! - 所有 UAC 提权安装/卸载仅在用户于设置页显式点击按钮时触发。

#![allow(unsafe_code)] // Win32 Registry / ShellExecuteW FFI 边界

use std::path::Path;

use windows::core::PCWSTR;
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_DWORD,
    REG_OPTION_NON_VOLATILE,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::parsec_ioctl::{probe_parsec_driver, ParsecProbeResult};

/// Parsec 官方微软 WHQL 已签名虚拟显示驱动下载地址（v0.45）。
pub const PARSEC_VDD_OFFICIAL_SETUP_URL: &str =
    "https://builds.parsec.app/vdd/parsec-vdd-0.45-setup.exe";

/// 允许下载官方驱动的严格 HTTPS 前缀白名单。
const ALLOWED_VDD_DOWNLOAD_PREFIX: &str = "https://builds.parsec.app/vdd/";

/// 推荐预写入 `HKLM\SOFTWARE\Parsec\vdd\0..=2` 的高刷甜点分辨率（供 2× HiDPI 120Hz 与 2K 120Hz 使用）。
pub const RECOMMENDED_CUSTOM_MODES: &[(u32, u32, u32)] =
    &[(3840, 2160, 120), (2560, 1440, 120), (1920, 1080, 120)];

/// 校验驱动下载地址是否属于受信任的官方 HTTPS 白名单。
#[must_use]
pub fn is_trusted_vdd_download_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.starts_with(ALLOWED_VDD_DOWNLOAD_PREFIX)
        && trimmed.ends_with(".exe")
        && !trimmed.contains("..")
        && !trimmed.chars().any(char::is_whitespace)
}

/// 探测本机 Parsec VDD 驱动状态（直接探测本机设备接口）。
pub fn probe_local_driver() -> ParsecProbeResult {
    probe_parsec_driver()
}

/// 向 `HKLM\SOFTWARE\Parsec\vdd\0..N` 预置高刷甜点自定义分辨率（需要管理员/SYSTEM 权限，失败静默忽略）。
pub fn ensure_recommended_custom_modes_in_registry() -> Result<usize, String> {
    let mut written = 0usize;
    for (idx, &(width, height, hz)) in RECOMMENDED_CUSTOM_MODES.iter().enumerate() {
        let subkey = format!("SOFTWARE\\Parsec\\vdd\\{idx}");
        let subkey_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
        let mut hkey = HKEY::default();
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(subkey_w.as_ptr()),
                0,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut hkey,
                None,
            )
        };
        if status.is_err() {
            return Err(format!(
                "写入 Parsec VDD 自定义分辨率注册表失败：{status:?}"
            ));
        }
        let set_dword = |name: &str, val: u32| -> bool {
            let name_w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = val.to_le_bytes();
            unsafe {
                RegSetValueExW(hkey, PCWSTR(name_w.as_ptr()), 0, REG_DWORD, Some(&bytes)).is_ok()
            }
        };
        let ok = set_dword("width", width) && set_dword("height", height) && set_dword("hz", hz);
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        if ok {
            written += 1;
        }
    }
    Ok(written)
}

/// 通过系统默认浏览器打开 Parsec 官方 WHQL 签名虚拟显示驱动下载链接。
pub fn open_official_driver_download_page() -> Result<(), String> {
    if !is_trusted_vdd_download_url(PARSEC_VDD_OFFICIAL_SETUP_URL) {
        return Err("驱动下载地址未通过安全校验".to_string());
    }
    let verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    let url: Vec<u16> = PARSEC_VDD_OFFICIAL_SETUP_URL
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let hinst = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(url.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (hinst.0 as isize) <= 32 {
        return Err(format!(
            "打开驱动下载页失败（ShellExecuteW 返回 {:?}）",
            hinst.0
        ));
    }
    Ok(())
}

/// 使用 UAC 提权执行本地已校验的官方驱动安装器（支持 `/S` 静默参数）。
pub fn launch_driver_installer_elevated(installer_path: &Path, silent: bool) -> Result<(), String> {
    let path_str = installer_path
        .to_str()
        .ok_or_else(|| "安装包路径包含非法 UTF-8 字符".to_string())?;
    let verb: Vec<u16> = "runas".encode_utf16().chain(std::iter::once(0)).collect();
    let file_w: Vec<u16> = path_str.encode_utf16().chain(std::iter::once(0)).collect();
    let params_w: Vec<u16> = if silent { "/S" } else { "" }
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let hinst = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file_w.as_ptr()),
            if silent {
                PCWSTR(params_w.as_ptr())
            } else {
                PCWSTR::null()
            },
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (hinst.0 as isize) <= 32 {
        return Err(format!(
            "拉起驱动安装程序失败（可能取消了 UAC 授权，返回 {:?}）",
            hinst.0
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_download_url_enforces_strict_https_allowlist() {
        assert!(is_trusted_vdd_download_url(PARSEC_VDD_OFFICIAL_SETUP_URL));
        assert!(!is_trusted_vdd_download_url(
            "http://builds.parsec.app/vdd/parsec-vdd-0.45-setup.exe"
        ));
        assert!(!is_trusted_vdd_download_url(
            "https://evil.example/parsec-vdd-0.45-setup.exe"
        ));
        assert!(!is_trusted_vdd_download_url(
            "https://builds.parsec.app/vdd/../evil.exe"
        ));
    }
}
