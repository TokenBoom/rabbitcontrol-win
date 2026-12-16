//! 虚拟显示器官方已签名驱动（Parsec VDD v0.45，微软 WHQL 签名）探测、甜点模式预设、安全安装与干净卸载。
//!
//! 版权与安全边界：
//! - 本仓库不夹带任何第三方驱动二进制；
//! - 官方驱动安装包严格限定精确官方 HTTPS URL + 写死 SHA-256 + `WinVerifyTrust` Authenticode 离线校验；
//! - 所有安装/卸载仅在被控端本地设置页显式弹出确认对话框并由用户点击确认后触发，绝不静默安装。

#![allow(unsafe_code)] // Win32 Registry / SetupAPI / ShellExecuteExW FFI 边界

use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiCallClassInstaller, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
    SetupDiGetClassDevsW, SetupDiGetDeviceRegistryPropertyW, DIF_REMOVE, DIGCF_ALLCLASSES,
    HDEVINFO, SPDRP_HARDWAREID, SP_DEVINFO_DATA,
};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW,
    RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_DWORD,
    REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows::Win32::UI::Shell::{
    ShellExecuteExW, ShellExecuteW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};

use crate::parsec_ioctl::{probe_parsec_driver, ParsecProbeResult};
use crate::types::VddDriverState;

/// Parsec 官方微软 WHQL 已签名虚拟显示驱动下载地址（v0.45.0.0，实测 200 OK）。
pub const PARSEC_VDD_OFFICIAL_SETUP_URL: &str =
    "https://builds.parsec.app/vdd/parsec-vdd-0.45.0.0.exe";

/// Parsec VDD v0.45.0.0 官方安装包的固定 SHA-256 摘要（小写 64 位十六进制）。
pub const PARSEC_VDD_045_SHA256: &str =
    "e23332448fdaf5aa017cb308db5ef6855fac526a7ded05d80c039404126d5362";

/// 虚拟显示器驱动安装包体积安全硬上限（16 MiB；官方包实测 ~505 KiB）。
pub const MAX_VDD_INSTALLER_BYTES: u64 = 16 * 1024 * 1024;

/// 扫描 `%SystemRoot%\INF\oem*.inf` 时单文件读取上限（2 MiB，防异常大文件拖慢卸载）。
const MAX_INF_SCAN_BYTES: u64 = 2 * 1024 * 1024;

/// `ERROR_SUCCESS_REBOOT_REQUIRED`（pnputil 卸载驱动但句柄仍被内核占位，需重启生效）。
const EXIT_REBOOT_REQUIRED: u32 = 3010;
/// `ERROR_NO_MORE_ITEMS`（驱动包已不在驱动存储中，幂等视为成功）。
const EXIT_NO_MORE_ITEMS: u32 = 259;

/// 推荐预写入 `HKLM\SOFTWARE\Parsec\vdd\0..=2` 的高刷甜点分辨率（供 2× HiDPI 120Hz 与 2K 120Hz 使用）。
pub const RECOMMENDED_CUSTOM_MODES: &[(u32, u32, u32)] =
    &[(3840, 2160, 120), (2560, 1440, 120), (1920, 1080, 120)];

/// 卸载 Parsec VDD 驱动的执行结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VddUninstallOutcome {
    /// 是否需要重启电脑才能彻底释放旧驱动实例（例如 `pnputil` 返回 `3010`）。
    pub reboot_required: bool,
    /// 可展示给用户的简短说明。
    pub detail: Option<String>,
}

fn encode_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = HANDLE::default();
        }
    }
}

struct OwnedRegKey(HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
            self.0 = HKEY::default();
        }
    }
}

struct DevInfoGuard(HDEVINFO);

impl Drop for DevInfoGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = SetupDiDestroyDeviceInfoList(self.0);
            }
        }
    }
}

/// 校验驱动下载地址是否严格匹配固定官方 HTTPS 下载链接。
#[must_use]
pub fn is_trusted_vdd_download_url(url: &str) -> bool {
    url.trim() == PARSEC_VDD_OFFICIAL_SETUP_URL
}

/// 探测本机 Parsec VDD 驱动状态（直接探测本机设备接口）。
pub fn probe_local_driver() -> ParsecProbeResult {
    probe_parsec_driver()
}

