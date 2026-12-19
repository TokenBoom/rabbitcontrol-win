//! 被控端桌面应用目录枚举与 HICON → PNG+Base64 图标提取。

#![allow(unsafe_code)] // EnumWindows / OpenProcess / SHGetFileInfoW / GDI FFI 边界

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::path::Path;

use rc_client_core::display_ctrl::{
    base64_encode, RemoteAppIcon, RemoteAppInfo, MAX_APP_ICONS_PER_REQUEST,
    MAX_APP_ICONS_RESPONSE_BYTES,
};
use rc_client_core::window_platform::LiveWindowIcon;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, BOOL, ERROR_TIMEOUT, HWND, LPARAM, MAX_PATH, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, EnumWindows, GetClassLongPtrW, GetIconInfo, GetWindowLongW, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsWindow, IsWindowVisible, SendMessageTimeoutW,
    GCLP_HICON, GCLP_HICONSM, GWL_EXSTYLE, HICON, ICONINFO, ICON_BIG, ICON_SMALL, ICON_SMALL2,
    SMTO_ABORTIFHUNG, WM_GETICON, WS_EX_TOOLWINDOW,
};

/// 计算规范化路径的稳定 FNV-1a 64 位哈希串（用作 `icon_hash`）。
pub(crate) fn stable_hash_hex(text: &str) -> String {
    stable_hash_bytes(text.as_bytes())
}

/// 计算字节切片的稳定 FNV-1a 64 位十六进制哈希（用于动态图标内容去重）。
pub(crate) fn stable_hash_bytes(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// 检查窗口是否被 DWM 隐藏（如非当前虚拟桌面 / UWP 后台挂起窗口）。
pub(crate) fn is_dwm_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    };
    hr.is_ok() && cloaked != 0
}

/// 获取进程可执行文件完整路径。
pub(crate) fn process_exe_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = [0u16; MAX_PATH as usize * 2];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    };
    let _ = unsafe { CloseHandle(handle) };
    ok.ok()?;
    if len == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

/// 读取窗口标题（空标题返回 `None`）。
pub(crate) fn window_title(hwnd: HWND) -> Option<String> {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return None;
    }
    let mut buf = vec![0u16; len as usize + 1];
    let read = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if read <= 0 {
        return None;
    }
    let s = String::from_utf16_lossy(&buf[..read as usize])
        .trim()
        .to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// 判断窗口是否属于桌面可共享用户应用窗口。
pub(crate) fn is_shareable_top_level_window(hwnd: HWND, self_pid: u32) -> Option<(u32, String)> {
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return None;
    }
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
        return None;
    }
    if is_dwm_cloaked(hwnd) {
        return None;
    }
    window_title(hwnd)?;
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 || pid == self_pid {
        return None;
    }
    Some((pid, process_exe_path(pid)?))
}

struct AppCollector {
    self_pid: u32,
    by_app: HashMap<String, RemoteAppInfo>,
}

unsafe extern "system" fn enum_apps_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = &mut *(lparam.0 as *mut AppCollector);
    if let Some((pid, exe_path)) = is_shareable_top_level_window(hwnd, state.self_pid) {
        let app_id = exe_path.to_lowercase();
        let display_name = Path::new(&exe_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| exe_path.clone());
        let entry = state
            .by_app
            .entry(app_id.clone())
            .or_insert_with(|| RemoteAppInfo {
                app_id: app_id.clone(),
                name: display_name,
                pid: Some(pid),
                is_running: true,
                window_count: 0,
                icon_hash: stable_hash_hex(&app_id),
                badge_label: None,
                bundle_path: Some(exe_path),
            });
        entry.window_count = entry.window_count.saturating_add(1);
    }
    BOOL(1)
}

/// 枚举当前桌面正在运行的用户态应用列表。
pub(crate) fn list_apps() -> Result<Vec<RemoteAppInfo>, String> {
    let mut collector = AppCollector {
        self_pid: unsafe { GetCurrentProcessId() },
        by_app: HashMap::new(),
    };
    let _ = unsafe { EnumWindows(Some(enum_apps_cb), LPARAM((&raw mut collector) as isize)) };
    let mut apps: Vec<RemoteAppInfo> = collector.by_app.into_values().collect();
    apps.sort_by_key(|a| a.name.to_lowercase());
    Ok(apps)
}

