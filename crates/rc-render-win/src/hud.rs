//! 沉浸模式 D2D1 / DirectWrite 自绘 HUD 叠加层（共享后台缓冲，不破坏 Independent Flip）。

#![allow(unsafe_code)]

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{w, Interface};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Device, ID2D1DeviceContext, ID2D1Factory1, ID2D1SolidColorBrush,
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_FACTORY_TYPE_MULTI_THREADED, D2D1_ROUNDED_RECT, D2D1_UNIT_MODE_PIXELS,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_MEDIUM,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGISurface, IDXGISwapChain1};

#[derive(Debug, Clone)]
struct HudSnapshot {
    visible: bool,
    signal_bars: u8,
    rtt_ms: Option<u32>,
    fps: Option<u32>,
    toast: Option<(String, Instant)>,
    exit_hint_until: Option<Instant>,
    show_perf_bar: bool,
}

impl Default for HudSnapshot {
    fn default() -> Self {
        Self {
            visible: false,
            signal_bars: 3,
            rtt_ms: None,
            fps: None,
            toast: None,
            exit_hint_until: None,
            show_perf_bar: false,
        }
    }
}

/// 线程安全的沉浸模式 HUD 状态，供 UI 线程更新、渲染线程只读消费。
#[derive(Debug, Default)]
pub struct HudState {
    inner: Mutex<HudSnapshot>,
}

impl HudState {
    /// 创建默认隐藏的 HUD 状态。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置 HUD 是否可见（仅沉浸全屏模式开启）。
    pub fn set_visible(&self, visible: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.visible = visible;
            if !visible {
                guard.toast = None;
                guard.exit_hint_until = None;
            }
        }
    }

    /// 更新网络信号格数（0~3）、往返延迟（ms）与实测帧率。
    pub fn set_network_stats(&self, signal_bars: u8, rtt_ms: Option<u32>, fps: Option<u32>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.signal_bars = signal_bars.min(3);
            guard.rtt_ms = rtt_ms;
            guard.fps = fps;
        }
    }

    /// 开关顶部延迟与帧率显示。
    pub fn set_show_perf_bar(&self, show: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.show_perf_bar = show;
        }
    }

    /// 显示一条短时提示条，到期后自动消失。
    pub fn show_toast(&self, text: impl Into<String>, ttl: Duration) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.toast = Some((text.into(), Instant::now() + ttl));
        }
    }

    /// 显示进入全屏时的退出快捷键提示，到期后自动消失。
    pub fn show_exit_hint(&self, ttl: Duration) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.exit_hint_until = Some(Instant::now() + ttl);
        }
    }

    fn snapshot_at(&self, now: Instant) -> Option<HudSnapshot> {
        let mut guard = self.inner.lock().ok()?;
        if guard.toast.as_ref().is_some_and(|(_, exp)| *exp <= now) {
            guard.toast = None;
        }
        if guard.exit_hint_until.is_some_and(|exp| exp <= now) {
            guard.exit_hint_until = None;
        }
        if !guard.visible && guard.toast.is_none() && guard.exit_hint_until.is_none() {
            return None;
        }
        Some(guard.clone())
    }
}

struct D2dResources {
    dc: ID2D1DeviceContext,
    _d2d_device: ID2D1Device,
    _d2d_factory: ID2D1Factory1,
    _dwrite_factory: IDWriteFactory,
    text_format: IDWriteTextFormat,
    bg_brush: ID2D1SolidColorBrush,
    text_brush: ID2D1SolidColorBrush,
    bar_active_brush: ID2D1SolidColorBrush,
    bar_muted_brush: ID2D1SolidColorBrush,
}

/// 绑定在共享 D3D11 设备上的 D2D 自绘叠加层；初始化失败时优雅降级为空操作。
pub(crate) struct HudOverlay {
    res: Option<D2dResources>,
    init_attempted: bool,
}

impl HudOverlay {
    pub(crate) fn new() -> Self {
        Self {
            res: None,
            init_attempted: false,
        }
    }