/// 向 `HKLM\SOFTWARE\Parsec\vdd\0..N` 预置高刷甜点自定义分辨率（需要管理员/SYSTEM 权限）。
///
/// 建议在执行官方安装程序 `/S` **之前**调用，确保 `mm.dll` 首次启动适配器时即可加载 120Hz 模式列表。
pub fn ensure_recommended_custom_modes_in_registry() -> Result<usize, String> {
    let mut written = 0usize;
    for (idx, &(width, height, hz)) in RECOMMENDED_CUSTOM_MODES.iter().enumerate() {
        let subkey = format!("SOFTWARE\\Parsec\\vdd\\{idx}");
        let subkey_w = encode_wide(&subkey);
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
        let key_guard = OwnedRegKey(hkey);
        let set_dword = |name: &str, val: u32| -> bool {
            let name_w = encode_wide(name);
            let bytes = val.to_le_bytes();
            unsafe {
                RegSetValueExW(
                    key_guard.0,
                    PCWSTR(name_w.as_ptr()),
                    0,
                    REG_DWORD,
                    Some(&bytes),
                )
                .is_ok()
            }
        };
        if set_dword("width", width) && set_dword("height", height) && set_dword("hz", hz) {
            written += 1;
        }
    }
    Ok(written)
}

/// 清理我们预置的 `HKLM\SOFTWARE\Parsec\vdd` 注册表子树（卸载驱动后调用，键不存在视为幂等成功）。
pub fn clear_custom_modes_registry() {
    let subkey_w = encode_wide(r"SOFTWARE\Parsec\vdd");
    let status = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(subkey_w.as_ptr())) };
    if status.is_err() && status != ERROR_FILE_NOT_FOUND {
        tracing::debug!("[rc-vdd-win] 清理 HKLM\\SOFTWARE\\Parsec\\vdd 未完全成功：{status:?}");
    }
}