/// 按规范化 `app_id`（可执行路径）批量提取图标并编码为 PNG Base64。
pub(crate) fn get_app_icons(app_ids: &[String]) -> Result<Vec<RemoteAppIcon>, String> {
    let mut icons = Vec::new();
    let mut total_bytes = 0usize;
    for app_id in app_ids.iter().take(MAX_APP_ICONS_PER_REQUEST) {
        let Some(png) = extract_exe_icon_png(app_id) else {
            continue;
        };
        let b64 = base64_encode(&png);
        let approx_bytes = b64.len() + app_id.len() + 64;
        if total_bytes + approx_bytes > MAX_APP_ICONS_RESPONSE_BYTES {
            break;
        }
        total_bytes += approx_bytes;
        icons.push(RemoteAppIcon {
            app_id: app_id.clone(),
            icon_hash: stable_hash_hex(app_id),
            mime: "image/png".to_string(),
            png_base64: b64,
        });
    }
    Ok(icons)
}

/// 抓取指定窗口当前实时图标（优先非阻塞 `WM_GETICON` 80ms 超时，其次窗口类图标，最后回退可执行文件图标）。
///
/// 注意：`WM_GETICON` 与 `GetClassLongPtrW` 返回的是窗口/类借用句柄，绝不可调用 `DestroyIcon`。
pub(crate) fn capture_live_window_icon(
    window_id: u32,
    app_id: &str,
) -> Result<Option<LiveWindowIcon>, String> {
    if window_id == 0 {
        return Ok(None);
    }
    let hwnd = HWND(window_id as usize as *mut c_void);
    if !unsafe { IsWindow(hwnd) }.as_bool() {
        return Ok(None);
    }

    let png_bytes = query_live_hwnd_icon_png(hwnd).or_else(|| extract_exe_icon_png(app_id));
    let Some(png_bytes) = png_bytes else {
        return Ok(None);
    };
    let live_icon_hash = stable_hash_bytes(&png_bytes);
    Ok(Some(LiveWindowIcon {
        window_id,
        app_id: app_id.to_string(),
        live_icon_hash,
        mime: "image/png".to_string(),
        png_bytes,
    }))
}

fn query_live_hwnd_icon_png(hwnd: HWND) -> Option<Vec<u8>> {
    // 1) 非阻塞查询窗口动态图标（80ms 超时 + SMTO_ABORTIFHUNG；遇超时立刻早停防 3×80ms 串行等待）
    for icon_kind in [ICON_BIG as usize, ICON_SMALL2 as usize, ICON_SMALL as usize] {
        let mut raw: usize = 0;
        let sent = unsafe {
            SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                WPARAM(icon_kind),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                80,
                Some(&raw mut raw),
            )
        };
        if sent.0 == 0 {
            if unsafe { GetLastError() } == ERROR_TIMEOUT {
                break;
            }
            continue;
        }
        if raw != 0 {
            let hicon = HICON(raw as *mut c_void);
            if let Some((w, h, rgba)) = hicon_to_rgba(hicon) {
                return Some(encode_rgba_png(w, h, &rgba));
            }
        }
    }
    // 2) 回退窗口类图标（不发送跨线程消息，零阻塞）
    for idx in [GCLP_HICON, GCLP_HICONSM] {
        let raw = unsafe { GetClassLongPtrW(hwnd, idx) };
        if raw != 0 {
            let hicon = HICON(raw as *mut c_void);
            if let Some((w, h, rgba)) = hicon_to_rgba(hicon) {
                return Some(encode_rgba_png(w, h, &rgba));
            }
        }
    }
    None
}

fn extract_exe_icon_png(exe_path: &str) -> Option<Vec<u8>> {
    let wide: Vec<u16> = exe_path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut sfi = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL,
            Some(&mut sfi),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if ok == 0 || sfi.hIcon.is_invalid() {
        return None;
    }
    let rgba = hicon_to_rgba(sfi.hIcon);
    let _ = unsafe { DestroyIcon(sfi.hIcon) };
    let (w, h, pixels) = rgba?;
    Some(encode_rgba_png(w, h, &pixels))
}

