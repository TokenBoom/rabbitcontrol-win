//! 设备控制页预览台的内置默认背景图。
//!
//! 没有连接过、也没有壁纸截图的设备，预览台显示一张内置的风景图兜底
//! （对齐 UU 远程）；按设备码做确定性分配——同一台设备每次看到同一张，
//! 不同设备分散到不同图。
//!
//! 离线状态不在这里表达：预览台统一的灰罩层（`P1OfflineTint`）盖在
//! 默认图与真实截图上，一套机制。

/// 内置默认背景（JPEG，宽 1280，压缩在 200KB 内）。
pub const DEFAULT_BACKGROUNDS: [&[u8]; 5] = [
    include_bytes!("assets/backgrounds/bg_1.jpg"),
    include_bytes!("assets/backgrounds/bg_2.jpg"),
    include_bytes!("assets/backgrounds/bg_3.jpg"),
    include_bytes!("assets/backgrounds/bg_4.jpg"),
    include_bytes!("assets/backgrounds/bg_5.jpg"),
];

/// 按设备码选一张默认背景：同一设备稳定同一张。
pub fn default_background_for_device(device_id: &str) -> &'static [u8] {
    let hash = device_id
        .bytes()
        .fold(0u64, |acc, b| (acc.wrapping_mul(31)).wrapping_add(b as u64));
    DEFAULT_BACKGROUNDS[(hash % DEFAULT_BACKGROUNDS.len() as u64) as usize]
}
