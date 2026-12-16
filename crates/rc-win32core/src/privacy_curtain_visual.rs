//! 物理防窥隐私幕布纯视觉规格、渐变瓦片与等比缩放计算（零 `unsafe`）。
//!
//! 预设 ID、配色渐变与两行居中提示文案与 macOS `privacy_and_virtual.rs` 保持 1:1 对齐。

use std::sync::Arc;

pub(crate) const GRADIENT_TILE_SIZE: i32 = 128;
pub(crate) const CURTAIN_SUBTITLE: &str = "RabbitControl 正在进行远程控制，屏幕内容已受保护";

/// 单个物理防窥预设的视觉外观规格（与 macOS `tokens.css` 与 `privacy_and_virtual.rs` 对齐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CurtainPresetSpec {
    /// 规范化后的预设 ID（`"preset-1"`..`"preset-6"`）。
    pub id: &'static str,
    /// 135° 渐变左上起始色 `(r, g, b)`。
    pub start_rgb: (u8, u8, u8),
    /// 135° 渐变右下终止色 `(r, g, b)`。
    pub end_rgb: (u8, u8, u8),
    /// 第一行主标题文案（`black` 模式为空串）。
    pub title: &'static str,
}

/// 归一化防窥预设 ID（兼容 `"custom"` 与 `"preset-1"`..`"preset-6"`，非法/旧值统一回退 `"preset-1"`）。
pub fn normalize_privacy_preset(preset: &str) -> &'static str {
    match preset.trim() {
        "preset-2" => "preset-2",
        "preset-3" => "preset-3",
        "preset-4" => "preset-4",
        "preset-5" => "preset-5",
        "preset-6" => "preset-6",
        "custom" => "custom",
        _ => "preset-1",
    }
}

/// 根据模式与预设 ID 解析防窥背景渐变与主标题文案（与 macOS 1:1 一致）。
pub fn preset_spec(mode: &str, preset: &str) -> CurtainPresetSpec {
    if mode.trim() == "black" {
        return CurtainPresetSpec {
            id: "black",
            start_rgb: (0, 0, 0),
            end_rgb: (0, 0, 0),
            title: "",
        };
    }
    match normalize_privacy_preset(preset) {
        "preset-2" => CurtainPresetSpec {
            id: "preset-2",
            start_rgb: (0x17, 0x1C, 0x29),
            end_rgb: (0x27, 0x31, 0x4A),
            title: "深邃星空 · 远程隐私保护中",
        },
        "preset-3" => CurtainPresetSpec {
            id: "preset-3",
            start_rgb: (0x0F, 0x26, 0x21),
            end_rgb: (0x19, 0x45, 0x3B),
            title: "静谧森绿 · 远程隐私保护中",
        },
        "preset-4" => CurtainPresetSpec {
            id: "preset-4",
            start_rgb: (0x24, 0x1A, 0x38),
            end_rgb: (0x3D, 0x2A, 0x63),
            title: "极光紫夜 · 远程隐私保护中",
        },
        "preset-5" => CurtainPresetSpec {
            id: "preset-5",
            start_rgb: (0x21, 0x21, 0x24),
            end_rgb: (0x36, 0x36, 0x3B),
            title: "极简石墨 · 远程隐私保护中",
        },
        "preset-6" => CurtainPresetSpec {
            id: "preset-6",
            start_rgb: (0x05, 0x05, 0x08),
            end_rgb: (0x14, 0x14, 0x18),
            title: "纯黑防窥 · 远程隐私保护中",
        },
        _ => CurtainPresetSpec {
            id: "preset-1",
            start_rgb: (0x12, 0x24, 0x47),
            end_rgb: (0x1D, 0x3C, 0x78),
            title: "守护深蓝 · 远程隐私保护中",
        },
    }
}

/// 兼容旧签名：返回 `(主底色 RGB, 主标题文案)`。
pub fn preset_appearance(mode: &str, preset: &str) -> ((u8, u8, u8), &'static str) {
    let spec = preset_spec(mode, preset);
    (spec.start_rgb, spec.title)
}

