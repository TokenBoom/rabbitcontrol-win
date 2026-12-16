//! 虚拟显示器数据模型、驱动状态与协议常量。

use serde::{Deserialize, Serialize};

/// 单会话 / 单进程允许同时持有的最大虚拟显示器数量（严格对齐 macOS `MAX_VIRTUAL_DISPLAYS_PER_SESSION = 4`）。
pub const MAX_VIRTUAL_DISPLAYS: usize = 4;

/// 虚拟显示器允许请求的最小/最大逻辑宽高（像素/点，偶数对齐，对齐 macOS `privacy_and_virtual.rs`）。
pub const MIN_VIRTUAL_WIDTH: u32 = 640;
/// 虚拟显示器允许请求的最小逻辑高度。
pub const MIN_VIRTUAL_HEIGHT: u32 = 480;
/// 虚拟显示器允许请求的最大逻辑宽度。
pub const MAX_VIRTUAL_WIDTH: u32 = 3840;
/// 虚拟显示器允许请求的最大逻辑高度。
pub const MAX_VIRTUAL_HEIGHT: u32 = 2160;

/// Parsec Virtual Display Driver 适配器的 GDI 展示名称（双条件 AND 识别防误判物理屏）。
pub const PARSEC_VDD_ADAPTER_STRING: &str = "Parsec Virtual Display Adapter";

/// 虚拟显示器驱动的可用状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VddDriverState {
    /// 驱动已安装且控制通道就绪，可立即创建虚拟屏。
    Ready,
    /// 本机尚未安装虚拟显示器驱动。
    NotInstalled,
    /// 驱动已安装，但当前权限不足（常见于未安装后台服务的便携模式普通用户进程）。
    PermissionDenied,
    /// 驱动已安装，但疑似被第三方进程（如 Parsec 宿主）独占占用。
    BusyByOtherApp,
    /// 驱动已安装但接口打开失败或设备已禁用。
    Unavailable,
}

/// 驱动与运行时状态快照（供设置页卡片与控制面能力探测使用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VddStatusSnapshot {
    /// 当前驱动状态枚举。
    pub state: VddDriverState,
    /// 驱动后端名称（如 `"parsec-vdd"`）。
    pub backend: String,
    /// 驱动版本号字符串（如 `"0.45"`，未知时为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_version: Option<String>,
    /// 当前是否经由 `rc-daemon` Session 0 后台服务单点代理托管。
    #[serde(default)]
    pub via_daemon: bool,
    /// 本机是否已检测到虚拟显示器驱动已安装（与 `Unavailable` 中的瞬态管道异常区分，供设置页决定是否展示卸载入口）。
    #[serde(default)]
    pub driver_installed: bool,
    /// 当前由本服务/本进程托管的活跃虚拟屏数量。
    #[serde(default)]
    pub active_count: usize,
    /// 可读诊断说明（未就绪或错误时给前端展示引导文案）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl VddStatusSnapshot {
    /// 当前是否可直接创建虚拟显示器。
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.state == VddDriverState::Ready
    }
}