    fn ensure_init(&mut self, device: &ID3D11Device) -> Option<&D2dResources> {
        if !self.init_attempted {
            self.init_attempted = true;
            match create_d2d_resources(device) {
                Ok(res) => self.res = Some(res),
                Err(err) => {
                    tracing::debug!("[hud] 初始化 D2D/DirectWrite 失败，跳过 HUD 绘制：{err}");
                }
            }
        }
        self.res.as_ref()
    }

    /// 将当前 HUD 叠加绘制到交换链当前后台缓冲上；无可见元素时直接返回。
    pub(crate) fn draw_onto_backbuffer(
        &mut self,
        device: &ID3D11Device,
        swapchain: &IDXGISwapChain1,
        swap_size: (u32, u32),
        state: &HudState,
    ) {
        let now = Instant::now();
        let Some(snap) = state.snapshot_at(now) else {
            return;
        };
        if swap_size.0 < 160 || swap_size.1 < 80 {
            return;
        }
        let Some(res) = self.ensure_init(device) else {
            return;
        };
        let Ok(surface) = (unsafe { swapchain.GetBuffer::<IDXGISurface>(0) }) else {
            return;
        };
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            colorContext: std::mem::ManuallyDrop::new(None),
        };
        let Ok(bitmap) = (unsafe { res.dc.CreateBitmapFromDxgiSurface(&surface, Some(&props)) })
        else {
            return;
        };

        unsafe {
            res.dc.SetTarget(&bitmap);
            res.dc.SetUnitMode(D2D1_UNIT_MODE_PIXELS);
            res.dc.BeginDraw();

            let width = swap_size.0 as f32;
            let mut cursor_y = 14.0f32;

            if snap.visible {
                let mut label = String::new();
                if snap.show_perf_bar {
                    if let Some(rtt) = snap.rtt_ms {
                        label.push_str(&format!("{rtt} ms"));
                    }
                    if let Some(fps) = snap.fps {
                        if !label.is_empty() {
                            label.push_str("  ·  ");
                        }
                        label.push_str(&format!("{fps} fps"));
                    }
                }
                if label.is_empty() {
                    label.push_str("Esc 退出全屏");
                }
                let pill_w = (label.chars().count() as f32 * 9.0 + 68.0).clamp(130.0, width - 32.0);
                let pill_h = 30.0f32;
                let left = (width - pill_w) * 0.5;
                let pill = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left,
                        top: cursor_y,
                        right: left + pill_w,
                        bottom: cursor_y + pill_h,
                    },
                    radiusX: 15.0,
                    radiusY: 15.0,
                };
                res.dc.FillRoundedRectangle(&pill, &res.bg_brush);

                // 绘制左侧 3 柱信号强度条。
                for i in 0..3u8 {
                    let bar_h = 5.0 + f32::from(i) * 4.0;
                    let bx = left + 14.0 + f32::from(i) * 6.0;
                    let by = cursor_y + pill_h - 8.0 - bar_h;
                    let rect = D2D_RECT_F {
                        left: bx,
                        top: by,
                        right: bx + 3.5,
                        bottom: cursor_y + pill_h - 8.0,
                    };
                    let brush = if i < snap.signal_bars {
                        &res.bar_active_brush
                    } else {
                        &res.bar_muted_brush
                    };
                    res.dc.FillRectangle(&rect, brush);
                }

                let text_rect = D2D_RECT_F {
                    left: left + 36.0,
                    top: cursor_y,
                    right: left + pill_w - 10.0,
                    bottom: cursor_y + pill_h,
                };
                draw_utf16(
                    &res.dc,
                    &label,
                    &res.text_format,
                    &text_rect,
                    &res.text_brush,
                );
                cursor_y += pill_h + 10.0;
            }

            let secondary = snap
                .toast
                .as_ref()
                .map(|(msg, _)| msg.as_str())
                .or_else(|| {
                    snap.exit_hint_until
                        .map(|_| "按 Esc 退出全屏  ·  Ctrl+Alt+Shift+G 切换相对鼠标")
                });
            if let Some(msg) = secondary {
                let box_w = (msg.chars().count() as f32 * 11.0 + 36.0).clamp(180.0, width - 32.0);
                let box_h = 32.0f32;
                let left = (width - box_w) * 0.5;
                let rect = D2D_RECT_F {
                    left,
                    top: cursor_y,
                    right: left + box_w,
                    bottom: cursor_y + box_h,
                };
                let pill = D2D1_ROUNDED_RECT {
                    rect,
                    radiusX: 10.0,
                    radiusY: 10.0,
                };
                res.dc.FillRoundedRectangle(&pill, &res.bg_brush);
                draw_utf16(&res.dc, msg, &res.text_format, &rect, &res.text_brush);
            }

            let _ = res.dc.EndDraw(None, None);
            // 绘制后立即解绑目标位图，确保 ResizeBuffers 时后台缓冲引用归零。
            res.dc.SetTarget(None);
        }
    }
}

