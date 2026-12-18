//! 虚拟显示器逻辑边界 → 物理像素边界输入注入适配器。

use rc_input::{InputEvent, InputInjector, KeyboardLockState};
use rc_types::Result;

/// 虚拟显示器逻辑边界 → 物理像素边界注入适配器（P0-2）。
///
/// `rabbitcontrol-core` 切屏到 2× HiDPI 虚拟显示器时会把逻辑尺寸（如 `1920×1080`）传给
/// `set_screen_bounds`；本适配器在每次 `set_screen_bounds` 时实时查询虚拟屏台账并还原为
/// 真实物理分辨率（如 `3840×2160`）后交给底层 `rc_input_win::InputBridge`，物理屏 100% 原样透传。
pub(crate) struct VirtualDisplayScaleInjector {
    inner: rc_input_win::InputBridge,
}

impl VirtualDisplayScaleInjector {
    pub(crate) fn new(inner: rc_input_win::InputBridge) -> Self {
        Self { inner }
    }
}

impl InputInjector for VirtualDisplayScaleInjector {
    fn inject(&mut self, events: &[InputEvent]) -> Result<()> {
        self.inner.inject(events)
    }

    fn set_screen_size(&mut self, w: u32, h: u32) {
        // 无头主机首块 2× 虚拟屏充当主屏（原点 0,0）时，同样实时还原物理分辨率边界。
        if let Some((phys_w, phys_h)) = rc_vdd_win::resolve_injector_physical_bounds(0.0, 0.0, w, h)
        {
            self.inner.set_screen_size(phys_w, phys_h);
        } else {
            self.inner.set_screen_size(w, h);
        }
    }

    fn set_screen_bounds(&mut self, origin_x: f64, origin_y: f64, w: u32, h: u32) {
        if let Some((phys_w, phys_h)) =
            rc_vdd_win::resolve_injector_physical_bounds(origin_x, origin_y, w, h)
        {
            tracing::debug!(
                origin_x,
                origin_y,
                logical_w = w,
                logical_h = h,
                phys_w,
                phys_h,
                "[rc-platform-win] 虚拟屏输入边界已实时校正为物理像素尺寸"
            );
            self.inner
                .set_screen_bounds(origin_x, origin_y, phys_w, phys_h);
        } else {
            self.inner.set_screen_bounds(origin_x, origin_y, w, h);
        }
    }

    fn inject_unicode_text(&mut self, text: &str) -> Result<()> {
        self.inner.inject_unicode_text(text)
    }

    fn sync_lock_state(
        &mut self,
        caps_lock: Option<bool>,
        num_lock: Option<bool>,
        scroll_lock: Option<bool>,
    ) -> Result<Option<KeyboardLockState>> {
        self.inner.sync_lock_state(caps_lock, num_lock, scroll_lock)
    }

    fn release_all_held(&mut self) -> Result<()> {
        self.inner.release_all_held()
    }
}