/// 通过系统默认浏览器打开 Parsec 官方 WHQL 签名虚拟显示驱动下载链接（离线/手动兜底）。
pub fn open_official_driver_download_page() -> Result<(), String> {
    if !is_trusted_vdd_download_url(PARSEC_VDD_OFFICIAL_SETUP_URL) {
        return Err("驱动下载地址未通过安全校验".to_string());
    }
    let verb = encode_wide("open");
    let url = encode_wide(PARSEC_VDD_OFFICIAL_SETUP_URL);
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

/// 解码 Windows `.inf` 文件原始字节：原生支持 UTF-16LE（带 BOM 或无 BOM 零插值）、UTF-16BE（带 BOM）与 UTF-8。
///
/// 绝大多数系统/驱动 INF（含 `oem*.inf`）均为 UTF-16LE，直接按 UTF-8 解析会匹配失败。
#[must_use]
pub fn decode_inf_bytes_lossy(raw: &[u8]) -> String {
    if raw.len() >= 2 && raw[0] == 0xFF && raw[1] == 0xFE {
        let units: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if raw.len() >= 2 && raw[0] == 0xFE && raw[1] == 0xFF {
        let units: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_be_bytes(c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if raw.len() >= 4 && raw.len().is_multiple_of(2) {
        let sample_len = raw.len().min(512) & !1;
        let pair_count = sample_len / 2;
        let zero_odd = raw[..sample_len]
            .as_chunks::<2>()
            .0
            .iter()
            .filter(|c| c[1] == 0)
            .count();
        let nonzero_even = raw[..sample_len]
            .as_chunks::<2>()
            .0
            .iter()
            .filter(|c| c[0] != 0)
            .count();
        if nonzero_even > 0 && zero_odd * 5 >= pair_count * 3 {
            let units: Vec<u16> = raw
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_le_bytes(c))
                .collect();
            return String::from_utf16_lossy(&units);
        }
    }
    String::from_utf8_lossy(raw).into_owned()
}

/// 严格判断 `.inf` 文本是否属于 Parsec Virtual Display Driver（双条件 AND，完全不依赖操作系统语言）。
#[must_use]
pub fn is_parsec_vdd_inf_content(text: &str) -> bool {
    let mut has_display_class = false;
    for raw_line in text.lines() {
        let line = raw_line.split(';').next().unwrap_or("").trim();
        if let Some((k, v)) = line.split_once('=') {
            if k.trim().eq_ignore_ascii_case("class") && v.trim().eq_ignore_ascii_case("display") {
                has_display_class = true;
                break;
            }
        }
    }
    if !has_display_class {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    lower.contains(r"root\parsec\vda")
        || lower.contains("parsec virtual display")
        || lower.contains("00b41627-04c4-429e-a26e-0265cf50c8fa")
}

fn normalize_win_path_for_prefix(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

/// 严格解析 `HKLM\...\Uninstall` 键值中的裸 `.exe` 卸载器路径。
///
/// 安全约束：
/// - 禁止控制字符与任何 shell 元字符（`& | ; < > ^ %`）；
/// - 仅接受被双引号包裹的裸路径（可选后缀仅允许 `/S`）或无引号的裸 `.exe` 路径；
/// - 必须为绝对路径、无 `..` 跳转、扩展名为 `.exe`，且严格位于 `allowed_roots`（如 `%ProgramFiles%`）之下。
#[must_use]
pub fn parse_uninstall_exe_strict(raw: &str, allowed_roots: &[&Path]) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_control)
        || trimmed
            .chars()
            .any(|c| matches!(c, '&' | '|' | ';' | '<' | '>' | '^' | '%'))
    {
        return None;
    }

    let exe_part = if let Some(rest) = trimmed.strip_prefix('"') {
        let close_idx = rest.find('"')?;
        let inside = rest[..close_idx].trim();
        let after = rest[close_idx + 1..].trim();
        if inside.is_empty() || inside.contains('"') {
            return None;
        }
        if !after.is_empty() && !after.eq_ignore_ascii_case("/s") {
            return None;
        }
        inside
    } else {
        if trimmed.contains('"') {
            return None;
        }
        trimmed
    };

    let path = PathBuf::from(exe_part);
    // 兼容在非 Windows 主机跑单测时 `C:\...` 路径不被 Unix `is_absolute()` 识别的问题
    let is_win_abs = exe_part.len() >= 3
        && exe_part.as_bytes()[0].is_ascii_alphabetic()
        && exe_part.as_bytes()[1] == b':'
        && matches!(exe_part.as_bytes()[2], b'\\' | b'/');
    if !path.is_absolute() && !is_win_abs {
        return None;
    }
    if path.components().any(|c| matches!(c, Component::ParentDir))
        || exe_part.contains(r"\..\")
        || exe_part.ends_with(r"\..")
    {
        return None;
    }
    if !exe_part.to_ascii_lowercase().ends_with(".exe") {
        return None;
    }

    let norm_path = normalize_win_path_for_prefix(&path);
    let under_allowed = allowed_roots.iter().any(|root| {
        let norm_root = normalize_win_path_for_prefix(root);
        !norm_root.is_empty()
            && norm_path.starts_with(&norm_root)
            && norm_path.as_bytes().get(norm_root.len()) == Some(&b'\\')
    });
    if !under_allowed {
        return None;
    }
    Some(path)
}

fn read_reg_sz(hkey: HKEY, value_name: &str) -> Option<String> {
    let name_w = encode_wide(value_name);
    let mut reg_type = REG_VALUE_TYPE(0);
    let mut bytes_len = 0u32;
    let probe = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut reg_type),
            None,
            Some(&mut bytes_len),
        )
    };
    if probe.is_err() || reg_type != REG_SZ || !(2..=8192).contains(&bytes_len) {
        return None;
    }
    let mut buf = vec![0u16; (bytes_len as usize).div_ceil(2)];
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(buf.as_mut_ptr().cast::<u8>()),
            Some(&mut bytes_len),
        )
    };
    if status.is_err() {
        return None;
    }
    Some(rc_win32core::wide_to_string(&buf))
}