unsafe fn draw_utf16(
    dc: &ID2D1DeviceContext,
    text: &str,
    format: &IDWriteTextFormat,
    rect: &D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
) {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    dc.DrawText(
        &utf16,
        format,
        rect,
        brush,
        D2D1_DRAW_TEXT_OPTIONS_CLIP,
        DWRITE_MEASURING_MODE_NATURAL,
    );
}

fn create_d2d_resources(device: &ID3D11Device) -> Result<D2dResources, String> {
    unsafe {
        let d2d_factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, None)
            .map_err(|e| format!("D2D1CreateFactory: {e}"))?;
        let dxgi_device: IDXGIDevice = device.cast().map_err(|e| e.to_string())?;
        let d2d_device = d2d_factory
            .CreateDevice(&dxgi_device)
            .map_err(|e| format!("CreateDevice: {e}"))?;
        let dc = d2d_device
            .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
            .map_err(|e| format!("CreateDeviceContext: {e}"))?;
        let dwrite_factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
            .map_err(|e| format!("DWriteCreateFactory: {e}"))?;
        let text_format = dwrite_factory
            .CreateTextFormat(
                w!("Microsoft YaHei UI"),
                None,
                DWRITE_FONT_WEIGHT_MEDIUM,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                13.0,
                w!("zh-CN"),
            )
            .map_err(|e| format!("CreateTextFormat: {e}"))?;
        let _ = text_format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
        let _ = text_format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);

        let bg_brush = dc
            .CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.08,
                    g: 0.09,
                    b: 0.12,
                    a: 0.78,
                },
                None,
            )
            .map_err(|e| e.to_string())?;
        let text_brush = dc
            .CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.96,
                    g: 0.97,
                    b: 0.99,
                    a: 0.96,
                },
                None,
            )
            .map_err(|e| e.to_string())?;
        let bar_active_brush = dc
            .CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.24,
                    g: 0.82,
                    b: 0.48,
                    a: 0.95,
                },
                None,
            )
            .map_err(|e| e.to_string())?;
        let bar_muted_brush = dc
            .CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.55,
                    g: 0.58,
                    b: 0.64,
                    a: 0.45,
                },
                None,
            )
            .map_err(|e| e.to_string())?;

        Ok(D2dResources {
            dc,
            _d2d_device: d2d_device,
            _d2d_factory: d2d_factory,
            _dwrite_factory: dwrite_factory,
            text_format,
            bg_brush,
            text_brush,
            bar_active_brush,
            bar_muted_brush,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hud_state_expires_toast_and_exit_hint() {
        let state = HudState::new();
        assert!(state.snapshot_at(Instant::now()).is_none());

        state.set_visible(true);
        state.set_network_stats(2, Some(12), Some(60));
        state.set_show_perf_bar(true);
        state.show_toast("已进入全屏", Duration::from_millis(20));
        state.show_exit_hint(Duration::from_millis(20));

        let now = Instant::now();
        let snap = state.snapshot_at(now).expect("应存在可见快照");
        assert_eq!(snap.signal_bars, 2);
        assert_eq!(snap.rtt_ms, Some(12));
        assert_eq!(snap.fps, Some(60));
        assert!(snap.toast.is_some());
        assert!(snap.exit_hint_until.is_some());

        let later = now + Duration::from_millis(50);
        let expired = state.snapshot_at(later).expect("主体 HUD 仍可见");
        assert!(expired.toast.is_none());
        assert!(expired.exit_hint_until.is_none());

        state.set_visible(false);
        assert!(state.snapshot_at(later).is_none());
    }
}
