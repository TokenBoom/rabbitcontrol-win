//! Windows 主显示器显示模式会话守卫（`EnumDisplaySettingsW` + `ChangeDisplaySettingsExW`）。
//!
//! - 通过 `CDS_FULLSCREEN` 做会话级临时切换（绝不写入注册表，注销/重启后系统亦自动回退）；
//! - 保留原始 `DEVMODEW`（含色深、刷新率、缩放方式与屏幕方向），切换时不动 `DM_POSITION`（保护多屏布局）；
//! - 优先匹配用户原始刷新率（避免在 60Hz 面板配置上强行跳到 144Hz 引发闪屏与 DXGI 重建）；
//! - 幂等短路：当前实时模式已与目标分辨率/色深/方向一致时跳过 `ChangeDisplaySettingsExW`；
//! - `restore()` 通过 `ChangeDisplaySettingsExW(dev, None, None, CDS_TYPE(0), None)` 干净退出
//!   `CDS_FULLSCREEN` 并还原注册表持久模式与多屏相对坐标；失败时不清除 `modified` 以便重试；
//! - 严格拒绝在登录前模式、锁屏/安全桌面或托管虚拟显示器上操作物理主屏模式。

#![allow(unsafe_code)] // Win32 GDI 显示模式枚举与切换 FFI 边界

use std::time::{Duration, Instant};

use rc_types::Resolution;
use windows::core::PCWSTR;
use windows::Win32::Graphics::Gdi::{
    ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_FULLSCREEN, CDS_TYPE, DEVMODEW,
    DEVMODE_FIELD_FLAGS, DISP_CHANGE_SUCCESSFUL, DM_BITSPERPEL, DM_DISPLAYFIXEDOUTPUT,
    DM_DISPLAYFREQUENCY, DM_DISPLAYORIENTATION, DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS,
    ENUM_DISPLAY_SETTINGS_MODE,
};

use crate::displays;

const MODE_SETTLE_TIMEOUT: Duration = Duration::from_millis(150);
const MODE_SETTLE_POLL: Duration = Duration::from_millis(10);

/// 用于离线单测的显示模式候选摘要。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ModeCandidate {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bpp: u32,
    pub(crate) refresh_hz: u32,
    pub(crate) orientation: u32,
    pub(crate) fixed_output: u32,
}

/// 从候选显示模式中选出最匹配目标尺寸的条目：
/// - 保持色深与屏幕旋转方向一致；
/// - 优先精确命中用户当前配置刷新率 `preferred_refresh_hz`，其次选不高于原刷新率的最高档，
///   避免强行拉高刷新率引发额外闪屏或超出线缆/面板预期。
pub(crate) fn select_best_mode_candidate(
    candidates: &[ModeCandidate],
    target_w: u32,
    target_h: u32,
    required_bpp: u32,
    required_orientation: u32,
    preferred_refresh_hz: u32,
    preferred_fixed_output: u32,
) -> Option<usize> {
    if target_w == 0 || target_h == 0 {
        return None;
    }
    let min_bpp = required_bpp.max(32);
    let mut best: Option<(usize, ModeCandidate)> = None;
    for (idx, &cand) in candidates.iter().enumerate() {
        if cand.width != target_w || cand.height != target_h {
            continue;
        }
        if cand.bpp < min_bpp || cand.orientation != required_orientation {
            continue;
        }
        let rank_of = |c: ModeCandidate| {
            let exact_hz = preferred_refresh_hz > 1 && c.refresh_hz == preferred_refresh_hz;
            let not_above_orig = preferred_refresh_hz > 1 && c.refresh_hz <= preferred_refresh_hz;
            (
                c.bpp == required_bpp,
                exact_hz,
                not_above_orig,
                c.refresh_hz,
                c.fixed_output == preferred_fixed_output,
            )
        };
        let replace = match best {
            None => true,
            Some((_, prev)) => rank_of(cand) > rank_of(prev),
        };
        if replace {
            best = Some((idx, cand));
        }
    }
    best.map(|(idx, _)| idx)
}

/// 判断实时当前显示模式是否已满足目标分辨率、色深与方向（可幂等短路，避免无意义闪屏与切刷）。
pub(crate) fn is_target_resolution_already_active(
    current: ModeCandidate,
    target_w: u32,
    target_h: u32,
    required_bpp: u32,
    required_orientation: u32,
) -> bool {
    current.width == target_w
        && current.height == target_h
        && current.bpp >= required_bpp.max(32)
        && current.orientation == required_orientation
}

