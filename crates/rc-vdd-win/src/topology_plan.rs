//! 虚拟屏拓扑排布、模式择优、双条件新屏识别与 DPI 步长计算的纯安全 Rust 逻辑。
//!
//! 全部函数零 Win32 FFI 依赖，便于跨平台确定性单元测试，彻底杜绝实机拓扑回归。

use crate::types::PARSEC_VDD_ADAPTER_STRING;

/// 一块已枚举的 GDI 显示输出摘要（用于插屏前后差集与双条件识别）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayDeviceSummary {
    /// GDI 设备名（如 `\\.\DISPLAY2`）。
    pub device_name: String,
    /// 适配器可读名（如 `"Parsec Virtual Display Adapter"`）。
    pub adapter_string: String,
    /// 当前是否已接入桌面（`DISPLAY_DEVICE_ATTACHED_TO_DESKTOP`）。
    pub attached: bool,
    /// 是否为主显示器（`DISPLAY_DEVICE_PRIMARY_DEVICE`）。
    pub is_primary: bool,
}

/// 一个候选显示模式（物理宽高与刷新率）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CandidateMode {
    /// 物理宽度（像素）。
    pub width: u32,
    /// 物理高度（像素）。
    pub height: u32,
    /// 刷新率（Hz）。
    pub refresh_hz: u32,
}

/// 虚拟屏目标模式择优结果（对应 macOS 两级回退梯队：先 2× HiDPI，失败再回退 1× 逻辑模式）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectedVirtualMode {
    /// 命中 2× HiDPI 物理模式（如 `3840×2160@60/120Hz`），后续需激活 200% DPI 缩放。
    HiDpi2x {
        /// 物理宽。
        physical_w: u32,
        /// 物理高。
        physical_h: u32,
        /// 选定刷新率（Hz）。
        refresh_hz: u32,
    },
    /// 命中 1× 逻辑模式（如 `1920×1080@60/120Hz`），使用 100% DPI 缩放。
    Logical1x {
        /// 物理/逻辑宽。
        width: u32,
        /// 物理/逻辑高。
        height: u32,
        /// 选定刷新率（Hz）。
        refresh_hz: u32,
    },
}

/// 判断适配器描述字符串是否归属 Parsec VDD（大小写不敏感）。
#[must_use]
pub fn is_parsec_vdd_adapter(adapter_string: &str) -> bool {
    let trimmed = adapter_string.trim();
    trimmed.eq_ignore_ascii_case(PARSEC_VDD_ADAPTER_STRING)
        || trimmed
            .to_ascii_lowercase()
            .contains("parsec virtual display")
}

/// 双条件 `AND` 识别刚插入的新虚拟屏（P0-3 防误认并发插入的物理显示器）：
/// 1. `adapter_string` 必须匹配 Parsec Virtual Display Adapter；
/// 2. 已接入桌面的候选：只要插屏前未处于 `attached == true` 状态即可立即命中；
/// 3. 未接入桌面的兜底候选：仅匹配插屏前**完全不存在**于 `before` 列表中的全新设备名，
///    严防误认插屏前已存在的断开态幽灵 Parsec 输出。
#[must_use]
pub fn detect_newly_added_vdd_device<'a>(
    before: &[DisplayDeviceSummary],
    after: &'a [DisplayDeviceSummary],
) -> Option<&'a DisplayDeviceSummary> {
    let was_attached_vdd = |name: &str| {
        before.iter().any(|b| {
            b.device_name.eq_ignore_ascii_case(name)
                && is_parsec_vdd_adapter(&b.adapter_string)
                && b.attached
        })
    };
    let was_listed_before = |name: &str| {
        before
            .iter()
            .any(|b| b.device_name.eq_ignore_ascii_case(name))
    };
    let mut unattached_fallback: Option<&'a DisplayDeviceSummary> = None;
    for cand in after {
        if !is_parsec_vdd_adapter(&cand.adapter_string) {
            continue;
        }
        if was_attached_vdd(&cand.device_name) {
            continue;
        }
        if cand.attached {
            return Some(cand);
        }
        if !was_listed_before(&cand.device_name) && unattached_fallback.is_none() {
            unattached_fallback = Some(cand);
        }
    }
    unattached_fallback
}

/// 从设备名 `\\.\DISPLAYn` 中提取正整数编号（与 `rc-capture-win::displays::display_number` 口径一致）。
#[must_use]
pub fn parse_display_number(device_name: &str) -> Option<u32> {
    let (_, num) = device_name.rsplit_once("DISPLAY")?;
    num.parse::<u32>().ok().filter(|&n| n > 0)
}

