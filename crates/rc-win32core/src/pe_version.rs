//! Win32 文件重解析点探测、PE 版本资源读取与无控制台分离拉起（FFI 边界模块）。
//!
//! 供 Windows 远程静默更新（`rc-appcore::updater` 与 `rc-daemon`）安全校验安装包：
//! - 拒绝符号链接 / 目录联接（`FILE_ATTRIBUTE_REPARSE_POINT`）防止路径劫持；
//! - 读取 PE `StringFileInfo` / `VS_FIXEDFILEINFO` 版本号用于防降级校验；
//! - 直接经 `CreateProcessW`（零 `cmd.exe`、零控制台闪烁）分离拉起安装程序。

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::path::Path;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Storage::FileSystem::{
    GetFileAttributesW, GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
    FILE_ATTRIBUTE_REPARSE_POINT, INVALID_FILE_ATTRIBUTES, VS_FIXEDFILEINFO,
};
use windows::Win32::System::Threading::{
    CreateProcessW, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, PROCESS_INFORMATION, STARTUPINFOW,
};

fn encode_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 判断给定路径是否为 NTFS 重解析点（符号链接、Junction 等）。
pub fn is_reparse_point(path: &Path) -> Result<bool, String> {
    let wide = encode_wide(&path.to_string_lossy());
    // SAFETY: wide 为以 NUL 结尾的有效 UTF-16 缓冲。
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return Err(format!("读取文件属性失败：{}", path.display()));
    }
    Ok((attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0)
}