/// 纯函数：计算在 `(dst_w, dst_h)` 画布内保持原始宽高比完整居中展示 `(img_w, img_h)` 的目标矩形 `(x, y, w, h)`
/// （对齐 macOS `NSImageScaleProportionallyUpOrDown`）。
pub(crate) fn compute_contain_rect(
    dst_w: i32,
    dst_h: i32,
    img_w: u32,
    img_h: u32,
) -> Option<(i32, i32, i32, i32)> {
    if dst_w <= 0 || dst_h <= 0 || img_w == 0 || img_h == 0 {
        return None;
    }
    let scale = (f64::from(dst_w) / f64::from(img_w)).min(f64::from(dst_h) / f64::from(img_h));
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let w = (f64::from(img_w) * scale)
        .round()
        .clamp(1.0, f64::from(dst_w)) as i32;
    let h = (f64::from(img_h) * scale)
        .round()
        .clamp(1.0, f64::from(dst_h)) as i32;
    let x = (dst_w - w) / 2;
    let y = (dst_h - h) / 2;
    Some((x, y, w, h))
}

/// 生成 `size × size` 的 135° 线性渐变 `32bpp BGRA` 离屏块（供 `StretchDIBits` 快速无闪烁铺满窗口）。
pub(crate) fn build_gradient_tile_bgra(
    size: usize,
    start_rgb: (u8, u8, u8),
    end_rgb: (u8, u8, u8),
) -> Vec<u8> {
    let mut buf = vec![0u8; size.saturating_mul(size).saturating_mul(4)];
    if size == 0 {
        return buf;
    }
    let denom = ((size - 1) * 2).max(1) as f32;
    for y in 0..size {
        for x in 0..size {
            let t = ((x + y) as f32 / denom).clamp(0.0, 1.0);
            let r = (f32::from(start_rgb.0) + (f32::from(end_rgb.0) - f32::from(start_rgb.0)) * t)
                .round()
                .clamp(0.0, 255.0) as u8;
            let g = (f32::from(start_rgb.1) + (f32::from(end_rgb.1) - f32::from(start_rgb.1)) * t)
                .round()
                .clamp(0.0, 255.0) as u8;
            let b = (f32::from(start_rgb.2) + (f32::from(end_rgb.2) - f32::from(start_rgb.2)) * t)
                .round()
                .clamp(0.0, 255.0) as u8;
            let idx = (y * size + x) * 4;
            buf[idx] = b;
            buf[idx + 1] = g;
            buf[idx + 2] = r;
            buf[idx + 3] = 255;
        }
    }
    buf
}

#[derive(Clone)]
pub(crate) struct CurtainVisual {
    pub(crate) mode: String,
    pub(crate) spec: CurtainPresetSpec,
    pub(crate) gradient_bgra: Arc<Vec<u8>>,
    pub(crate) custom_pbgra: Option<Arc<(u32, u32, Vec<u8>)>>,
}

impl CurtainVisual {
    pub(crate) fn from_params(
        mode: &str,
        preset: &str,
        custom_pbgra: Option<(u32, u32, Vec<u8>)>,
    ) -> Self {
        let norm_mode = if mode == "black" { "black" } else { "privacy" };
        let norm_preset = normalize_privacy_preset(preset);
        let eff_preset = if norm_preset == "custom" && custom_pbgra.is_none() {
            "preset-1"
        } else {
            norm_preset
        };
        let spec = preset_spec(norm_mode, eff_preset);
        let gradient_bgra = Arc::new(build_gradient_tile_bgra(
            GRADIENT_TILE_SIZE as usize,
            spec.start_rgb,
            spec.end_rgb,
        ));
        Self {
            mode: norm_mode.to_string(),
            spec,
            gradient_bgra,
            custom_pbgra: custom_pbgra.map(Arc::new),
        }
    }
}
