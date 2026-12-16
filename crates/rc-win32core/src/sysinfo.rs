//! 系统硬件与版本信息（FFI 边界模块）：设备清单里展示的那几项。
//!
//! core 的 `device_hardware_info` 钩子向这里要数据，登录 / 绑定设备 / 信令注册时自动
//! 附带上报（服务端 v0.1.12 起保存，并在各个客户端的设备信息里展示）：
//!
//! - [`cpu_model`]：注册表 `HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\0` 的
//!   `ProcessorNameString`；
//! - [`total_memory_mb`]：`GlobalMemoryStatusEx` 报的物理内存总量；
//! - [`os_version`]：`主版本.次版本.内部版本[.修订号]`（如 `10.0.26300.4053`），取自注册表
//!   `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion`；
//! - [`local_time`] / [`local_date`]：本地时间（日志的时间戳、按天分文件用）。
//!
//! 显卡型号由 DXGI 给（[`rc_d3d11`] 共享设备所在适配器的描述），MAC 地址沿用
//! [`crate::net::primary_mac_address`]，两项都在平台层组装，不在这里。
//!
//! 安全性：`unsafe` 仅限 windows-rs 投影调用点，输出参数均为栈变量。

#![allow(unsafe_code)]

use std::ffi::c_void;

use windows::core::PCWSTR;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    RegGetValueW, HKEY, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};
use windows::Win32::System::SystemInformation::{
    GetLocalTime, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};

/// `HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\0`：各逻辑处理器共用的型号名。
const CPU_KEY: &str = r"HARDWARE\DESCRIPTION\System\CentralProcessor\0";
/// `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion`：操作系统版本。
const WINDOWS_NT_KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 读注册表里的字符串值（`REG_SZ`）；键或值不存在、类型不符都返回 `None`。
fn registry_string(root: HKEY, subkey: &str, value: &str) -> Option<String> {
    let subkey = wide(subkey);
    let value = wide(value);
    let mut buffer = [0u16; 256];
    let mut size = (buffer.len() * std::mem::size_of::<u16>()) as u32;
    // SAFETY: 参数按 Win32 约定给出：键名 / 值名都以 0 结尾，输出缓冲区可写且长度如实填写。
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast::<c_void>()),
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let length = (size as usize / std::mem::size_of::<u16>()).min(buffer.len());
    let text = String::from_utf16_lossy(&buffer[..length]);
    let text = text.trim_end_matches('\0').trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// 读注册表里的 32 位整数（`REG_DWORD`）；键或值不存在、类型不符都返回 `None`。
fn registry_u32(root: HKEY, subkey: &str, value: &str) -> Option<u32> {
    let subkey = wide(subkey);
    let value = wide(value);
    let mut data: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: 同上。
    let status = unsafe {
        RegGetValueW(
            root,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut data as *mut u32 as *mut c_void),
            Some(&mut size),
        )
    };
    (status == ERROR_SUCCESS).then_some(data)
}

/// CPU 型号（如 `"Intel(R) Core(TM) i7-6700K CPU @ 4.00GHz"`）。
pub fn cpu_model() -> Option<String> {
    registry_string(HKEY_LOCAL_MACHINE, CPU_KEY, "ProcessorNameString")
}

/// 物理内存总量（MB，向下取整）。
pub fn total_memory_mb() -> Option<u64> {
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `dwLength` 按约定填结构体大小，输出写入栈上的 `status`。
    unsafe { GlobalMemoryStatusEx(&mut status) }.ok()?;
    Some(status.ullTotalPhys / 1024 / 1024)
}

/// 本地时间：`(年, 月, 日, 时, 分, 秒, 毫秒)`。日志的时间戳用它，读日志的人不用再换算时区。
pub fn local_time() -> (u32, u32, u32, u32, u32, u32, u32) {
    // SAFETY: 无参数，结果按值返回。
    let now = unsafe { GetLocalTime() };
    (
        u32::from(now.wYear),
        u32::from(now.wMonth),
        u32::from(now.wDay),
        u32::from(now.wHour),
        u32::from(now.wMinute),
        u32::from(now.wSecond),
        u32::from(now.wMilliseconds),
    )
}

/// 本地日期：`(年, 月, 日)`。
pub fn local_date() -> (u32, u32, u32) {
    let (year, month, day, ..) = local_time();
    (year, month, day)
}

/// 读取 Windows 主版本与内部构建号（`(major, build)`，取自 `CurrentMajorVersionNumber` 与
/// `CurrentBuildNumber`），供需要按 OS 构建号门控的模块（如 `WDA_EXCLUDEFROMCAPTURE`）复用。
pub(crate) fn windows_build_number() -> Option<(u32, u32)> {
    let major = registry_u32(
        HKEY_LOCAL_MACHINE,
        WINDOWS_NT_KEY,
        "CurrentMajorVersionNumber",
    )?;
    let build_str = registry_string(HKEY_LOCAL_MACHINE, WINDOWS_NT_KEY, "CurrentBuildNumber")?;
    let build = build_str.trim().parse::<u32>().ok()?;
    Some((major, build))
}

/// 操作系统版本（见模块文档）。
pub fn os_version() -> Option<String> {
    let key = WINDOWS_NT_KEY;
    let major = registry_u32(HKEY_LOCAL_MACHINE, key, "CurrentMajorVersionNumber")?;
    let minor = registry_u32(HKEY_LOCAL_MACHINE, key, "CurrentMinorVersionNumber")?;
    let build = registry_string(HKEY_LOCAL_MACHINE, key, "CurrentBuildNumber")?;
    format_os_version(
        major,
        minor,
        &build,
        registry_u32(HKEY_LOCAL_MACHINE, key, "UBR"),
    )
}

/// 拼操作系统版本号；`build` 不是数字时返回 `None`，修订号为 0 或缺失时不带。
fn format_os_version(
    major: u32,
    minor: u32,
    build: &str,
    update_build_revision: Option<u32>,
) -> Option<String> {
    let build: u32 = build.trim().parse().ok()?;
    let mut text = format!("{major}.{minor}.{build}");
    if let Some(revision) = update_build_revision.filter(|revision| *revision > 0) {
        text.push_str(&format!(".{revision}"));
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::{cpu_model, format_os_version, os_version, total_memory_mb};

    #[test]
    fn os_version_has_three_or_four_numeric_parts() {
        assert_eq!(
            format_os_version(10, 0, "26300", Some(4053)).as_deref(),
            Some("10.0.26300.4053")
        );
        // 修订号为 0 或没有：不带第四段
        assert_eq!(
            format_os_version(10, 0, "19045", None).as_deref(),
            Some("10.0.19045")
        );
        assert_eq!(
            format_os_version(10, 0, "19045", Some(0)).as_deref(),
            Some("10.0.19045")
        );
        // 内部版本不是数字：认不出就不报
        assert_eq!(format_os_version(10, 0, "beta", None), None);
    }

    #[test]
    fn local_machine_answers_without_panicking() {
        // 这台机器上真实读一遍：CI 机器上哪一项都可能缺失，只保证不 panic；
        // 读到的值必须满足服务端的约束（长度上限、内存为正）
        if let Some(cpu) = cpu_model() {
            assert!(cpu.len() <= 128, "{cpu}");
        }
        if let Some(mb) = total_memory_mb() {
            assert!(mb > 0);
        }
        if let Some(version) = os_version() {
            assert!(
                version.split('.').count() == 4 || version.split('.').count() == 3,
                "{version}"
            );
            assert!(
                version.split('.').all(|part| part.parse::<u32>().is_ok()),
                "{version}"
            );
        }
    }
}