/// 已创建的单个虚拟显示器几何与身份快照。
#[derive(Debug, Clone, PartialEq)]
pub struct VirtualDisplayRecord {
    /// 平台显示器编号（取自 `\\.\DISPLAYn` 中的 `n`，与 `rc-capture-win::displays` 统一）。
    pub display_id: u32,
    /// 单调递增逻辑序号（用于展示名称 `"虚拟显示屏 {serial}"`）。
    pub serial: u32,
    /// 底层驱动分配的槽位索引（Parsec VDD `0..=15`）。
    pub driver_slot: u32,
    /// Windows GDI 设备名（如 `\\.\DISPLAY2`）。
    pub device_name: String,
    /// 可读展示名（如 `"虚拟显示屏 1"`）。
    pub name: String,
    /// 虚拟桌面坐标系原点 X（物理像素）。
    pub origin_x: f64,
    /// 虚拟桌面坐标系原点 Y（物理像素）。
    pub origin_y: f64,
    /// 实际生效物理帧缓冲宽度（像素，如 `3840`）。
    pub physical_width: u32,
    /// 实际生效物理帧缓冲高度（像素，如 `2160`）。
    pub physical_height: u32,
    /// 向 `core` 上报的逻辑宽度（`hidpi_effective == true` 时如 `1920`，否则等于 `physical_width`）。
    pub logical_width: u32,
    /// 向 `core` 上报的逻辑高度（`hidpi_effective == true` 时如 `1080`，否则等于 `physical_height`）。
    pub logical_height: u32,
    /// 是否实际成功激活 2× HiDPI（200% DPI 缩放且 `physical > logical`）。
    pub hidpi_effective: bool,
    /// 实际生效缩放百分比（如 `200` 或 `100`）。
    pub scale_pct: u32,
    /// 实际生效刷新率（Hz，如 `60` / `120`）。
    pub refresh_hz: u32,
    /// 是否为主显示器（无头物理机首块虚拟屏时可能为 `true`）。
    pub is_main: bool,
    /// 该槽位创建时是否经由 Session 0 `rc-daemon` 托管（销毁时严格按原通道拔除，防途中启服孤儿心跳）。
    pub via_daemon: bool,
}

impl VirtualDisplayRecord {
    /// 判断给定坐标原点与尺寸是否匹配本虚拟屏的逻辑边界，若命中且处于 HiDPI 则返回真实物理尺寸。
    #[must_use]
    pub fn resolve_physical_bounds_for_logical(
        &self,
        origin_x: f64,
        origin_y: f64,
        width: u32,
        height: u32,
    ) -> Option<(u32, u32)> {
        if !self.hidpi_effective
            || self.physical_width <= self.logical_width
            || self.physical_height <= self.logical_height
        {
            return None;
        }
        let ox_match = (origin_x - self.origin_x).abs() <= 2.0;
        let oy_match = (origin_y - self.origin_y).abs() <= 2.0;
        let w_match = width.abs_diff(self.logical_width) <= 2;
        let h_match = height.abs_diff(self.logical_height) <= 2;
        if ox_match && oy_match && w_match && h_match {
            Some((self.physical_width, self.physical_height))
        } else {
            None
        }
    }
}

/// 归一化虚拟显示器请求的宽高（钳制 `640..=3840` × `480..=2160` 并向下取偶数）。
#[must_use]
pub fn clamp_virtual_request_size(width: u32, height: u32) -> (u32, u32) {
    let w = width.clamp(MIN_VIRTUAL_WIDTH, MAX_VIRTUAL_WIDTH) & !1;
    let h = height.clamp(MIN_VIRTUAL_HEIGHT, MAX_VIRTUAL_HEIGHT) & !1;
    (w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_virtual_size_enforces_even_bounds() {
        assert_eq!(clamp_virtual_request_size(0, 0), (640, 480));
        assert_eq!(clamp_virtual_request_size(1921, 1081), (1920, 1080));
        assert_eq!(clamp_virtual_request_size(7680, 4320), (3840, 2160));
    }

    #[test]
    fn resolve_physical_bounds_matches_only_hidpi_logical() {
        let rec = VirtualDisplayRecord {
            display_id: 2,
            serial: 1,
            driver_slot: 0,
            device_name: r"\\.\DISPLAY2".to_string(),
            name: "虚拟显示屏 1".to_string(),
            origin_x: 1920.0,
            origin_y: 0.0,
            physical_width: 3840,
            physical_height: 2160,
            logical_width: 1920,
            logical_height: 1080,
            hidpi_effective: true,
            scale_pct: 200,
            refresh_hz: 60,
            is_main: false,
            via_daemon: false,
        };
        assert_eq!(
            rec.resolve_physical_bounds_for_logical(1920.0, 0.0, 1920, 1080),
            Some((3840, 2160))
        );
        // 若传入的已经是物理尺寸，不应重复映射
        assert_eq!(
            rec.resolve_physical_bounds_for_logical(1920.0, 0.0, 3840, 2160),
            None
        );
        // 原点不匹配（主屏 0,0）不命中
        assert_eq!(
            rec.resolve_physical_bounds_for_logical(0.0, 0.0, 1920, 1080),
            None
        );
    }
}
