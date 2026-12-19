//! RabbitControl Windows 屏幕采集与显示器控制。
//!
//! # 采集路径
//!
//! - **DXGI Desktop Duplication**（主路径）：[`dxgi`] 模块。`IDXGIOutputDuplication` 的
//!   `AcquireNextFrame` 在屏幕无变化时阻塞到超时返回空——静止不出帧、CPU 占用趋零
//!   （铁律 2）；`DXGI_ERROR_ACCESS_LOST`（锁屏 / 分辨率切换 / 会话切换）映射为可恢复
//!   失效，重建后继续。建在哪个显示器上由 [`DxgiConfig::display`] 决定。
//! - **Windows Graphics Capture**（备选，未启用）：`Windows.Graphics.Capture`
//!   WinRT API，支持单窗口采集、HDR 与无侵入式捕获；帧池回调驱动。
//!
//! 采集产出的 NV12 纹理创建在 [`rc_d3d11::SharedDevice`] 共享设备上，
//! 以 `FrameTexture::D3D11` 不透明句柄交给编码器，全链路零拷贝。
//!
//! # 显示器
//!
//! 被控端会话需要的显示原语都在 [`displays`] 模块：在线显示器枚举（多显示器切换）、
//! 主显示器可用显示模式（控制端的分辨率档位）、主显示器物理 / 逻辑分辨率；另有
//! [`DisplayModeGuard`]（会话期间切换显示模式的守卫，见其文档）与 [`lock_screen_now`]。
//! unsafe 策略：crate 级 `deny(unsafe_code)`，FFI 边界模块（`dxgi` / `displays` /
//! `nv12_ring` / `probe`）定点 `allow` 并在模块头注明安全不变量。

#![deny(missing_docs)]
#![deny(unsafe_code)]

pub mod displays;
pub mod dxgi;
pub mod probe;
pub mod wgc;

mod cross_gpu;
mod csc;
mod dirty;
mod display_mode;
mod dxgi_recovery;
mod helper_client;
mod nv12_ring;

pub use display_mode::DisplayModeGuard;

pub use displays::{
    display_info_for, display_max_refresh_hz, display_native_resolution, list_main_display_modes,
    list_online_displays, main_display_backing_resolution, main_display_logical_resolution,
    DisplayModePreset, OnlineDisplay,
};
pub use dxgi::{
    conversion_gpu_ms, pointer_overlay_self_check, relay_self_check, still_snapshot_self_check,
    DxgiBackend,
};

use std::fmt;
use std::sync::Arc;

use rc_capture::CaptureBackend;
pub use rc_capture::DisplayInfo;
use rc_types::{Resolution, Result};

/// 窗口透明阴影裁剪后的逻辑内容子矩形（单位：逻辑点 pt，`width == 0 || height == 0` 表示清除裁剪）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WindowContentInsetRect {
    /// 内容区左上角相对窗口外框的 X 偏移（逻辑点）。
    pub x: f32,
    /// 内容区左上角相对窗口外框的 Y 偏移（逻辑点）。
    pub y: f32,
    /// 内容区逻辑宽度。
    pub width: f32,
    /// 内容区逻辑高度。
    pub height: f32,
}

/// 窗口内容区裁剪回调：`(window_id, content_rect)`。
pub type WindowContentInsetCallback = Arc<dyn Fn(u32, WindowContentInsetRect) + Send + Sync>;

/// DXGI 采集配置。
#[derive(Debug, Clone, Copy)]
pub struct DxgiConfig {
    /// 目标显示器 ID（`0` = 主显示器；其余见 [`displays`] 模块文档）。
    pub display: u32,
    /// 目标帧率。
    pub fps: u32,
    /// 期望采集分辨率（`None` = 显示器原生分辨率）。
    pub resolution: Option<Resolution>,
    /// 平台单调时钟原点（微秒），帧时间戳以此为零偏移基准。
    pub origin_us: Option<u64>,
    /// 把系统指针画进每一帧（控制端选「使用被控端鼠标」时的 `shows_cursor`）。关着时指针
    /// 不进画面，桌面不动、只有指针动的更新也不出帧（铁律 2）。
    pub shows_cursor: bool,
}

