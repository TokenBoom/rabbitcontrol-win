//! XAML `SwapChainPanel` 纯几何校验、逆缩放矩阵、D3D11 等比视口与统一指针归一化。

use windows::Win32::Graphics::Direct3D11::D3D11_VIEWPORT;
use windows::Win32::Graphics::Dxgi::DXGI_MATRIX_3X2_F;

/// D3D11 Feature Level 11_0 单边纹理尺寸上限（超出即拒绝进入 DXGI）。
pub const MAX_SURFACE_DIM: u32 = 16_384;

/// UI 线程一次读取到的面板原始采样（逻辑 DIP 宽高 + XAML 合成比例）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PanelSample {
    /// 面板逻辑宽度（DIP，`ActualWidth`）。
    pub logical_w: f64,
    /// 面板逻辑高度（DIP，`ActualHeight`）。
    pub logical_h: f64,
    /// 横向合成比例（`SwapChainPanel::CompositionScaleX`）。
    pub scale_x: f32,
    /// 纵向合成比例（`SwapChainPanel::CompositionScaleY`）。
    pub scale_y: f32,
}

/// 传给 `IDXGISwapChain2::SetMatrixTransform` 的逆缩放矩阵（只含主对角缩放项）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InverseScaleMatrix {
    /// `_11 = 1 / CompositionScaleX`。
    pub m11: f32,
    /// `_22 = 1 / CompositionScaleY`。
    pub m22: f32,
}

impl InverseScaleMatrix {
    /// 100% 缩放时的单位矩阵（显式恢复，避免从高 DPI 回到 100% 后残留旧缩放）。
    pub const IDENTITY: Self = Self { m11: 1.0, m22: 1.0 };

    /// 转换为 DXGI `DXGI_MATRIX_3X2_F`（其余四项固定为 0）。
    pub fn to_dxgi(self) -> DXGI_MATRIX_3X2_F {
        DXGI_MATRIX_3X2_F {
            _11: self.m11,
            _12: 0.0,
            _21: 0.0,
            _22: self.m22,
            _31: 0.0,
            _32: 0.0,
        }
    }

    /// 按比特精确比较两个逆矩阵是否一致（含 100% 单位矩阵核对）。
    pub fn bits_eq(self, other: Self) -> bool {
        self.m11.to_bits() == other.m11.to_bits() && self.m22.to_bits() == other.m22.to_bits()
    }
}

/// 经过双精度校验后的面板物理尺寸、合成比例与逆缩放矩阵（画面与输入唯一事实来源）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PanelGeometry {
    /// 交换链后台缓冲物理像素尺寸 `(宽, 高)`。
    pub physical_size: (u32, u32),
    /// 横向合成比例。
    pub scale_x: f32,
    /// 纵向合成比例。
    pub scale_y: f32,
    /// 补偿 XAML 合成缩放的逆矩阵。
    pub matrix: InverseScaleMatrix,
}

impl PanelGeometry {
    /// 校验原始面板采样并生成物理尺寸与逆矩阵；任何非有限、非正、非正规、零尺寸或超限输入均返回 `None`。
    pub fn from_sample(sample: PanelSample) -> Option<Self> {
        if !sample.logical_w.is_finite()
            || !sample.logical_h.is_finite()
            || !sample.scale_x.is_normal()
            || !sample.scale_y.is_normal()
            || sample.logical_w <= 0.0
            || sample.logical_h <= 0.0
            || sample.scale_x <= 0.0
            || sample.scale_y <= 0.0
        {
            return None;
        }
        let sx = f64::from(sample.scale_x);
        let sy = f64::from(sample.scale_y);
        let prod_w = sample.logical_w * sx;
        let prod_h = sample.logical_h * sy;
        if !prod_w.is_finite() || !prod_h.is_finite() {
            return None;
        }
        let rounded_w = prod_w.round();
        let rounded_h = prod_h.round();
        if rounded_w < 1.0
            || rounded_h < 1.0
            || rounded_w > f64::from(MAX_SURFACE_DIM)
            || rounded_h > f64::from(MAX_SURFACE_DIM)
        {
            return None;
        }
        let inv_x_64 = 1.0 / sx;
        let inv_y_64 = 1.0 / sy;
        if !inv_x_64.is_finite() || !inv_y_64.is_finite() {
            return None;
        }
        let m11 = inv_x_64 as f32;
        let m22 = inv_y_64 as f32;
        if !m11.is_normal() || !m22.is_normal() || m11 <= 0.0 || m22 <= 0.0 {
            return None;
        }
        Some(Self {
            physical_size: (rounded_w as u32, rounded_h as u32),
            scale_x: sample.scale_x,
            scale_y: sample.scale_y,
            matrix: InverseScaleMatrix { m11, m22 },
        })
    }