fn hicon_to_rgba(hicon: HICON) -> Option<(u32, u32, Vec<u8>)> {
    let mut info = ICONINFO::default();
    unsafe { GetIconInfo(hicon, &mut info) }.ok()?;
    let hbm_color = info.hbmColor;
    let hbm_mask = info.hbmMask;

    let result = (|| {
        if hbm_color.is_invalid() {
            return None;
        }
        let mut bmp = BITMAP::default();
        let got = unsafe {
            GetObjectW(
                hbm_color,
                size_of::<BITMAP>() as i32,
                Some((&raw mut bmp).cast()),
            )
        };
        // 上限 256×256：防止超大图标导致未压缩 stored-deflate PNG Base64 超过 256 KiB 控制帧上限
        const MAX_ICON_EDGE: u32 = 256;
        if got == 0 || bmp.bmWidth <= 0 || bmp.bmHeight <= 0 {
            return None;
        }
        let w = bmp.bmWidth as u32;
        let h = bmp.bmHeight as u32;
        if w > MAX_ICON_EDGE || h > MAX_ICON_EDGE {
            return None;
        }
        let byte_len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                // 负高度使 GetDIBits 按自上而下顺序输出行
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bgra = vec![0u8; byte_len];
        let screen_dc = unsafe { GetDC(None) };
        if screen_dc.is_invalid() {
            return None;
        }
        let mem_dc = unsafe { CreateCompatibleDC(screen_dc) };
        if mem_dc.is_invalid() {
            let _ = unsafe { ReleaseDC(None, screen_dc) };
            return None;
        }
        let lines = unsafe {
            GetDIBits(
                mem_dc,
                hbm_color,
                0,
                h,
                Some(bgra.as_mut_ptr().cast()),
                &mut bi,
                DIB_RGB_COLORS,
            )
        };
        let _ = unsafe { DeleteDC(mem_dc) };
        let _ = unsafe { ReleaseDC(None, screen_dc) };
        if lines == 0 {
            return None;
        }
        for px in bgra.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
        Some((w, h, bgra))
    })();

    if !hbm_color.is_invalid() {
        let _ = unsafe { DeleteObject(hbm_color) };
    }
    if !hbm_mask.is_invalid() {
        let _ = unsafe { DeleteObject(hbm_mask) };
    }
    result
}

/// 极简零新依赖 PNG 编码器（stored deflate，仅用于图标小图）。
pub(crate) fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let row_bytes = width as usize * 4;
    let raw_len = (row_bytes + 1) * height as usize;
    let mut raw = Vec::with_capacity(raw_len);
    for row in 0..height as usize {
        raw.push(0); // filter type 0 (None)
        let start = row * row_bytes;
        raw.extend_from_slice(&rgba[start..start + row_bytes]);
    }

    let mut zlib = Vec::with_capacity(raw.len() + 64);
    zlib.push(0x78); // CMF: deflate, 32K window
    zlib.push(0x01); // FLG: no dict, fastest
    let mut offset = 0usize;
    while offset < raw.len() {
        let chunk_len = (raw.len() - offset).min(65535);
        let is_final = offset + chunk_len == raw.len();
        zlib.push(u8::from(is_final));
        let len_u16 = chunk_len as u16;
        zlib.extend_from_slice(&len_u16.to_le_bytes());
        zlib.extend_from_slice(&(!len_u16).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + chunk_len]);
        offset += chunk_len;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // color type: RGBA
    ihdr.push(0);
    ihdr.push(0);
    ihdr.push(0);
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &zlib);
    write_png_chunk(&mut png, b"IEND", &[]);
    png
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = crc32_update(0xFFFF_FFFF, kind);
    crc = crc32_update(crc, data) ^ 0xFFFF_FFFF;
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    crc
}

fn adler32(bytes: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in bytes {
        a = (a + u32::from(byte)) % MOD;
        b = (b + a) % MOD;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_rgba_png_produces_valid_png_signature_and_chunks() {
        let png = encode_rgba_png(2, 2, &[255u8; 16]);
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.windows(4).any(|w| w == b"IHDR"));
        assert!(png.windows(4).any(|w| w == b"IDAT"));
        assert!(png.ends_with(b"IEND\xae\x42\x60\x82"));
    }
}