/// 仅从 `HKLM`（64 位与 WOW6432Node，**绝不读取 `HKCU`**）查找 Parsec VDD 官方卸载器路径。
pub fn find_parsec_hklm_uninstall_exe() -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(val) = std::env::var_os(env_key) {
            let p = PathBuf::from(val);
            if !p.as_os_str().is_empty() {
                roots.push(p);
            }
        }
    }
    let root_refs: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
    if root_refs.is_empty() {
        return None;
    }

    for base_subkey in [
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
    ] {
        let base_w = encode_wide(base_subkey);
        let mut base_key = HKEY::default();
        if unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(base_w.as_ptr()),
                0,
                KEY_READ,
                &mut base_key,
            )
        }
        .is_err()
        {
            continue;
        }
        let base_guard = OwnedRegKey(base_key);

        let mut idx = 0u32;
        let mut name_buf = [0u16; 256];
        loop {
            let mut name_len = name_buf.len() as u32;
            let enum_res = unsafe {
                RegEnumKeyExW(
                    base_guard.0,
                    idx,
                    PWSTR(name_buf.as_mut_ptr()),
                    &mut name_len,
                    None,
                    PWSTR::null(),
                    None,
                    None,
                )
            };
            if enum_res == ERROR_NO_MORE_ITEMS || enum_res.is_err() {
                break;
            }
            idx = idx.saturating_add(1);

            let sub_name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
            let sub_w = encode_wide(&sub_name);
            let mut sub_key = HKEY::default();
            if unsafe {
                RegOpenKeyExW(
                    base_guard.0,
                    PCWSTR(sub_w.as_ptr()),
                    0,
                    KEY_READ,
                    &mut sub_key,
                )
            }
            .is_err()
            {
                continue;
            }
            let sub_guard = OwnedRegKey(sub_key);

            let display_name = read_reg_sz(sub_guard.0, "DisplayName").unwrap_or_default();
            if !display_name
                .to_ascii_lowercase()
                .contains("parsec virtual display")
            {
                continue;
            }
            if let Some(publisher) = read_reg_sz(sub_guard.0, "Publisher") {
                if !publisher.trim().is_empty()
                    && !publisher.to_ascii_lowercase().contains("parsec")
                {
                    continue;
                }
            }

            for val_name in ["QuietUninstallString", "UninstallString"] {
                if let Some(raw_cmd) = read_reg_sz(sub_guard.0, val_name) {
                    if let Some(exe) = parse_uninstall_exe_strict(&raw_cmd, &root_refs) {
                        if rc_win32core::session_probe::verify_no_reparse_points(&exe).is_ok()
                            && exe.is_file()
                        {
                            return Some(exe);
                        }
                    }
                }
            }
        }
    }
    None
}

/// 通过 Win32 SetupAPI（`DIGCF_ALLCLASSES`，不传 `DIGCF_PRESENT` 以覆盖隐藏/禁用节点）
/// 移除全部 `Root\Parsec\VDA` 虚拟显示设备实例，兼容所有 Win10/11 版本（含 `< 2004`）。
pub fn remove_parsec_vdd_devices_setupapi() -> Result<usize, String> {
    let dev_info = unsafe { SetupDiGetClassDevsW(None, PCWSTR::null(), None, DIGCF_ALLCLASSES) }
        .map_err(|e| format!("SetupDiGetClassDevsW 枚举设备失败：{e}"))?;
    let _guard = DevInfoGuard(dev_info);

    let mut removed = 0usize;
    let mut index = 0u32;
    loop {
        let mut dev_data = SP_DEVINFO_DATA {
            cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        };
        if unsafe { SetupDiEnumDeviceInfo(dev_info, index, &mut dev_data) }.is_err() {
            break;
        }
        index = index.saturating_add(1);

        let mut required_bytes = 0u32;
        let _ = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                dev_info,
                &dev_data,
                SPDRP_HARDWAREID,
                None,
                None,
                Some(&mut required_bytes),
            )
        };
        if !(4..=64 * 1024).contains(&required_bytes) {
            continue;
        }
        let mut buf = vec![0u16; (required_bytes as usize).div_ceil(2)];
        let byte_slice =
            unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), buf.len() * 2) };
        if unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                dev_info,
                &dev_data,
                SPDRP_HARDWAREID,
                None,
                Some(byte_slice),
                None,
            )
        }
        .is_err()
        {
            continue;
        }

        let is_parsec_vda = parse_multi_sz_wide(&buf)
            .into_iter()
            .any(|id| id.eq_ignore_ascii_case(r"root\parsec\vda"));
        if !is_parsec_vda {
            continue;
        }

        if let Err(err) =
            unsafe { SetupDiCallClassInstaller(DIF_REMOVE, dev_info, Some(&dev_data)) }
        {
            tracing::warn!("[rc-vdd-win] SetupAPI 移除 Root\\Parsec\\VDA 节点失败：{err}");
        } else {
            removed += 1;
        }
    }
    Ok(removed)
}

/// 解析 Windows `REG_MULTI_SZ` UTF-16 缓冲（以双 NUL 结束）为字符串列表。
#[must_use]
pub fn parse_multi_sz_wide(units: &[u16]) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < units.len() {
        if units[start] == 0 {
            break;
        }
        let rel_end = units[start..]
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(units.len() - start);
        out.push(String::from_utf16_lossy(&units[start..start + rel_end]));
        start += rel_end + 1;
    }
    out
}