/// 按刷新率优先级在候选模式中择优匹配指定 `(target_w, target_h)`（P0-3 防因缺 120Hz 误降级回 1×）：
/// 1. 在 `60..=120Hz` 内取最高刷新率（有 120 选 120，无 120 稳选 60）；
/// 2. 若仅存在 `>120Hz`（如 144Hz），选最接近 120Hz 的较低一档；
/// 3. 若仅存在 `24..60Hz`，选最高一档。
#[must_use]
pub fn pick_best_refresh_for_size(
    candidates: &[CandidateMode],
    target_w: u32,
    target_h: u32,
) -> Option<u32> {
    let matching: Vec<u32> = candidates
        .iter()
        .filter(|m| {
            m.width == target_w && m.height == target_h && (24..=380).contains(&m.refresh_hz)
        })
        .map(|m| m.refresh_hz)
        .collect();
    if matching.is_empty() {
        return None;
    }
    if let Some(&best_sweet) = matching
        .iter()
        .filter(|&&hz| (60..=120).contains(&hz))
        .max()
    {
        return Some(best_sweet);
    }
    if let Some(&min_above) = matching.iter().filter(|&&hz| hz > 120).min() {
        return Some(min_above);
    }
    matching.into_iter().max()
}

/// 为请求的 `(logical_w, logical_h, hidpi)` 从驱动真实枚举的模式表中选择最佳目标模式：
/// - `hidpi == true`：先尝试 2× 物理尺寸 `((w*2).min(3840), (h*2).min(2160))`；若存在则返回 `HiDpi2x`；
///   若不存在则优雅回退 `Logical1x(w, h)`；
/// - `hidpi == false`：直接匹配 `Logical1x(w, h)`；
/// - 若精确尺寸均不存在，选宽高比最接近且面积最接近的可用模式兜底。
#[must_use]
pub fn select_virtual_display_mode(
    candidates: &[CandidateMode],
    logical_w: u32,
    logical_h: u32,
    hidpi: bool,
) -> Option<SelectedVirtualMode> {
    if hidpi {
        let phys_w = (logical_w.saturating_mul(2)).min(3840) & !1;
        let phys_h = (logical_h.saturating_mul(2)).min(2160) & !1;
        if phys_w > logical_w && phys_h > logical_h {
            if let Some(hz) = pick_best_refresh_for_size(candidates, phys_w, phys_h) {
                return Some(SelectedVirtualMode::HiDpi2x {
                    physical_w: phys_w,
                    physical_h: phys_h,
                    refresh_hz: hz,
                });
            }
        }
    }
    if let Some(hz) = pick_best_refresh_for_size(candidates, logical_w, logical_h) {
        return Some(SelectedVirtualMode::Logical1x {
            width: logical_w,
            height: logical_h,
            refresh_hz: hz,
        });
    }
    // 兜底：选与目标宽高比最接近的可用 1× 模式
    let target_aspect = f64::from(logical_w) / f64::from(logical_h.max(1));
    let best_dim = candidates
        .iter()
        .filter(|m| m.width >= 640 && m.height >= 480 && m.width <= 3840 && m.height <= 2160)
        .min_by(|a, b| {
            let da = (f64::from(a.width) / f64::from(a.height) - target_aspect).abs();
            let db = (f64::from(b.width) / f64::from(b.height) - target_aspect).abs();
            let area_a = a.width.abs_diff(logical_w) + a.height.abs_diff(logical_h);
            let area_b = b.width.abs_diff(logical_w) + b.height.abs_diff(logical_h);
            da.total_cmp(&db).then_with(|| area_a.cmp(&area_b))
        })?;
    let hz = pick_best_refresh_for_size(candidates, best_dim.width, best_dim.height)
        .unwrap_or(best_dim.refresh_hz.clamp(24, 240));
    Some(SelectedVirtualMode::Logical1x {
        width: best_dim.width,
        height: best_dim.height,
        refresh_hz: hz,
    })
}

