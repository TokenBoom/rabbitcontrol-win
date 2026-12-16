//! 进程私有字体注册表（用于非打包 Win32 应用动态加载远程缓存字体）。
//!
//! 安全性：`unsafe` 仅限 Win32 `AddFontResourceExW` / `RemoveFontResourceExW` 调用点，
//! 传入的宽字符路径以 NUL 结尾且在调用期间保持有效；`Drop` 自动卸载全部私有字体避免进程资源泄漏。

#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows::core::PCWSTR;
use windows::Win32::Graphics::Gdi::{AddFontResourceExW, RemoveFontResourceExW, FR_PRIVATE};

/// 进程内最多同时注册的远程私有字体数量（与磁盘 LRU 缓存上限对齐）。
pub const MAX_PRIVATE_FONTS: usize = 16;
/// 允许提交给 Win32 GDI 解析的单个字体文件体积上限（20 MiB，与 `rc-tools` 一致）。
const MAX_PRIVATE_FONT_BYTES: u64 = 20 * 1024 * 1024;
/// SFNT/OpenType 头最小长度。
const MIN_PRIVATE_FONT_BYTES: u64 = 12;

/// 进程级 `FR_PRIVATE` 字体加载句柄集合，离开作用域自动卸载。
#[derive(Debug, Default)]
pub struct PrivateFontRegistry {
    loaded: VecDeque<(String, PathBuf)>,
}

impl PrivateFontRegistry {
    /// 创建空注册表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 将磁盘上的 `.ttf`/`.otf` 字体以 `FR_PRIVATE` 方式注册到当前进程。
    ///
    /// 返回 `Ok(true)` 表示字体已注册（或此前已注册）；返回 `Ok(false)` 表示 GDI 拒绝该文件。
    pub fn load_font_file(&mut self, path: &Path) -> Result<bool, String> {
        let meta = fs::metadata(path).map_err(|_| "字体文件不存在".to_string())?;
        if !meta.is_file()
            || meta.len() < MIN_PRIVATE_FONT_BYTES
            || meta.len() > MAX_PRIVATE_FONT_BYTES
        {
            return Err("字体文件大小非法".to_string());
        }
        let key = normalize_windows_path_key(path);
        if let Some(pos) = self.loaded.iter().position(|(k, _)| k == &key) {
            // 移到队尾维持 LRU 顺序
            if let Some(existing) = self.loaded.remove(pos) {
                self.loaded.push_back(existing);
            }
            return Ok(true);
        }
        let wide = path_to_wide_nul(path);
        let added = unsafe { AddFontResourceExW(PCWSTR(wide.as_ptr()), FR_PRIVATE, None) };
        if added > 0 {
            self.loaded.push_back((key, path.to_path_buf()));
            // 仅在加载成功后才按 LRU 淘汰最旧字体，防止无效文件把有效字体挤掉
            while self.loaded.len() > MAX_PRIVATE_FONTS {
                if let Some((_, oldest)) = self.loaded.pop_front() {
                    unload_single(&oldest);
                }
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// 按路径卸载单个已注册的私有字体（覆盖/删除磁盘缓存前用于释放 GDI 文件锁）。
    pub fn unload_font_file(&mut self, path: &Path) -> bool {
        let key = normalize_windows_path_key(path);
        if let Some(pos) = self.loaded.iter().position(|(k, _)| k == &key) {
            if let Some((_, stored)) = self.loaded.remove(pos) {
                unload_single(&stored);
                return true;
            }
        }
        false
    }

    /// 当前已注册的私有字体数量。
    pub fn len(&self) -> usize {
        self.loaded.len()
    }

    /// 是否未注册任何私有字体。
    pub fn is_empty(&self) -> bool {
        self.loaded.is_empty()
    }

    /// 卸载全部已注册的私有字体。
    pub fn unload_all(&mut self) {
        while let Some((_, path)) = self.loaded.pop_front() {
            unload_single(&path);
        }
    }
}

impl Drop for PrivateFontRegistry {
    fn drop(&mut self) {
        self.unload_all();
    }
}

fn normalize_windows_path_key(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    resolved
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase()
}

fn unload_single(path: &Path) {
    let wide = path_to_wide_nul(path);
    let _ = unsafe { RemoveFontResourceExW(PCWSTR(wide.as_ptr()), FR_PRIVATE.0, None) };
}

fn path_to_wide_nul(path: &Path) -> Vec<u16> {
    OsStr::new(path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(test)]
#[path = "terminal_font_win_tests.rs"]
mod tests;