/// 严格校验 `%SystemRoot%\INF` 中的文件名是否形如 `oem<纯数字>.inf`。
#[must_use]
pub fn is_valid_oem_inf_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("oem") else {
        return false;
    };
    let Some(digits) = rest.strip_suffix(".inf") else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// 扫描 `%SystemRoot%\INF\oem*.inf` 定位所有属于 Parsec VDD 的驱动包文件名（100% 跨语言）。
pub fn find_parsec_oem_inf_names() -> Vec<String> {
    let Some(sys_root) = std::env::var_os("SystemRoot") else {
        return Vec::new();
    };
    let inf_dir = PathBuf::from(sys_root).join("INF");
    let Ok(entries) = fs::read_dir(&inf_dir) else {
        return Vec::new();
    };
    let mut matches = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !is_valid_oem_inf_filename(name_str) {
            continue;
        }
        let path = entry.path();
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let mut raw = Vec::new();
        if file.take(MAX_INF_SCAN_BYTES).read_to_end(&mut raw).is_err() {
            continue;
        }
        let decoded = decode_inf_bytes_lossy(&raw);
        if is_parsec_vdd_inf_content(&decoded) {
            matches.push(name_str.to_ascii_lowercase());
        }
    }
    matches.sort();
    matches.dedup();
    matches
}

/// 在提权上下文（`rc-daemon` 服务或 `rc-daemon vdd-install`）中同步执行已校验安装包的静默安装。
///
/// 流程：预写 `HKLM` 120Hz 甜点模式 → `CreateProcessW("<staged_exe>" /S)` + Job Object 可中断等待 →
/// 复写甜点模式 → 最多 8 秒（250ms 轮询）等待 `WUDFHost.exe` PnP 设备接口就绪。
pub fn install_parsec_vdd_from_staged_sync(
    staged_exe: &Path,
    deadline: Instant,
    stop_event: Option<HANDLE>,
) -> Result<(), String> {
    if let Err(err) = ensure_recommended_custom_modes_in_registry() {
        tracing::warn!("[rc-vdd-win] 安装前预写 120Hz 自定义模式失败（继续安装）：{err}");
    }

    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining < Duration::from_secs(2) {
        return Err("驱动安装剩余超时预算不足".to_string());
    }
    let exit_code = rc_win32core::wintrust::run_exe_wait_interruptible(
        staged_exe, "/S", remaining, stop_event,
    )?;
    if exit_code != 0 {
        return Err(format!(
            "官方虚拟显示器驱动安装程序执行失败（退出码 {exit_code}）"
        ));
    }

    let _ = ensure_recommended_custom_modes_in_registry();

    // WUDFHost.exe 异步拉起虚拟显示适配器接口通常需要 0.5–3s，最多轮询 8s（受统一 deadline 与 stop_event 约束）
    let poll_until = deadline.min(Instant::now() + Duration::from_secs(8));
    let mut last_probe = probe_local_driver();
    while last_probe.state != VddDriverState::Ready {
        if Instant::now() >= poll_until {
            break;
        }
        if rc_win32core::wintrust::wait_interruptible(Duration::from_millis(250), stop_event) {
            return Err("驱动安装因后台服务停止已中断".to_string());
        }
        last_probe = probe_local_driver();
    }

    if last_probe.state == VddDriverState::Ready {
        Ok(())
    } else {
        Err(format!(
            "安装程序已退出，但虚拟显示器驱动接口尚未就绪（状态：{:?}，{}）",
            last_probe.state,
            last_probe
                .detail
                .unwrap_or_else(|| "请稍后点击刷新或重启电脑重试".to_string())
        ))
    }
}

