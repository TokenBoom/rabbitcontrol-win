//! 解码纹理 → 双平面 SRV 的选路与世代 / 限频的纯逻辑，以及 Y/UV 分平面纹理对的 SRV 创建。
//!
//! NV12 单纹理走原路径；NVDEC 的分平面对（Y=`R8_UNORM`、UV=`R8G8_UNORM`）经
//! `rc_d3d11::planar_uv_of` 取同伴后各建一张视图，着色器不变（仍是 `[y_srv, uv_srv]`）。

use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D::D3D11_SRV_DIMENSION_TEXTURE2D;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11ShaderResourceView, ID3D11Texture2D, D3D11_SHADER_RESOURCE_VIEW_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM,
};

/// 缓存未命中时按纹理格式选出的路径。
pub(crate) enum SrvPlan<T> {
    /// 普通 NV12：同一纹理建 R8 / R8G8 两张视图。
    Nv12,
    /// 分平面 Y 纹理，带 UV 同伴。
    Planar(T),
    /// R8 纹理但同伴已不存在（旧环已作废）：过期帧，丢弃并沿用上一帧。
    Stale,
    /// 不支持的格式。
    Unsupported,
}

/// 格式 → 路径。`lookup` 仅在 R8 时才调用（它会取全局登记表锁）。
pub(crate) fn classify<T>(format: DXGI_FORMAT, lookup: impl FnOnce() -> Option<T>) -> SrvPlan<T> {
    if format == DXGI_FORMAT_NV12 {
        SrvPlan::Nv12
    } else if format == DXGI_FORMAT_R8_UNORM {
        match lookup() {
            Some(uv) => SrvPlan::Planar(uv),
            None => SrvPlan::Stale,
        }
    } else {
        SrvPlan::Unsupported
    }
}

/// 解码器世代变化判定（每个渲染器实例各持一份）。
pub(crate) struct EpochTracker {
    seen: u64,
}

impl EpochTracker {
    pub(crate) fn new(current: u64) -> Self {
        Self { seen: current }
    }

    /// 世代与上次不同则记下并返回 `true`。
    pub(crate) fn changed(&mut self, current: u64) -> bool {
        if current == self.seen {
            false
        } else {
            self.seen = current;
            true
        }
    }
}

/// 限频 warn：每个时间窗最多放行一次。
pub(crate) struct WarnLimiter {
    window: Duration,
    last: Option<Instant>,
}

impl WarnLimiter {
    pub(crate) fn new(window: Duration) -> Self {
        Self { window, last: None }
    }

    /// 现在是否允许输出一条 warn（允许则记录时间）。
    pub(crate) fn allow(&mut self, now: Instant) -> bool {
        match self.last {
            Some(prev) if now.saturating_duration_since(prev) < self.window => false,
            _ => {
                self.last = Some(now);
                true
            }
        }
    }
}

fn create_srv(
    device: &ID3D11Device,
    tex: &ID3D11Texture2D,
    format: DXGI_FORMAT,
) -> windows::core::Result<ID3D11ShaderResourceView> {
    let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let mut srv = None;
    // SAFETY: `tex` 与 `device` 均为存活的 COM 对象；`desc` / `srv` 在调用期间有效。
    unsafe { device.CreateShaderResourceView(tex, Some(&desc), Some(&mut srv)) }?;
    srv.ok_or_else(windows::core::Error::from_win32)
}

/// 分平面对的双视图：`[Y 纹理 R8_UNORM, UV 纹理 R8G8_UNORM]`。
pub(crate) fn planar_srvs(
    device: &ID3D11Device,
    y: &ID3D11Texture2D,
    uv: &ID3D11Texture2D,
) -> windows::core::Result<[ID3D11ShaderResourceView; 2]> {
    Ok([
        create_srv(device, y, DXGI_FORMAT_R8_UNORM)?,
        create_srv(device, uv, DXGI_FORMAT_R8G8_UNORM)?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    #[test]
    fn nv12_does_not_touch_registry() {
        let plan = classify::<u8>(DXGI_FORMAT_NV12, || panic!("NV12 不应查登记表"));
        assert!(matches!(plan, SrvPlan::Nv12));
    }

    #[test]
    fn r8_with_companion_is_planar() {
        let plan = classify(DXGI_FORMAT_R8_UNORM, || Some(7u8));
        assert!(matches!(plan, SrvPlan::Planar(7)));
    }

    #[test]
    fn r8_without_companion_is_stale() {
        let plan = classify::<u8>(DXGI_FORMAT_R8_UNORM, || None);
        assert!(matches!(plan, SrvPlan::Stale));
    }

    #[test]
    fn other_formats_unsupported_without_lookup() {
        let plan = classify::<u8>(DXGI_FORMAT_B8G8R8A8_UNORM, || panic!("不应查表"));
        assert!(matches!(plan, SrvPlan::Unsupported));
    }

    #[test]
    fn epoch_tracker_detects_change_once() {
        let mut t = EpochTracker::new(3);
        assert!(!t.changed(3));
        assert!(t.changed(4));
        assert!(!t.changed(4));
        assert!(t.changed(6));
    }

    #[test]
    fn warn_limiter_one_per_window() {
        let t0 = Instant::now();
        let mut l = WarnLimiter::new(Duration::from_secs(1));
        assert!(l.allow(t0));
        assert!(!l.allow(t0 + Duration::from_millis(999)));
        assert!(l.allow(t0 + Duration::from_secs(1)));
        assert!(!l.allow(t0 + Duration::from_millis(1500)));
        // 时钟回拨不放行
        assert!(!l.allow(t0));
    }
}
