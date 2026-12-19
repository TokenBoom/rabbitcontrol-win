//! Windows 单应用无缝窗口模式宿主钩子（`WindowPlatformHooks`）。

#![allow(unsafe_code)] // Win32 窗口控制、ShellExecuteW 与 DROPFILES 投递 FFI 边界

mod catalog;
mod cursor_restore;
mod focus_guard;
mod input_router;
mod notifications;
mod topology;
pub(crate) mod window_ops;

use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rc_client_core::display_ctrl::{
    RemoteAppIcon, RemoteAppInfo, WindowDisplaySchemeMode, WindowKind, WindowTopologyItem,
};
use rc_client_core::window_platform::{
    LiveWindowIcon, WindowNotificationBadgeMonitor, WindowPlatformHooks, WindowSilentInputRouter,
    WindowTopologyMonitor,
};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GlobalFree, HGLOBAL, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GHND};
use windows::Win32::UI::Shell::{ShellExecuteW, DROPFILES};
use windows::Win32::UI::WindowsAndMessaging::{
    IsWindow, PostMessageW, SW_SHOWNOACTIVATE, SW_SHOWNORMAL, WM_CLOSE, WM_DROPFILES,
};

use input_router::{hwnd_from_id, WinWindowInputRouter};
use notifications::WinNotificationBadgeMonitor;
use topology::{collect_app_windows, WinTopologyMonitor};

/// 按「次级窗口轻量抬升、最靠前主窗最后完整抬升」次序聚焦一批应用窗口（仅在物理屏模式调用）。
fn focus_physical_app_windows(windows: &[WindowTopologyItem]) {
    if windows.is_empty() {
        return;
    }
    let mut ordered: Vec<&WindowTopologyItem> = windows.iter().collect();
    // 主窗排在后面以便最后聚焦落于顶层；同类窗口按 z_order 逆序（原最靠前者排最后）。
    ordered.sort_by(|a, b| {
        let a_main = u8::from(a.kind == WindowKind::Main);
        let b_main = u8::from(b.kind == WindowKind::Main);
        a_main.cmp(&b_main).then_with(|| b.z_order.cmp(&a.z_order))
    });
    let last_idx = ordered.len().saturating_sub(1);
    for (idx, item) in ordered.into_iter().enumerate() {
        focus_guard::focus_window_reliable(item.window_id, idx == last_idx);
    }
}

/// Windows 单应用窗口模式平台钩子实现。
pub(crate) struct WinWindowPlatformHooks;

impl WinWindowPlatformHooks {
    pub(crate) fn new() -> Self {
        Self
    }
}

impl WindowPlatformHooks for WinWindowPlatformHooks {
    fn supports_window_mode(&self) -> bool {
        !rc_win32core::is_prelogin_mode() && !rc_win32core::screen_is_locked()
    }

    fn max_window_streams(&self) -> u8 {
        4
    }

    fn supports_unicode_text_input(&self) -> bool {
        true
    }

    fn supports_app_audio(&self) -> bool {
        true
    }

    fn supports_window_notifications(&self) -> bool {
        true
    }

    fn supports_window_file_drop(&self) -> bool {
        true
    }

    fn supports_window_virtual_display(&self) -> Option<bool> {
        Some(
            !rc_win32core::is_prelogin_mode()
                && !rc_win32core::screen_is_locked()
                && rc_vdd_win::is_available_fast(),
        )
    }

    fn refresh_window_virtual_display_support(&self) -> Option<bool> {
        Some(
            !rc_win32core::is_prelogin_mode()
                && !rc_win32core::screen_is_locked()
                && rc_vdd_win::refresh_available_fast(),
        )
    }

    fn list_apps(&self) -> Result<Vec<RemoteAppInfo>, String> {
        catalog::list_apps()
    }

    fn get_app_icons(&self, app_ids: &[String]) -> Result<Vec<RemoteAppIcon>, String> {
        catalog::get_app_icons(app_ids)
    }

    fn capture_live_window_icon(
        &self,
        window_id: u32,
        app_id: &str,
    ) -> Result<Option<LiveWindowIcon>, String> {
        catalog::capture_live_window_icon(window_id, app_id)
    }