    /// 将面板相对 DIP 指针坐标换算到与交换链后台缓冲一致的物理像素坐标系。
    pub fn to_physical_point(self, x_dip: f64, y_dip: f64) -> Option<(f64, f64)> {
        if !x_dip.is_finite() || !y_dip.is_finite() {
            return None;
        }
        let px = x_dip * f64::from(self.scale_x);
        let py = y_dip * f64::from(self.scale_y);
        if !px.is_finite() || !py.is_finite() {
            return None;
        }
        Some((px, py))
    }

    /// 按物理尺寸与两轴比例比特核对两个几何样本是否完全一致。
    pub fn exact_eq(self, other: Self) -> bool {
        self.physical_size == other.physical_size
            && self.scale_x.to_bits() == other.scale_x.to_bits()
            && self.scale_y.to_bits() == other.scale_y.to_bits()
            && self.matrix.bits_eq(other.matrix)
    }
}

/// 等比居中（letterbox）D3D11 视口结果（纯数值，复用自原有 `RendererWin::viewport`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LetterboxViewport {
    /// 视口左上角 X（物理像素）。
    pub top_left_x: f32,
    /// 视口左上角 Y（物理像素）。
    pub top_left_y: f32,
    /// 视口宽度（物理像素）。
    pub width: f32,
    /// 视口高度（物理像素）。
    pub height: f32,
    /// 是否存在左右或上下黑边（决定是否需要清屏黑边）。
    pub has_letterbox: bool,
}

impl LetterboxViewport {
    /// 计算给定交换链物理尺寸与有效视频尺寸的等比居中视口。
    pub fn compute(swap_size: (u32, u32), video_size: (u32, u32)) -> Self {
        let (sw, sh) = swap_size;
        let (vw, vh) = if video_size.0 == 0 || video_size.1 == 0 {
            (sw, sh)
        } else {
            video_size
        };
        if sw == 0 || sh == 0 || vw == 0 || vh == 0 {
            return Self {
                top_left_x: 0.0,
                top_left_y: 0.0,
                width: 0.0,
                height: 0.0,
                has_letterbox: false,
            };
        }
        let scale = (sw as f32 / vw as f32).min(sh as f32 / vh as f32);
        let width = vw as f32 * scale;
        let height = vh as f32 * scale;
        let top_left_x = (sw as f32 - width) * 0.5;
        let top_left_y = (sh as f32 - height) * 0.5;
        let has_letterbox = top_left_x > 0.5
            || top_left_y > 0.5
            || width + 0.5 < sw as f32
            || height + 0.5 < sh as f32;
        Self {
            top_left_x,
            top_left_y,
            width,
            height,
            has_letterbox,
        }
    }

    /// 转换为 `D3D11_VIEWPORT`。
    pub fn to_d3d11(self) -> D3D11_VIEWPORT {
        D3D11_VIEWPORT {
            TopLeftX: self.top_left_x,
            TopLeftY: self.top_left_y,
            Width: self.width,
            Height: self.height,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }
    }
}

/// 统一几何下的面板指针归一化（扣除等比居中黑边并钳制到 `0..=65535`，与 `rc_client_core::input_bridge::fit_video_rect` 比特对齐）。
pub fn normalize_panel_pointer(
    x_dip: f64,
    y_dip: f64,
    geom: PanelGeometry,
    video_size: Option<(u32, u32)>,
) -> Option<(u16, u16)> {
    let (px, py) = geom.to_physical_point(x_dip, y_dip)?;
    let sw = f64::from(geom.physical_size.0);
    let sh = f64::from(geom.physical_size.1);
    if sw <= 0.0 || sh <= 0.0 {
        return None;
    }
    let (ox, oy, rw, rh) = match video_size {
        Some((vw, vh)) if vw > 0 && vh > 0 => {
            let stage_aspect = sw / sh;
            let video_aspect = f64::from(vw) / f64::from(vh);
            if stage_aspect > video_aspect {
                let fit_h = sh;
                let fit_w = (sh * video_aspect).min(sw);
                ((sw - fit_w) * 0.5, 0.0, fit_w, fit_h)
            } else {
                let fit_w = sw;
                let fit_h = (sw / video_aspect).min(sh);
                (0.0, (sh - fit_h) * 0.5, fit_w, fit_h)
            }
        }
        _ => (0.0, 0.0, sw, sh),
    };
    if rw <= 0.0 || rh <= 0.0 {
        return None;
    }
    let nx = ((px - ox) / rw).clamp(0.0, 1.0);
    let ny = ((py - oy) / rh).clamp(0.0, 1.0);
    Some((
        (nx * f64::from(u16::MAX)).round() as u16,
        (ny * f64::from(u16::MAX)).round() as u16,
    ))
}
