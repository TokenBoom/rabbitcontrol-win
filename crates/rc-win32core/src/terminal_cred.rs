//! Windows DPAPI 终端锁屏密码持久化存储（按设备键隔离，零明文落盘）。
//!
//! 安全性：`unsafe` 仅限 Win32 `CryptProtectData` / `CryptUnprotectData` / `LocalFree` 与
//! 缓冲释放前 `write_volatile` 清零；所有解密产物均经 `Zeroizing` 托管，且使用
//! `CRYPTPROTECT_UI_FORBIDDEN` 确保后台线程绝不弹出阻塞型系统对话框。

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{compiler_fence, AtomicU64, Ordering};
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};
use zeroize::{Zeroize, Zeroizing};

/// 与协议和 macOS 端一致的系统锁屏密码最大字节数。
pub const MAX_TERMINAL_PASSWORD_BYTES: usize = 512;
/// 单个 DPAPI 密文文件读取上限（防损坏文件导致异常内存分配）。
const MAX_CIPHERTEXT_BYTES: u64 = 64 * 1024;
/// DPAPI 附加熵：绑定 RabbitControl 终端锁屏凭据用途。
const DPAPI_ENTROPY: &[u8] = b"rabbitcontrol.terminal.lock.dpapi.v1";
/// Windows 原子重命名面对杀软/并发读共享冲突时的有限重试次数。
const RENAME_MAX_ATTEMPTS: usize = 6;
const RENAME_RETRY_DELAY: Duration = Duration::from_millis(15);

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// 规范化设备键：去首尾空白并校验长度，防止空键或畸形超长键。
pub fn normalize_device_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return None;
    }
    Some(trimmed.to_string())
}

/// 返回按设备键隔离的 DPAPI 凭据文件路径（128 位双 FNV-1a 十六进制文件名，彻底杜绝路径穿越）。
pub fn credential_file_path(base_dir: &Path, device_key: &str) -> Result<PathBuf, String> {
    let clean = normalize_device_key(device_key).ok_or_else(|| "设备标识无效".to_string())?;
    let hash = double_fnv1a_hex(clean.as_bytes());
    Ok(base_dir
        .join("terminal-creds")
        .join(format!("cred_{hash}.dpapi")))
}

/// 快速检查指定设备是否存在非空且大小合法的 DPAPI 已保存密码文件（不做解密）。
pub fn has_terminal_password_in(base_dir: &Path, device_key: &str) -> bool {
    let Ok(path) = credential_file_path(base_dir, device_key) else {
        return false;
    };
    fs::metadata(&path)
        .map(|meta| meta.is_file() && meta.len() > 0 && meta.len() <= MAX_CIPHERTEXT_BYTES)
        .unwrap_or(false)
}

/// 使用当前 Windows 用户 DPAPI 加密并原子写入终端锁屏密码。
pub fn save_terminal_password_in(
    base_dir: &Path,
    device_key: &str,
    password: &str,
) -> Result<(), String> {
    if password.is_empty() || password.len() > MAX_TERMINAL_PASSWORD_BYTES {
        return Err("终端密码长度非法".to_string());
    }
    let path = credential_file_path(base_dir, device_key)?;
    let ciphertext = dpapi_protect(password.as_bytes())?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建凭据目录失败：{e}"))?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("dpapi.tmp.{}.{seq}", std::process::id()));
    fs::write(&tmp_path, &ciphertext).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("写入加密凭据失败：{e}")
    })?;
    if let Err(e) = rename_with_retry(&tmp_path, &path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("提交加密凭据失败：{e}"));
    }
    Ok(())
}

/// 读取并经 Windows DPAPI 解密终端锁屏密码；未保存时返回 `Ok(None)`。
pub fn load_terminal_password_in(
    base_dir: &Path,
    device_key: &str,
) -> Result<Option<Zeroizing<String>>, String> {
    let path = credential_file_path(base_dir, device_key)?;
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("读取加密凭据失败：{e}")),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("读取凭据状态失败：{e}"))?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_CIPHERTEXT_BYTES {
        return Err("已保存的终端凭据文件已损坏".to_string());
    }
    let mut ciphertext = Vec::new();
    file.take(MAX_CIPHERTEXT_BYTES + 1)
        .read_to_end(&mut ciphertext)
        .map_err(|e| format!("读取加密凭据失败：{e}"))?;
    if ciphertext.is_empty() || (ciphertext.len() as u64) > MAX_CIPHERTEXT_BYTES {
        return Err("已保存的终端凭据文件已损坏".to_string());
    }
    let mut plain_bytes = dpapi_unprotect(&ciphertext)?;
    let raw_bytes = std::mem::take(&mut *plain_bytes);
    match String::from_utf8(raw_bytes) {
        Ok(text) => {
            let secret = Zeroizing::new(text);
            if secret.is_empty() || secret.len() > MAX_TERMINAL_PASSWORD_BYTES {
                return Err("已保存的终端密码内容无效".to_string());
            }
            Ok(Some(secret))
        }
        Err(err) => {
            let mut bad = err.into_bytes();
            bad.zeroize();
            Err("已保存的终端密码编码损坏".to_string())
        }
    }
}

/// 删除指定设备的已保存 DPAPI 终端锁屏密码（文件不存在视作成功）。
pub fn delete_terminal_password_in(base_dir: &Path, device_key: &str) -> Result<(), String> {
    let path = credential_file_path(base_dir, device_key)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("删除已保存密码失败：{e}")),
    }
}