/// WGC 单窗口采集配置。
#[derive(Clone)]
pub struct WindowCaptureConfigWin {
    /// 目标窗口 `HWND`（低 32 位 / usize 转换值）。
    pub window_id: u32,
    /// 目标帧率。
    pub target_fps: u32,
    /// 最大输出长边像素。
    pub max_long_edge: u32,
    /// 主机单调时钟原点（微秒）。
    pub clock_origin_us: Option<u64>,
    /// 是否为浮动弹窗/菜单（`true` 时降低帧池深度以压低延迟与显存占用）。
    pub is_floating_popover: bool,
    /// 窗口层级（普通窗口为 `0`，弹窗/菜单为正值层级）。
    pub window_layer: i32,
    /// 可选 DWM 透明阴影裁剪内容区回调。
    pub on_content_inset: Option<WindowContentInsetCallback>,
}

impl fmt::Debug for WindowCaptureConfigWin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowCaptureConfigWin")
            .field("window_id", &self.window_id)
            .field("target_fps", &self.target_fps)
            .field("max_long_edge", &self.max_long_edge)
            .field("clock_origin_us", &self.clock_origin_us)
            .field("is_floating_popover", &self.is_floating_popover)
            .field("window_layer", &self.window_layer)
            .field("has_on_content_inset", &self.on_content_inset.is_some())
            .finish()
    }
}

/// 构造 WGC 单窗口采集后端。
pub fn new_window_backend(cfg: WindowCaptureConfigWin) -> Result<Box<dyn CaptureBackend>> {
    let backend = wgc::WgcWindowBackend::new(cfg)?;
    Ok(Box::new(backend))
}

/// 构造 DXGI 采集后端（duplication 立即建立，失败上抛由平台层降级）。
pub fn new_backend(cfg: DxgiConfig) -> Result<DxgiBackend> {
    let result = DxgiBackend::new(cfg);
    if let Err(err) = &result {
        tracing::error!("[capture] DXGI 采集后端初始化失败：{err}");
    }
    result
}

/// 包装为 trait 对象 + 后端标签（平台 provider 使用）。
pub fn new_backend_trait(cfg: DxgiConfig) -> Result<(Box<dyn CaptureBackend>, &'static str)> {
    let backend = new_backend(cfg)?;
    Ok((Box::new(backend), "dxgi"))
}

/// 立即锁定屏幕（控制端「锁定远端屏幕」）。
///
/// 调用返回时桌面未必已经锁上：请求交给系统后要等 Winlogon 切到锁屏桌面。锁上之后
/// 桌面复制不再出帧，core 的锁屏巡检（`is_screen_locked`）查到后告知控制端。
pub fn lock_screen_now() -> bool {
    rc_win32core::lock_workstation()
}

/// 主屏 [`DisplayInfo`] 快照（采集前协商用）。
pub fn main_display_info() -> Option<DisplayInfo> {
    let backing = main_display_backing_resolution()?;
    let logical = main_display_logical_resolution()?;
    let scale = if logical.width > 0 {
        backing.width as f32 / logical.width as f32
    } else {
        1.0
    };
    Some(DisplayInfo {
        id: rc_types::DisplayId(0),
        resolution: backing,
        scale,
        hdr: false,
    })
}

/// 主屏壁纸 JPEG 缩略图（等比缩放到 `max_width`×`max_height` 内，控制体积在 60 KiB 以内）。
///
/// 通过 Windows 系统壁纸路径读取文件并由 WIC 缩放与编码为 JPEG；若当前为纯色壁纸、文件不可读或
/// 体积超过协议上限则返回 `None`。
pub fn main_display_wallpaper_jpeg(max_width: u32, max_height: u32) -> Option<Vec<u8>> {
    const MAX_WALLPAPER_BYTES: usize = 60 * 1024;
    const TARGET_SOFT_BYTES: usize = 48 * 1024;

    if max_width == 0 || max_height == 0 {
        return None;
    }
    let path = rc_win32core::image::system_wallpaper_path()?;
    let mut jpeg = rc_win32core::image::scale_file_to_jpeg(&path, max_width, max_height)?;
    if jpeg.len() > TARGET_SOFT_BYTES {
        let retry_w = max_width.min(480);
        let retry_h = max_height.min(300);
        jpeg = rc_win32core::image::scale_file_to_jpeg(&path, retry_w, retry_h)?;
    }
    if jpeg.is_empty() || jpeg.len() > MAX_WALLPAPER_BYTES {
        return None;
    }
    Some(jpeg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_helpers_do_not_panic() {
        // 真实显示器环境返回 Some；CI 无头环境允许 None
        let _ = main_display_backing_resolution();
        let _ = main_display_logical_resolution();
        let _ = main_display_info();
        let modes = list_main_display_modes();
        let _ = modes.len();
    }
}