fn mode_candidate_of(mode: &DEVMODEW) -> ModeCandidate {
    // SAFETY: `Anonymous1.Anonymous2` 为显示设备模式分支，`EnumDisplaySettingsW` 填充后所有字段均有效。
    let (orientation, fixed_output) = unsafe {
        (
            mode.Anonymous1.Anonymous2.dmDisplayOrientation.0,
            mode.Anonymous1.Anonymous2.dmDisplayFixedOutput.0,
        )
    };
    ModeCandidate {
        width: mode.dmPelsWidth,
        height: mode.dmPelsHeight,
        bpp: mode.dmBitsPerPel,
        refresh_hz: mode.dmDisplayFrequency,
        orientation,
        fixed_output,
    }
}

fn query_current_devmode(device_name_wide: &[u16]) -> Option<DEVMODEW> {
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let ok = unsafe {
        EnumDisplaySettingsW(
            PCWSTR(device_name_wide.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
        )
    };
    if !ok.as_bool() || mode.dmPelsWidth == 0 || mode.dmPelsHeight == 0 {
        return None;
    }
    Some(mode)
}

/// 构造仅变更分辨率 / 色深 / 刷新率（保留方向与缩放方式、清零驱动扩展字节、不动多屏坐标）的安全 `DEVMODEW`。
fn build_apply_devmode(source: &DEVMODEW) -> DEVMODEW {
    let mut apply = *source;
    apply.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
    apply.dmDriverExtra = 0;
    let mut fields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL;
    if apply.dmDisplayFrequency > 1 {
        fields |= DM_DISPLAYFREQUENCY;
    }
    if (source.dmFields & DM_DISPLAYORIENTATION) != DEVMODE_FIELD_FLAGS(0) {
        fields |= DM_DISPLAYORIENTATION;
    }
    if (source.dmFields & DM_DISPLAYFIXEDOUTPUT) != DEVMODE_FIELD_FLAGS(0) {
        fields |= DM_DISPLAYFIXEDOUTPUT;
    }
    apply.dmFields = fields;
    apply
}

/// 主显示器显示模式 RAII 会话守卫：被控期间将主物理显示器切换至目标分辨率，并在退出/Drop 时恢复原模式。
pub struct DisplayModeGuard {
    device_name: String,
    device_name_wide: Vec<u16>,
    original_mode: DEVMODEW,
    original_res: Resolution,
    modified: bool,
}

// SAFETY: `DisplayModeGuard` 仅包含纯值类型 `String`、`Vec<u16>`、`DEVMODEW`（纯 C 值结构体，无裸指针/句柄）、
// `Resolution` 与 `bool`，所有变更均经 `&mut self` 串行访问。
unsafe impl Send for DisplayModeGuard {}

impl DisplayModeGuard {
    /// 捕获当前主显示器的原始显示模式；登录前/锁屏/无头/虚拟主屏时返回 `None`。
    pub fn capture_current() -> Option<Self> {
        if rc_win32core::is_prelogin_mode()
            || rc_win32core::is_secure_desktop_or_locked()
            || displays::is_headless_no_dxgi_output()
        {
            return None;
        }
        let device_name = displays::primary_device_name()?;
        if rc_vdd_win::registry::get_by_device_name(&device_name).is_some() {
            return None;
        }
        let device_name_wide: Vec<u16> = device_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let original_mode = query_current_devmode(&device_name_wide)?;
        let original_res =
            Resolution::new(original_mode.dmPelsWidth, original_mode.dmPelsHeight).to_even();
        if original_res.width < 640 || original_res.height < 480 {
            return None;
        }
        Some(Self {
            device_name,
            device_name_wide,
            original_mode,
            original_res,
            modified: false,
        })
    }

    /// 捕获时记录的主显示器原始分辨率。
    pub fn original_resolution(&self) -> Resolution {
        self.original_res
    }

    /// 切换主显示器到匹配 `(target_w, target_h)` 的最佳物理模式（会话级临时切换 `CDS_FULLSCREEN`），
    /// 返回实际生效的分辨率。
    pub fn switch_to(
        &mut self,
        target_w: u32,
        target_h: u32,
    ) -> std::result::Result<Resolution, String> {
        if target_w < 640 || target_h < 480 {
            return Err(format!("目标分辨率过小，拒绝切换：{target_w}x{target_h}"));
        }
        if rc_win32core::is_prelogin_mode() || rc_win32core::is_secure_desktop_or_locked() {
            return Err("当前处于登录前或锁屏安全桌面，跳过物理显示模式切换".into());
        }
        if rc_vdd_win::registry::get_by_device_name(&self.device_name).is_some() {
            return Err("目标主显示器为托管虚拟显示器，跳过物理显示模式切换".into());
        }

        let orig_cand = mode_candidate_of(&self.original_mode);

        // 幂等短路：当前实时分辨率/色深/方向已与目标一致，无需闪屏也不得强行改动用户刷新率。
        if let Some(live) = query_current_devmode(&self.device_name_wide) {
            let live_cand = mode_candidate_of(&live);
            if is_target_resolution_already_active(
                live_cand,
                target_w,
                target_h,
                orig_cand.bpp,
                orig_cand.orientation,
            ) {
                return Ok(Resolution::new(live_cand.width, live_cand.height).to_even());
            }
        }

        // 若切回原始分辨率且此前做过临时切换，直接恢复原始模式并干净退出 `CDS_FULLSCREEN`。
        if self.modified && Resolution::new(target_w, target_h).to_even() == self.original_res {
            self.restore();
            if !self.modified {
                return Ok(self.original_res);
            }
        }

        let mut raw_modes = Vec::new();
        let mut candidates = Vec::new();
        let mut index = 0u32;
        loop {
            let mut mode = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let more = unsafe {
                EnumDisplaySettingsW(
                    PCWSTR(self.device_name_wide.as_ptr()),
                    ENUM_DISPLAY_SETTINGS_MODE(index),
                    &mut mode,
                )
            };
            if !more.as_bool() {
                break;
            }
            index += 1;
            candidates.push(mode_candidate_of(&mode));
            raw_modes.push(mode);
        }

        let best_idx = select_best_mode_candidate(
            &candidates,
            target_w,
            target_h,
            orig_cand.bpp,
            orig_cand.orientation,
            orig_cand.refresh_hz,
            orig_cand.fixed_output,
        )
        .ok_or_else(|| format!("未找到匹配 {target_w}x{target_h} 的可用物理显示模式"))?;

        let best_mode = raw_modes[best_idx];
        let best_cand = candidates[best_idx];
        let apply = build_apply_devmode(&best_mode);
        let status = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(self.device_name_wide.as_ptr()),
                Some(&apply),
                None,
                CDS_FULLSCREEN,
                None,
            )
        };
        if status != DISP_CHANGE_SUCCESSFUL {
            return Err(format!(
                "ChangeDisplaySettingsExW({target_w}x{target_h}) 失败：DISP_CHANGE({})",
                status.0
            ));
        }
        self.modified = true;

        // 轻量等待 DWM 完成新分辨率落盘，降低紧随其后的 DXGI `DuplicateOutput` 瞬态失效概率。
        let settle_deadline = Instant::now() + MODE_SETTLE_TIMEOUT;
        let mut actual = Resolution::new(best_cand.width, best_cand.height).to_even();
        loop {
            if let Some(live) = query_current_devmode(&self.device_name_wide) {
                let res = Resolution::new(live.dmPelsWidth, live.dmPelsHeight).to_even();
                actual = res;
                if res.width == best_cand.width && res.height == best_cand.height {
                    break;
                }
            }
            if Instant::now() >= settle_deadline {
                break;
            }
            std::thread::sleep(MODE_SETTLE_POLL);
        }
        Ok(actual)
    }

    /// 恢复为捕获时的原始显示模式并干净退出 `CDS_FULLSCREEN`（幂等；若因锁屏等原因恢复失败则保留标记以便重试）。
    pub fn restore(&mut self) {
        if !self.modified {
            return;
        }
        // Win32 规范：传 `None` + `CDS_TYPE(0)` 退出 `CDS_FULLSCREEN` 临时模式并还原注册表持久设置与多屏布局。
        let reset_status = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(self.device_name_wide.as_ptr()),
                None,
                None,
                CDS_TYPE(0),
                None,
            )
        };
        let reset_matches_orig = reset_status == DISP_CHANGE_SUCCESSFUL
            && query_current_devmode(&self.device_name_wide).is_some_and(|m| {
                Resolution::new(m.dmPelsWidth, m.dmPelsHeight).to_even() == self.original_res
            });
        if reset_matches_orig {
            self.modified = false;
            return;
        }

        // 若系统注册表默认模式与捕获时原始模式不一致，或 `None` 还原失败，则以 `CDS_TYPE(0)` 显式还原原始 `DEVMODEW`。
        let restore_mode = build_apply_devmode(&self.original_mode);
        let explicit_status = unsafe {
            ChangeDisplaySettingsExW(
                PCWSTR(self.device_name_wide.as_ptr()),
                Some(&restore_mode),
                None,
                CDS_TYPE(0),
                None,
            )
        };
        if explicit_status == DISP_CHANGE_SUCCESSFUL {
            self.modified = false;
        } else {
            tracing::warn!(
                reset = reset_status.0,
                explicit = explicit_status.0,
                "[displays] 恢复主显示器原始显示模式失败，保留 modified 状态以便后续重试"
            );
        }
    }
}

impl Drop for DisplayModeGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

#[cfg(test)]
#[path = "display_mode_tests.rs"]
mod tests;