/// Windows 系统标准 DPI 缩放阶梯表（与 `DISPLAYCONFIG_DEVICE_INFO_GET_DPI_SCALE` 索引步长 1:1 对应）。
pub const WINDOWS_DPI_SCALE_STEPS: &[u32] =
    &[100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

/// 根据 `GET_DPI_SCALE` 返回的 `(min_rel, max_rel)` 与目标缩放百分比（如 `200` 或 `100`），
/// 计算 `SET_DPI_SCALE` 所需的 `relativeScale` 偏移值（越界时返回 `None`，绝不传入非法索引）。
///
/// Windows `GET_DPI_SCALE` 约定：`min_rel <= 0 <= max_rel`，其中 `0` 对应系统推荐缩放档位，
/// `min_rel` 对应 `100%`（即推荐档位在 `WINDOWS_DPI_SCALE_STEPS` 中的下标为 `(-min_rel) as usize`）。
#[must_use]
pub fn compute_relative_dpi_scale(min_rel: i32, max_rel: i32, target_pct: u32) -> Option<i32> {
    if min_rel > 0 || max_rel < min_rel {
        return None;
    }
    let rec_idx = usize::try_from(-min_rel).ok()?;
    let target_idx = WINDOWS_DPI_SCALE_STEPS
        .iter()
        .position(|&pct| pct == target_pct)?;
    let rel = (target_idx as i32) - (rec_idx as i32);
    if (min_rel..=max_rel).contains(&rel) {
        Some(rel)
    } else {
        None
    }
}

/// 计算新扩展虚拟屏的放置原点 `(x, y)`：
/// - 若存在活跃物理/现有屏（`existing_rects` 非空），严格放置在最右侧 `(max_right, 0)`，绝不覆写主屏 `(0, 0)`；
/// - 若为无头物理机（`existing_rects` 为空），放置在 `(0, 0)` 作为主屏。
#[must_use]
pub fn compute_extended_display_origin(existing_rects: &[(i32, i32, u32, u32)]) -> (i32, i32) {
    if existing_rects.is_empty() {
        return (0, 0);
    }
    let max_right = existing_rects
        .iter()
        .map(|&(x, _, w, _)| x.saturating_add(i32::try_from(w).unwrap_or(i32::MAX)))
        .max()
        .unwrap_or(0);
    (max_right.max(0), 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_newly_added_vdd_ignores_concurrent_physical_monitor() {
        let before = vec![DisplayDeviceSummary {
            device_name: r"\\.\DISPLAY1".into(),
            adapter_string: "NVIDIA GeForce RTX 4080".into(),
            attached: true,
            is_primary: true,
        }];
        let after = vec![
            before[0].clone(),
            // 并发刚插上的物理 HDMI 屏
            DisplayDeviceSummary {
                device_name: r"\\.\DISPLAY2".into(),
                adapter_string: "NVIDIA GeForce RTX 4080".into(),
                attached: true,
                is_primary: false,
            },
            // 我们刚创建的 Parsec 虚拟屏
            DisplayDeviceSummary {
                device_name: r"\\.\DISPLAY3".into(),
                adapter_string: "Parsec Virtual Display Adapter".into(),
                attached: true,
                is_primary: false,
            },
        ];
        let found = detect_newly_added_vdd_device(&before, &after).expect("should find vdd");
        assert_eq!(found.device_name, r"\\.\DISPLAY3");
    }

    #[test]
    fn select_mode_prefers_4k_60_over_falling_back_to_1x_when_120_missing() {
        // Parsec VDD 默认表常见情形：4K 有 60/144/240，无 120；1080p 有 60/120
        let modes = vec![
            CandidateMode {
                width: 3840,
                height: 2160,
                refresh_hz: 60,
            },
            CandidateMode {
                width: 3840,
                height: 2160,
                refresh_hz: 144,
            },
            CandidateMode {
                width: 1920,
                height: 1080,
                refresh_hz: 120,
            },
            CandidateMode {
                width: 1920,
                height: 1080,
                refresh_hz: 60,
            },
        ];
        assert_eq!(
            select_virtual_display_mode(&modes, 1920, 1080, true),
            Some(SelectedVirtualMode::HiDpi2x {
                physical_w: 3840,
                physical_h: 2160,
                refresh_hz: 60,
            })
        );
        // 有 4K@120 时优先 120
        let mut with_120 = modes.clone();
        with_120.push(CandidateMode {
            width: 3840,
            height: 2160,
            refresh_hz: 120,
        });
        assert_eq!(
            select_virtual_display_mode(&with_120, 1920, 1080, true),
            Some(SelectedVirtualMode::HiDpi2x {
                physical_w: 3840,
                physical_h: 2160,
                refresh_hz: 120,
            })
        );
        // 1x 模式直接选 1080p@120
        assert_eq!(
            select_virtual_display_mode(&modes, 1920, 1080, false),
            Some(SelectedVirtualMode::Logical1x {
                width: 1920,
                height: 1080,
                refresh_hz: 120,
            })
        );
    }

    #[test]
    fn compute_relative_dpi_scale_maps_correctly() {
        // 4K 屏常见推荐 150%（index 2）：min_rel = -2 (100%), max_rel = +5 (350%)
        assert_eq!(compute_relative_dpi_scale(-2, 5, 200), Some(2));
        assert_eq!(compute_relative_dpi_scale(-2, 5, 100), Some(-2));
        // 若推荐就是 200%（index 4）：min_rel = -4, max_rel = +3
        assert_eq!(compute_relative_dpi_scale(-4, 3, 200), Some(0));
        // 1080p 屏推荐 100%（min_rel = 0, max_rel = 2 最高 150%）：200% 越界应返回 None
        assert_eq!(compute_relative_dpi_scale(0, 2, 200), None);
    }

    #[test]
    fn extended_origin_preserves_main_and_handles_headless() {
        assert_eq!(compute_extended_display_origin(&[]), (0, 0));
        assert_eq!(
            compute_extended_display_origin(&[(0, 0, 2560, 1440), (-1920, 0, 1920, 1080)]),
            (2560, 0)
        );
    }
}