/// 在提权上下文中彻底卸载 Parsec VDD（兼容所有 Win10/11 版本与所有系统语言）。
///
/// 执行步骤：
/// 1. 若 `HKLM\...\Uninstall` 存在 Parsec VDD 卸载器，通过 `CreateProcessW` 执行 `/S _?=<dir>` 同步卸载；
/// 2. 通过 SetupAPI（`DIGCF_ALLCLASSES` + `DIF_REMOVE`）移除所有 `Root\Parsec\VDA` 节点；
/// 3. 扫描 `%SystemRoot%\INF\oem*.inf`（UTF-16LE + UTF-8）并用 `%SystemRoot%\System32\pnputil.exe /delete-driver oem<N>.inf /uninstall /force` 清理驱动存储；
/// 4. 清理 `HKLM\SOFTWARE\Parsec\vdd` 预置模式并复测驱动状态。
pub fn uninstall_parsec_vdd_elevated_sync(
    deadline: Instant,
    stop_event: Option<HANDLE>,
) -> Result<VddUninstallOutcome, String> {
    let mut reboot_required = false;
    let mut warnings: Vec<String> = Vec::new();

    // 1. 尝试调用官方 HKLM 卸载器（严格校验路径，加 NSIS `_?=` 防止后台 fork 立刻返回）
    if let Some(uninstaller_exe) = find_parsec_hklm_uninstall_exe() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < Duration::from_secs(2) {
            return Err("驱动卸载超时预算已耗尽".to_string());
        }
        let parent_dir = uninstaller_exe
            .parent()
            .map(|p| p.to_string_lossy().into_owned());
        let args = match parent_dir {
            Some(ref dir)
                if !dir.is_empty() && !dir.contains('"') && !dir.chars().any(char::is_control) =>
            {
                format!("/S _?={dir}")
            }
            _ => "/S".to_string(),
        };
        match rc_win32core::wintrust::run_exe_wait_interruptible(
            &uninstaller_exe,
            &args,
            remaining,
            stop_event,
        ) {
            Ok(0) => {
                let _ = fs::remove_file(&uninstaller_exe);
                if let Some(parent) = uninstaller_exe.parent() {
                    let _ = fs::remove_dir(parent);
                }
            }
            Ok(code) => {
                warnings.push(format!("官方卸载程序返回退出码 {code}"));
            }
            Err(err) => {
                if err.contains("停止已中断") {
                    return Err(err);
                }
                warnings.push(err);
            }
        }
    }

    // 2. SetupAPI 移除全部 Root\Parsec\VDA 设备实例（含禁用/非活跃幽灵节点）
    match remove_parsec_vdd_devices_setupapi() {
        Ok(count) => {
            if count > 0 {
                tracing::info!(count, "[rc-vdd-win] SetupAPI 已移除 Parsec VDD 设备节点");
            }
        }
        Err(err) => warnings.push(err),
    }

    // 3. 扫描 %SystemRoot%\INF\oem*.inf 并使用 System32\pnputil.exe 删除驱动包
    let oem_infs = find_parsec_oem_inf_names();
    if !oem_infs.is_empty() {
        let pnputil = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("System32")
            .join("pnputil.exe");
        for inf_name in &oem_infs {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining < Duration::from_secs(2) {
                return Err("卸载驱动包时超出总时间预算".to_string());
            }
            let args = format!("/delete-driver {inf_name} /uninstall /force");
            match rc_win32core::wintrust::run_exe_wait_interruptible(
                &pnputil, &args, remaining, stop_event,
            ) {
                Ok(0) | Ok(EXIT_NO_MORE_ITEMS) => {}
                Ok(EXIT_REBOOT_REQUIRED) => {
                    reboot_required = true;
                }
                Ok(code) => {
                    warnings.push(format!("pnputil 删除 {inf_name} 返回退出码 {code}"));
                }
                Err(err) => {
                    if err.contains("停止已中断") {
                        return Err(err);
                    }
                    warnings.push(err);
                }
            }
        }
    }

    // 4. 清理预置的自定义分辨率注册表项
    clear_custom_modes_registry();

    // 5. 复测本机设备接口是否已消失
    let mut after = probe_local_driver();
    if after.state != VddDriverState::NotInstalled && !reboot_required {
        if rc_win32core::wintrust::wait_interruptible(Duration::from_millis(500), stop_event) {
            return Err("驱动卸载因后台服务停止已中断".to_string());
        }
        after = probe_local_driver();
    }

    if after.state == VddDriverState::NotInstalled {
        Ok(VddUninstallOutcome {
            reboot_required,
            detail: if reboot_required {
                Some("虚拟显示器驱动已卸载，建议重启电脑以完成最终清理".to_string())
            } else {
                None
            },
        })
    } else if reboot_required {
        Ok(VddUninstallOutcome {
            reboot_required: true,
            detail: Some("虚拟显示器驱动已标记卸载，重启电脑后完全生效".to_string()),
        })
    } else {
        let extra = if warnings.is_empty() {
            String::new()
        } else {
            format!("（{}）", warnings.join("；"))
        };
        Err(format!(
            "虚拟显示器驱动仍被系统占用（当前状态：{:?}），请关闭 Parsec 等可能占用该驱动的程序后重试或重启电脑{extra}",
            after.state
        ))
    }
}