    fn open_or_launch_app(
        &self,
        app_id: &str,
        display_scheme: WindowDisplaySchemeMode,
    ) -> Result<Vec<WindowTopologyItem>, String> {
        let key = app_id.to_lowercase();
        let existing = collect_app_windows(std::slice::from_ref(&key));
        if !existing.is_empty() {
            // 虚拟屏隔离模式下严禁在物理屏提前抢焦点闪窗，待 core 随后将其静默迁入虚拟屏。
            if display_scheme == WindowDisplaySchemeMode::PhysicalScreen {
                focus_physical_app_windows(&existing);
            }
            return Ok(existing);
        }

        let wide: Vec<u16> = app_id.encode_utf16().chain(std::iter::once(0)).collect();
        let show_cmd = if display_scheme == WindowDisplaySchemeMode::VirtualDisplay {
            SW_SHOWNOACTIVATE
        } else {
            SW_SHOWNORMAL
        };
        let hinst =
            unsafe { ShellExecuteW(None, None, PCWSTR(wide.as_ptr()), None, None, show_cmd) };
        if (hinst.0 as isize) <= 32 {
            return Err(format!("启动应用失败（ShellExecuteW 返回 {:?}）", hinst.0));
        }

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let launched = collect_app_windows(std::slice::from_ref(&key));
            if !launched.is_empty() {
                if display_scheme == WindowDisplaySchemeMode::PhysicalScreen {
                    focus_physical_app_windows(&launched);
                }
                return Ok(launched);
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        Ok(Vec::new())
    }

    fn close_app(&self, app_id: &str, quit_app: bool) -> Result<(), String> {
        // 无论仅停止共享还是退出应用，均先将虚拟屏上的窗口安全救回主物理屏，杜绝遗留孤儿窗。
        let _ = self.rescue_app_windows_to_main(app_id);
        if !quit_app {
            return Ok(());
        }
        let key = app_id.to_lowercase();
        for item in collect_app_windows(&[key]) {
            let _ = self.close_window_safely(item.window_id);
        }
        Ok(())
    }

    fn create_notification_badge_monitor(&self) -> Option<Box<dyn WindowNotificationBadgeMonitor>> {
        Some(Box::new(WinNotificationBadgeMonitor::new()))
    }

    fn create_topology_monitor(&self) -> Option<Box<dyn WindowTopologyMonitor>> {
        Some(Box::new(WinTopologyMonitor::new()))
    }

    fn resize_window(
        &self,
        window_id: u32,
        width: u32,
        height: u32,
        x: Option<i32>,
        y: Option<i32>,
    ) -> Result<(), String> {
        window_ops::resize_window(window_id, width, height, x, y)
    }

    fn focus_window(&self, window_id: u32) -> Result<(), String> {
        focus_guard::focus_window_reliable(window_id, true);
        Ok(())
    }

    fn close_window_safely(&self, window_id: u32) -> Result<bool, String> {
        let hwnd = hwnd_from_id(window_id);
        if window_id == 0 || !unsafe { IsWindow(hwnd) }.as_bool() {
            return Ok(false);
        }
        unsafe { PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)) }
            .map_err(|e| format!("PostMessageW(WM_CLOSE) 失败：{e}"))?;
        Ok(true)
    }

    fn move_app_windows_to_virtual_display(
        &self,
        app_id: &str,
        display_id: u32,
    ) -> Result<usize, String> {
        window_ops::move_app_windows_to_virtual_display(app_id, display_id)
    }

    fn rescue_app_windows_to_main(&self, app_id: &str) -> Result<usize, String> {
        window_ops::rescue_app_windows_to_main(app_id)
    }

    fn rescue_all_windows_to_main(&self) -> Result<usize, String> {
        window_ops::rescue_all_windows_to_main()
    }

    fn rescue_windows_from_virtual_display(&self, display_id: u32) -> Result<usize, String> {
        window_ops::rescue_windows_from_virtual_display(display_id)
    }

    fn create_window_input_router(&self) -> Option<Box<dyn WindowSilentInputRouter>> {
        WinWindowInputRouter::new()
            .ok()
            .map(|r| Box::new(r) as Box<dyn WindowSilentInputRouter>)
    }

    fn deliver_dropped_file_to_window(
        &self,
        window_id: u32,
        x: i32,
        y: i32,
        file_path: &Path,
    ) -> Result<(), String> {
        let hwnd = hwnd_from_id(window_id);
        if window_id == 0 || !unsafe { IsWindow(hwnd) }.as_bool() {
            return Err("目标窗口已关闭".into());
        }
        post_dropfiles(hwnd, x, y, file_path)
    }

    /// core v0.2.62 的 `_named` 变体：`WindowDropWorker` 投递的是 `.part` 临时文件，
    /// 且本调用返回后 RAII 守卫就会删除它——而 `WM_DROPFILES` 的目标应用是**异步按路径
    /// 读取**的，直接透传等于给应用一个马上消失的 `.part` 文件。所以先把临时文件复制成
    /// 带原始文件名的稳定副本再投递；复制失败才退回透传（好过直接报错丢文件）。
    fn deliver_dropped_file_to_window_named(
        &self,
        window_id: u32,
        x: f32,
        y: f32,
        temp_path: &Path,
        original_filename: &str,
    ) -> Result<(), String> {
        let hwnd = hwnd_from_id(window_id);
        if window_id == 0 || !unsafe { IsWindow(hwnd) }.as_bool() {
            return Err("目标窗口已关闭".into());
        }
        let stable = stable_drop_copy(temp_path, original_filename).unwrap_or_else(|err| {
            tracing::warn!("[window-mode] 拖放副本复制失败（退回临时路径）：{err}");
            temp_path.to_path_buf()
        });
        post_dropfiles(hwnd, x.round() as i32, y.round() as i32, &stable)
    }
}

