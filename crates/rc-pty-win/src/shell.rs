//! Windows ConPTY Shell 受信路径解析、初始工作目录解析与 `CREATE_UNICODE_ENVIRONMENT` 构造。
//!
//! 本模块保持 100% 零 `unsafe`：
//! - 绝不通过不可信的当前目录或 `PATH` 查找可执行文件（防 CWD / PATH 劫持）；
//! - 初始工作目录严格按 Windows 原生优先级（`USERPROFILE` → `HOMEDRIVE+HOMEPATH` → `HOME` → `cwd` → `SystemDrive\`）解析，
//!   避免受管 `rc-host-agent` 继承 `rc-daemon` 的 `C:\Windows\System32`；
//! - Unicode 环境块严格执行大小写不敏感去重、大小写不敏感排序、非法项过滤与双 NUL 终结。

#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use crate::conpty_api::system32_dir;

/// 解析后的 Shell 启动规格。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShellSpec {
    pub(crate) exe_path: PathBuf,
    pub(crate) title: String,
    pub(crate) args: &'static str,
}

impl ShellSpec {
    /// 构造供 `CreateProcessW` 使用的可变 NUL 结尾 UTF-16 命令行。
    pub(crate) fn build_command_line_wide(&self) -> Vec<u16> {
        let exe_str = self.exe_path.to_string_lossy();
        let cmd = if self.args.is_empty() {
            format!("\"{exe_str}\"")
        } else {
            format!("\"{exe_str}\" {}", self.args)
        };
        encode_wide(&cmd)
    }
}

/// 解析受信的 Windows 交互式 Shell 绝对路径（`pwsh.exe` → `powershell.exe` → `cmd.exe`）。
pub(crate) fn resolve_shell() -> Result<ShellSpec, String> {
    if let Some(pf) = std::env::var_os("ProgramFiles").filter(|v| !v.is_empty()) {
        let pwsh = PathBuf::from(pf)
            .join("PowerShell")
            .join("7")
            .join("pwsh.exe");
        if is_safe_existing_file(&pwsh) {
            return Ok(ShellSpec {
                exe_path: pwsh,
                title: "pwsh.exe".to_string(),
                args: "-NoLogo",
            });
        }
    }

    let sys32 = system32_dir().unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32"));
    let powershell = sys32
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    if is_safe_existing_file(&powershell) {
        return Ok(ShellSpec {
            exe_path: powershell,
            title: "powershell.exe".to_string(),
            args: "-NoLogo",
        });
    }

    let cmd = sys32.join("cmd.exe");
    if is_safe_existing_file(&cmd) {
        return Ok(ShellSpec {
            exe_path: cmd,
            title: "cmd.exe".to_string(),
            args: "",
        });
    }

    Err("未找到可用的 Windows 终端 Shell（pwsh.exe / powershell.exe / cmd.exe）".to_string())
}

/// 校验路径为绝对路径、不含 `..` 父目录遍历组件且实际存在为普通文件。
pub(crate) fn is_safe_existing_file(path: &Path) -> bool {
    is_safe_absolute_path(path) && std::fs::metadata(path).is_ok_and(|m| m.is_file())
}

pub(crate) fn is_safe_absolute_path(path: &Path) -> bool {
    path.is_absolute() && !path.components().any(|c| matches!(c, Component::ParentDir))
}

/// 按 Windows 原生优先级解析初始工作目录，避免服务拉起进程落入 `C:\Windows\System32`。
pub(crate) fn resolve_initial_cwd() -> PathBuf {
    resolve_initial_cwd_from(
        std::env::var_os("USERPROFILE"),
        std::env::var_os("HOMEDRIVE"),
        std::env::var_os("HOMEPATH"),
        std::env::var_os("HOME"),
        std::env::current_dir().ok(),
        std::env::var_os("SystemDrive"),
        |p| p.is_dir(),
    )
}

pub(crate) fn resolve_initial_cwd_from<F>(
    user_profile: Option<OsString>,
    home_drive: Option<OsString>,
    home_path: Option<OsString>,
    home: Option<OsString>,
    current_dir: Option<PathBuf>,
    system_drive: Option<OsString>,
    is_dir: F,
) -> PathBuf
where
    F: Fn(&Path) -> bool,
{
    if let Some(p) = user_profile.filter(|v| !v.is_empty()).map(PathBuf::from) {
        if is_dir(&p) {
            return p;
        }
    }
    if let (Some(drive), Some(path)) = (
        home_drive.filter(|v| !v.is_empty()),
        home_path.filter(|v| !v.is_empty()),
    ) {
        let mut combined = drive;
        combined.push(path);
        let p = PathBuf::from(combined);
        if is_dir(&p) {
            return p;
        }
    }
    if let Some(p) = home.filter(|v| !v.is_empty()).map(PathBuf::from) {
        if is_dir(&p) {
            return p;
        }
    }
    if let Some(p) = current_dir {
        if is_dir(&p) {
            return p;
        }
    }
    system_drive
        .and_then(|v| v.into_string().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.ends_with('\\') {
                PathBuf::from(s)
            } else {
                PathBuf::from(format!("{s}\\"))
            }
        })
        .unwrap_or_else(|| PathBuf::from(r"C:\"))
}

/// 构造满足 Win32 `CREATE_UNICODE_ENVIRONMENT` 规范的环境块（大小写不敏感去重与排序、双 NUL 终结）。
pub(crate) fn build_unicode_env_block() -> Vec<u16> {
    build_unicode_env_block_from(std::env::vars_os())
}

pub(crate) fn build_unicode_env_block_from<I>(vars: I) -> Vec<u16>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    // Windows 要求环境块按键名大小写不敏感排序并去重；以大写键作为规范排序键。
    let mut entries: BTreeMap<String, (Vec<u16>, Vec<u16>)> = BTreeMap::new();
    for (k, v) in vars {
        let k_wide: Vec<u16> = k.encode_wide().collect();
        let v_wide: Vec<u16> = v.encode_wide().collect();
        if k_wide.is_empty()
            || k_wide.contains(&0)
            || k_wide.contains(&(b'=' as u16))
            || v_wide.contains(&0)
        {
            continue;
        }
        let norm_key = k.to_string_lossy().to_uppercase();
        entries.insert(norm_key, (k_wide, v_wide));
    }

    for (key, val) in [("TERM", "xterm-256color"), ("COLORTERM", "truecolor")] {
        let k_wide: Vec<u16> = key.encode_utf16().collect();
        let v_wide: Vec<u16> = val.encode_utf16().collect();
        entries.insert(key.to_string(), (k_wide, v_wide));
    }

    if entries.is_empty() {
        return vec![0u16, 0u16];
    }

    let mut block = Vec::with_capacity(entries.len() * 32 + 2);
    for (k_wide, v_wide) in entries.into_values() {
        block.extend_from_slice(&k_wide);
        block.push(b'=' as u16);
        block.extend_from_slice(&v_wide);
        block.push(0u16);
    }
    block.push(0u16);
    block
}

/// 将 Rust 字符串编码为 NUL 结尾 UTF-16 宽字符缓冲。
pub(crate) fn encode_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0u16)).collect()
}

/// 将路径编码为 NUL 结尾 UTF-16 宽字符缓冲（保真非 UTF-8 代理路径）。
pub(crate) fn encode_path_wide(p: &Path) -> Vec<u16> {
    p.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0u16))
        .collect()
}

#[cfg(test)]
#[path = "shell_tests.rs"]
mod tests;