/// 批量清除本机保存的全部设备系统密码文件（登出 / 切换服务器 / 手动一键清除使用）。
///
/// 目录不存在视作成功；仅清理 `terminal-creds/` 目录下本模块创建的 `cred_*.dpapi*` 文件。
pub fn delete_all_terminal_passwords_in(base_dir: &Path) -> Result<(), String> {
    let dir = base_dir.join("terminal-creds");
    let entries = match fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("读取凭据目录失败：{e}")),
    };
    let mut first_err: Option<String> = None;
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(format!("遍历凭据目录失败：{e}"));
                }
                continue;
            }
        };
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let is_cred_file = name_str.starts_with("cred_")
            && (name_str.ends_with(".dpapi") || name_str.contains(".dpapi.tmp."));
        if !is_cred_file {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(format!("删除已保存密码文件失败：{e}"));
                }
            }
        }
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// 检查规范设备键或其历史回退键是否存在已保存的 DPAPI 系统密码。
pub fn has_terminal_password_with_fallback_in(
    base_dir: &Path,
    canonical_key: &str,
    legacy_key: Option<&str>,
) -> bool {
    if has_terminal_password_in(base_dir, canonical_key) {
        return true;
    }
    if let Some(legacy) = legacy_key.filter(|k| *k != canonical_key) {
        return has_terminal_password_in(base_dir, legacy);
    }
    false
}

/// 优先按规范设备键读取 DPAPI 系统密码，未命中时兼容读取历史回退键。
pub fn load_terminal_password_with_fallback_in(
    base_dir: &Path,
    canonical_key: &str,
    legacy_key: Option<&str>,
) -> Result<Option<Zeroizing<String>>, String> {
    if let Some(pw) = load_terminal_password_in(base_dir, canonical_key)? {
        return Ok(Some(pw));
    }
    if let Some(legacy) = legacy_key.filter(|k| *k != canonical_key) {
        return load_terminal_password_in(base_dir, legacy);
    }
    Ok(None)
}

/// 同时删除规范设备键与历史回退键对应的 DPAPI 系统密码文件（幂等）。
pub fn delete_terminal_password_with_fallback_in(
    base_dir: &Path,
    canonical_key: &str,
    legacy_key: Option<&str>,
) -> Result<(), String> {
    let primary_res = delete_terminal_password_in(base_dir, canonical_key);
    let legacy_res = if let Some(legacy) = legacy_key.filter(|k| *k != canonical_key) {
        delete_terminal_password_in(base_dir, legacy)
    } else {
        Ok(())
    };
    primary_res.and(legacy_res)
}

fn rename_with_retry(src: &Path, dst: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..RENAME_MAX_ATTEMPTS {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e)
                if matches!(e.kind(), ErrorKind::PermissionDenied)
                    || matches!(e.raw_os_error(), Some(5 | 32 | 33)) =>
            {
                last_err = Some(e);
                if attempt + 1 < RENAME_MAX_ATTEMPTS {
                    std::thread::sleep(RENAME_RETRY_DELAY);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

/// RAII 守卫：在释放 Win32 `LocalAlloc` 分配的 `CRYPT_INTEGER_BLOB` 前先用 `write_volatile` 清零。
struct DpapiBlobGuard {
    blob: CRYPT_INTEGER_BLOB,
    zero_on_drop: bool,
}

impl DpapiBlobGuard {
    fn as_slice(&self) -> &[u8] {
        if self.blob.pbData.is_null() || self.blob.cbData == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.blob.pbData, self.blob.cbData as usize) }
        }
    }
}

impl Drop for DpapiBlobGuard {
    fn drop(&mut self) {
        if !self.blob.pbData.is_null() {
            if self.zero_on_drop && self.blob.cbData > 0 {
                for i in 0..(self.blob.cbData as usize) {
                    unsafe {
                        std::ptr::write_volatile(self.blob.pbData.add(i), 0);
                    }
                }
                compiler_fence(Ordering::SeqCst);
            }
            unsafe {
                let _ = LocalFree(HLOCAL(self.blob.pbData as *mut c_void));
            }
            self.blob.pbData = std::ptr::null_mut();
            self.blob.cbData = 0;
        }
    }
}

fn dpapi_protect(plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(plaintext.len()).map_err(|_| "凭据过长".to_string())?,
        pbData: plaintext.as_ptr() as *mut u8,
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: DPAPI_ENTROPY.len() as u32,
        pbData: DPAPI_ENTROPY.as_ptr() as *mut u8,
    };
    let mut guard = DpapiBlobGuard {
        blob: CRYPT_INTEGER_BLOB::default(),
        zero_on_drop: false,
    };
    unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut guard.blob,
        )
    }
    .map_err(|e| format!("DPAPI 加密失败：{e}"))?;
    Ok(guard.as_slice().to_vec())
}

fn dpapi_unprotect(ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>, String> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(ciphertext.len()).map_err(|_| "密文过长".to_string())?,
        pbData: ciphertext.as_ptr() as *mut u8,
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: DPAPI_ENTROPY.len() as u32,
        pbData: DPAPI_ENTROPY.as_ptr() as *mut u8,
    };
    let mut guard = DpapiBlobGuard {
        blob: CRYPT_INTEGER_BLOB::default(),
        zero_on_drop: true,
    };
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut guard.blob,
        )
    }
    .map_err(|e| format!("DPAPI 解密失败：{e}"))?;
    Ok(Zeroizing::new(guard.as_slice().to_vec()))
}

fn double_fnv1a_hex(bytes: &[u8]) -> String {
    let h1 = fnv1a_64(bytes, 0xcbf2_9ce4_8422_2325);
    let h2 = fnv1a_64(bytes, 0x8422_2325_cbf2_9ce4 ^ 0x517c_c1b7_2722_0a95);
    format!("{h1:016x}{h2:016x}")
}

fn fnv1a_64(bytes: &[u8], seed: u64) -> u64 {
    let mut h = seed;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
#[path = "terminal_cred_tests.rs"]
mod tests;