/// 读取 PE 可执行文件的版本字符串（优先读取 `ProductVersion` / `FileVersion` 文本以保留预发布后缀，
/// 缺失时回退至 `VS_FIXEDFILEINFO` 的 `major.minor.patch`）。
pub fn read_pe_file_version(path: &Path) -> Result<String, String> {
    let wide = encode_wide(&path.to_string_lossy());
    let mut handle = 0u32;
    // SAFETY: wide 以 NUL 结尾，handle 为有效可写栈变量。
    let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(wide.as_ptr()), Some(&mut handle)) };
    if size == 0 {
        return Err(format!("安装包缺少 PE 版本信息资源：{}", path.display()));
    }
    if size > 4 * 1024 * 1024 {
        return Err("PE 版本信息资源体积异常超限".to_string());
    }

    let mut buf = vec![0u8; size as usize];
    // SAFETY: buf 容量等于 size 且在后续 VerQueryValueW 期间保持有效且不可移动。
    unsafe {
        GetFileVersionInfoW(
            PCWSTR(wide.as_ptr()),
            handle,
            size,
            buf.as_mut_ptr().cast::<c_void>(),
        )
    }
    .map_err(|e| format!("读取 PE 版本信息失败：{e}"))?;

    if let Some(text_ver) = query_pe_string_version(&buf) {
        return Ok(text_ver);
    }

    let root_sub = encode_wide(r"\");
    let mut fixed_ptr: *mut c_void = std::ptr::null_mut();
    let mut fixed_len = 0u32;
    // SAFETY: buf 为有效的 GetFileVersionInfoW 缓冲区，root_sub 以 NUL 结尾。
    let ok = unsafe {
        VerQueryValueW(
            buf.as_ptr().cast::<c_void>(),
            PCWSTR(root_sub.as_ptr()),
            &mut fixed_ptr,
            &mut fixed_len,
        )
    };
    if !ok.as_bool()
        || fixed_ptr.is_null()
        || (fixed_len as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>()
    {
        return Err("无法解析 PE VS_FIXEDFILEINFO 版本结构".to_string());
    }
    // SAFETY: VerQueryValueW 保证 fixed_ptr 指向至少 sizeof(VS_FIXEDFILEINFO) 字节，使用 read_unaligned 防止对齐假设。
    let info = unsafe { fixed_ptr.cast::<VS_FIXEDFILEINFO>().read_unaligned() };
    let major = (info.dwFileVersionMS >> 16) & 0xFFFF;
    let minor = info.dwFileVersionMS & 0xFFFF;
    let patch = (info.dwFileVersionLS >> 16) & 0xFFFF;
    Ok(format!("{major}.{minor}.{patch}"))
}

fn query_pe_string_version(buf: &[u8]) -> Option<String> {
    let trans_sub = encode_wide(r"\VarFileInfo\Translation");
    let mut trans_ptr: *mut c_void = std::ptr::null_mut();
    let mut trans_len = 0u32;
    // SAFETY: buf 来自 GetFileVersionInfoW，trans_sub 以 NUL 结尾。
    let has_trans = unsafe {
        VerQueryValueW(
            buf.as_ptr().cast::<c_void>(),
            PCWSTR(trans_sub.as_ptr()),
            &mut trans_ptr,
            &mut trans_len,
        )
    }
    .as_bool();

    let mut pairs: Vec<(u16, u16)> = Vec::new();
    if has_trans && !trans_ptr.is_null() && trans_len >= 4 {
        let count = (trans_len as usize / 4).min(8);
        for i in 0..count {
            // SAFETY: 已校验 trans_len >= (i + 1) * 4，使用 read_unaligned 读取 (lang, codepage)。
            let lang = unsafe { trans_ptr.cast::<u16>().add(i * 2).read_unaligned() };
            let cp = unsafe { trans_ptr.cast::<u16>().add(i * 2 + 1).read_unaligned() };
            pairs.push((lang, cp));
        }
    }
    // 英文 Unicode 兜底（Inno Setup 默认资源表）
    pairs.push((0x0409, 0x04B0));
    pairs.push((0x0000, 0x04B0));

    for (lang, cp) in pairs {
        for field in ["FileVersion", "ProductVersion"] {
            let sub = encode_wide(&format!(r"\StringFileInfo\{lang:04x}{cp:04x}\{field}"));
            let mut val_ptr: *mut c_void = std::ptr::null_mut();
            let mut val_len = 0u32;
            // SAFETY: buf 来自 GetFileVersionInfoW，sub 以 NUL 结尾。
            let ok = unsafe {
                VerQueryValueW(
                    buf.as_ptr().cast::<c_void>(),
                    PCWSTR(sub.as_ptr()),
                    &mut val_ptr,
                    &mut val_len,
                )
            }
            .as_bool();
            if ok && !val_ptr.is_null() && val_len > 0 {
                // SAFETY: VerQueryValueW 对 StringFileInfo 返回 UTF-16 字符数 val_len，位于 buf 内部。
                let slice =
                    unsafe { std::slice::from_raw_parts(val_ptr.cast::<u16>(), val_len as usize) };
                let s = crate::wide_to_string(slice).trim().to_string();
                let stripped = s.strip_prefix(['v', 'V']).unwrap_or(&s);
                if stripped.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                    return Some(s);
                }
            }
        }
    }
    None
}

/// 直接通过 `CreateProcessW`（不经 `cmd.exe`、无控制台窗口、独立进程组）分离拉起指定可执行文件。
pub fn spawn_detached_exe(exe_path: &Path, args: &str) -> Result<(), String> {
    let exe_str = exe_path.to_string_lossy();
    if exe_str.is_empty()
        || exe_str.chars().any(|c| c.is_control())
        || args.chars().any(|c| c.is_control())
    {
        return Err("安装程序路径或参数包含非法控制字符".to_string());
    }
    let app_wide = encode_wide(&exe_str);
    let mut cmd_wide = if args.trim().is_empty() {
        encode_wide(&format!("\"{exe_str}\""))
    } else {
        encode_wide(&format!("\"{exe_str}\" {args}"))
    };
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: app_wide 与 cmd_wide 均为 NUL 结尾 UTF-16 缓冲，lpApplicationName 显式钉死可执行文件防止空格歧义。
    unsafe {
        CreateProcessW(
            PCWSTR(app_wide.as_ptr()),
            PWSTR(cmd_wide.as_mut_ptr()),
            None,
            None,
            false,
            CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
            None,
            None,
            &startup,
            &mut pi,
        )
    }
    .map_err(|e| format!("启动安装程序失败：{e}"))?;
    unsafe {
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(())
}