/// 便携模式（无后台服务运行）下通过 UAC 提权委托同目录 `rc-daemon.exe` 执行 `vdd-install` / `vdd-uninstall`。
///
/// 使用 `ShellExecuteExW(SEE_MASK_NOCLOSEPROCESS, "runas", ..., SW_HIDE)` 等待真实退出码并无控制台黑窗闪烁；
/// 用户在 UAC 对话框点「否」时精准映射 `ERROR_CANCELLED (1223)` 为中文提示。
pub fn run_elevated_daemon_subcommand(
    subcommand: &str,
    extra_arg: Option<&Path>,
    timeout: Duration,
) -> Result<u32, String> {
    if subcommand.is_empty()
        || !subcommand
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err("无效的守护提权子命令".to_string());
    }
    let cur_exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序路径：{e}"))?;
    let daemon_exe = cur_exe
        .parent()
        .ok_or_else(|| "无法解析当前程序所在目录".to_string())?
        .join("rc-daemon.exe");
    if !daemon_exe.is_file() {
        return Err(
            "未找到同目录的 rc-daemon.exe，无法在便携模式自动执行驱动提权操作（请点击「手动下载」或安装完整版）"
                .to_string(),
        );
    }

    let params = match extra_arg {
        Some(path) => {
            let s = path.to_string_lossy();
            if s.is_empty() || s.contains('"') || s.chars().any(char::is_control) {
                return Err("提权参数路径包含非法字符".to_string());
            }
            format!("{subcommand} \"{s}\"")
        }
        None => subcommand.to_string(),
    };

    let verb_w = encode_wide("runas");
    let file_w = encode_wide(&daemon_exe.to_string_lossy());
    let params_w = encode_wide(&params);

    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: PCWSTR(verb_w.as_ptr()),
        lpFile: PCWSTR(file_w.as_ptr()),
        lpParameters: PCWSTR(params_w.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };

    // SAFETY: `verb_w`、`file_w`、`params_w` 在 `ShellExecuteExW` 同步返回期间均保持存活。
    if let Err(err) = unsafe { ShellExecuteExW(&mut sei) } {
        let last = unsafe { GetLastError() };
        if last == ERROR_CANCELLED || err.code() == ERROR_CANCELLED.to_hresult() {
            return Err("已取消管理员权限授权".to_string());
        }
        return Err(format!("请求管理员权限失败（win32={}）：{err}", last.0));
    }

    if sei.hProcess.is_invalid() {
        return Err("提权子进程未返回有效进程句柄".to_string());
    }
    let proc_guard = OwnedHandle(sei.hProcess);
    let timeout_ms = timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32;
    let wait = unsafe { WaitForSingleObject(proc_guard.0, timeout_ms) };
    if wait == WAIT_OBJECT_0 {
        let mut exit_code = 0u32;
        unsafe { GetExitCodeProcess(proc_guard.0, &mut exit_code) }
            .map_err(|e| format!("读取提权操作退出码失败：{e}"))?;
        Ok(exit_code)
    } else if wait == WAIT_TIMEOUT {
        Err("提权操作等待超时，请在设备管理器确认驱动状态后点击刷新".to_string())
    } else {
        Err(format!("等待提权操作退出失败（wait=0x{:08X}）", wait.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_download_url_pins_exact_official_url() {
        assert!(is_trusted_vdd_download_url(PARSEC_VDD_OFFICIAL_SETUP_URL));
        assert!(is_trusted_vdd_download_url(
            "  https://builds.parsec.app/vdd/parsec-vdd-0.45.0.0.exe  "
        ));
        assert!(!is_trusted_vdd_download_url(
            "https://builds.parsec.app/vdd/parsec-vdd-0.45-setup.exe"
        ));
        assert!(!is_trusted_vdd_download_url(
            "http://builds.parsec.app/vdd/parsec-vdd-0.45.0.0.exe"
        ));
        assert!(!is_trusted_vdd_download_url(
            "https://evil.example/parsec-vdd-0.45.0.0.exe"
        ));
        assert!(!is_trusted_vdd_download_url(
            "https://builds.parsec.app/vdd/../evil.exe"
        ));
    }

    #[test]
    fn decode_inf_handles_utf16le_bom_and_bomless_and_utf8() {
        let sample = "[Version]\r\nClass=Display\r\n%Device% = Root\\Parsec\\VDA\r\n";
        let utf8_out = decode_inf_bytes_lossy(sample.as_bytes());
        assert!(is_parsec_vdd_inf_content(&utf8_out));

        let mut utf16_bom = vec![0xFFu8, 0xFEu8];
        for u in sample.encode_utf16() {
            utf16_bom.extend_from_slice(&u.to_le_bytes());
        }
        assert!(is_parsec_vdd_inf_content(&decode_inf_bytes_lossy(
            &utf16_bom
        )));

        let utf16_nobom = &utf16_bom[2..];
        assert!(is_parsec_vdd_inf_content(&decode_inf_bytes_lossy(
            utf16_nobom
        )));

        let unrelated = "[Version]\r\nClass=Display\r\n%Device% = PCI\\VEN_10DE\r\n";
        assert!(!is_parsec_vdd_inf_content(unrelated));

        let wrong_class = "[Version]\r\nClass=Net\r\n%Device% = Root\\Parsec\\VDA\r\n";
        assert!(!is_parsec_vdd_inf_content(wrong_class));
    }

    #[test]
    fn parse_uninstall_exe_strict_enforces_program_files_and_rejects_injection() {
        let pf = Path::new(r"C:\Program Files");
        let pf86 = Path::new(r"C:\Program Files (x86)");
        let roots = [pf, pf86];

        assert_eq!(
            parse_uninstall_exe_strict(r#""C:\Program Files\Parsec\vdd\uninstall.exe""#, &roots),
            Some(PathBuf::from(r"C:\Program Files\Parsec\vdd\uninstall.exe"))
        );
        assert_eq!(
            parse_uninstall_exe_strict(r#""C:\Program Files\Parsec\vdd\uninstall.exe" /S"#, &roots),
            Some(PathBuf::from(r"C:\Program Files\Parsec\vdd\uninstall.exe"))
        );
        assert_eq!(
            parse_uninstall_exe_strict(r"C:\Program Files (x86)\Parsec\uninstall.exe", &roots),
            Some(PathBuf::from(
                r"C:\Program Files (x86)\Parsec\uninstall.exe"
            ))
        );
        // 拒绝用户可写目录、前缀绕过、命令注入、多余参数与目录遍历
        assert_eq!(
            parse_uninstall_exe_strict(r"C:\Users\Alice\AppData\evil.exe", &roots),
            None
        );
        assert_eq!(
            parse_uninstall_exe_strict(r"C:\Program FilesEvil\uninstall.exe", &roots),
            None
        );
        assert_eq!(
            parse_uninstall_exe_strict(
                r#""C:\Program Files\Parsec\uninstall.exe" & calc.exe"#,
                &roots
            ),
            None
        );
        assert_eq!(
            parse_uninstall_exe_strict(
                r#""C:\Program Files\Parsec\uninstall.exe" /custom"#,
                &roots
            ),
            None
        );
        assert_eq!(
            parse_uninstall_exe_strict(r"C:\Program Files\..\Windows\cmd.exe", &roots),
            None
        );
        assert_eq!(
            parse_uninstall_exe_strict(r"C:\Program Files\Parsec\uninstall.bat", &roots),
            None
        );
    }

    #[test]
    fn parse_multi_sz_and_oem_inf_name_validation() {
        let mut units: Vec<u16> = "Root\\Parsec\\VDA".encode_utf16().collect();
        units.push(0);
        units.extend("Other\\Dev".encode_utf16());
        units.push(0);
        units.push(0);
        assert_eq!(
            parse_multi_sz_wide(&units),
            vec!["Root\\Parsec\\VDA", "Other\\Dev"]
        );

        assert!(is_valid_oem_inf_filename("oem12.inf"));
        assert!(is_valid_oem_inf_filename("OEM0.INF"));
        assert!(!is_valid_oem_inf_filename("oem.inf"));
        assert!(!is_valid_oem_inf_filename("oem12.inf & calc"));
        assert!(!is_valid_oem_inf_filename("display.inf"));
    }
}
