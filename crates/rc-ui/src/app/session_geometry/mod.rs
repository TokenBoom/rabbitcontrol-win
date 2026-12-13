//! 会话舞台 UI 几何采样与单一同步通路（UI 线程唯一入口：一次读取 `ActualWidth/Height` 与 `CompositionScaleX/Y`）。
//!
//! 本模块严禁把 0 尺寸钳制为 1，也严禁使用主窗口 DPI 覆盖 `SwapChainPanel` 自身合成比例。

pub(crate) mod immersive;
pub(crate) mod sync;

use rc_render_win::panel::{PanelGeometry, PanelSample};
use windows::{
    core::Interface,
    UI::Xaml::{Controls::SwapChainPanel, FrameworkElement, UIElement, Visibility},
};

/// 一次从 `SwapChainPanel` 读取逻辑宽高与两轴合成比例并做双精度校验。
///
/// 面板隐藏、尚未完成布局或读到非有限/非正/超限值时返回 `None`。
pub(crate) fn sample_panel_geometry(panel: &SwapChainPanel) -> Option<PanelGeometry> {
    let ui: UIElement = panel.cast().ok()?;
    if ui.Visibility().ok()? != Visibility::Visible {
        return None;
    }
    let fe: FrameworkElement = panel.cast().ok()?;
    let logical_w = fe.ActualWidth().ok()?;
    let logical_h = fe.ActualHeight().ok()?;
    let scale_x = panel.CompositionScaleX().ok()?;
    let scale_y = panel.CompositionScaleY().ok()?;
    PanelGeometry::from_sample(PanelSample {
        logical_w,
        logical_h,
        scale_x,
        scale_y,
    })
}

/// 用最后确认的面板几何将 `GetCurrentPoint(&panel)` 的 DIP 坐标一次换算为远端归一化坐标。
///
/// 采样点与容器尺寸统一乘以面板各自轴的 `CompositionScaleX/Y` 后交给既有 `normalize_in_video`。
pub(crate) fn normalize_pointer_with_geometry(
    x_dip: f64,
    y_dip: f64,
    geom: PanelGeometry,
    video: Option<(u32, u32)>,
) -> Option<(u16, u16)> {
    let (px, py) = geom.to_physical_point(x_dip, y_dip)?;
    let (pw, ph) = geom.physical_size;
    if pw == 0 || ph == 0 {
        return None;
    }
    Some(crate::biz::session::normalize_in_video(
        px,
        py,
        f64::from(pw),
        f64::from(ph),
        video,
    ))
}

#[cfg(test)]
mod geometry_test;