/// 把 `.part` 临时文件复制成带原始文件名的稳定副本，返回副本路径。
///
/// 副本落在 `%TEMP%\RabbitControl\WindowDrops\`，重名按 `-2`、`-3` 依次避让；目标应用
/// 读走后留在原地，随系统清理临时目录统一回收（`.part` 临时文件由 core 的 worker 删除）。
fn stable_drop_copy(temp_path: &Path, original_filename: &str) -> std::io::Result<PathBuf> {
    // 只取文件名成分：剥掉调用方可能携带的任何路径分隔，防止把副本写去别处
    let safe = Path::new(original_filename)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("dropped-file");
    let base_dir = std::env::temp_dir()
        .join("RabbitControl")
        .join("WindowDrops");
    std::fs::create_dir_all(&base_dir)?;
    let mut dest = None;
    for suffix in 0..1000u32 {
        let name = if suffix == 0 {
            safe.to_string()
        } else {
            let stem = Path::new(safe)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(safe);
            match Path::new(safe).extension().and_then(|s| s.to_str()) {
                Some(ext) => format!("{stem}-{suffix}.{ext}"),
                None => format!("{safe}-{suffix}"),
            }
        };
        let path = base_dir.join(name);
        if !path.exists() {
            dest = Some(path);
            break;
        }
    }
    let Some(dest) = dest else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "拖放副本重名过多",
        ));
    };
    std::fs::copy(temp_path, &dest)?;
    Ok(dest)
}

/// 向目标窗口投递一条 `WM_DROPFILES`（`DROPFILES` 结构携带单条文件路径）。
fn post_dropfiles(hwnd: HWND, x: i32, y: i32, file_path: &Path) -> Result<(), String> {
    let path_str = file_path
        .to_str()
        .ok_or_else(|| "拖放文件路径包含非 UTF-8 字符".to_string())?;
    // DROPFILES 的路径列表以双 `\0` 结尾
    let wide: Vec<u16> = path_str
        .encode_utf16()
        .chain(std::iter::once(0))
        .chain(std::iter::once(0))
        .collect();
    let header_size = size_of::<DROPFILES>();
    let total_bytes = header_size + wide.len() * size_of::<u16>();
    let hglobal: HGLOBAL = unsafe { GlobalAlloc(GHND, total_bytes) }
        .map_err(|e| format!("GlobalAlloc 分配 DROPFILES 失败：{e}"))?;

    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        let _ = unsafe { GlobalFree(hglobal) };
        return Err("GlobalLock 失败".into());
    }
    unsafe {
        let header = ptr.cast::<DROPFILES>();
        *header = DROPFILES {
            pFiles: header_size as u32,
            pt: POINT { x, y },
            fNC: false.into(),
            fWide: true.into(),
        };
        let dst = ptr.cast::<u8>().add(header_size).cast::<u16>();
        std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
        let _ = GlobalUnlock(hglobal);
    }

    if let Err(err) =
        unsafe { PostMessageW(hwnd, WM_DROPFILES, WPARAM(hglobal.0 as usize), LPARAM(0)) }
    {
        let _ = unsafe { GlobalFree(hglobal) };
        return Err(format!("PostMessageW(WM_DROPFILES) 失败：{err}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win_window_hooks_reports_expected_capabilities() {
        let hooks = WinWindowPlatformHooks::new();
        let caps = hooks.capabilities();
        assert!(caps.supports_window_mode);
        assert_eq!(caps.max_window_streams, 4);
        assert!(caps.supports_unicode_text_input);
        assert!(caps.supports_app_audio);
        assert!(caps.supports_window_notifications);
        assert!(caps.supports_window_file_drop);
    }

    #[test]
    fn invalid_window_id_is_silent_on_close_and_input_router() {
        let hooks = WinWindowPlatformHooks::new();
        assert_eq!(hooks.close_window_safely(0), Ok(false));
        assert!(hooks.focus_window(0).is_ok());
        assert!(hooks.resize_window(0, 800, 600, None, None).is_ok());

        let mut router = hooks
            .create_window_input_router()
            .expect("input router should construct");
        assert!(router
            .inject_window_input(0, rc_input::InputEvent::Sync)
            .is_ok());
        assert!(router.inject_window_unicode_text(0, "你好").is_ok());
    }
}
