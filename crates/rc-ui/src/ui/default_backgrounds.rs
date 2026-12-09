//! 设备控制页预览台的内置默认背景图。
//!
//! 没有连接过、也没有壁纸截图的设备，预览台显示一张内置的风景图兜底
//! （对齐 UU 远程）；按设备码做确定性分配——同一台设备每次看到同一张，
//! 不同设备分散到不同图。
//!
//! 每张图有彩色 / 灰度两个版本：在线设备用彩色，离线设备用灰度——
//! 背景直接传达「这台设备不在线」。

/// 内置默认背景的彩色版（JPEG，宽 1280，压缩在 200KB 内）。
pub const COLOR: [&[u8]; 5] = [
    include_bytes!("assets/backgrounds/bg_1.jpg"),
    include_bytes!("assets/backgrounds/bg_2.jpg"),
    include_bytes!("assets/backgrounds/bg_3.jpg"),
    include_bytes!("assets/backgrounds/bg_4.jpg"),
    include_bytes!("assets/backgrounds/bg_5.jpg"),
];

/// 同一批图的灰度版（离线设备用）。
pub const GRAY: [&[u8]; 5] = [
    include_bytes!("assets/backgrounds/bg_1_gray.jpg"),
    include_bytes!("assets/backgrounds/bg_2_gray.jpg"),
    include_bytes!("assets/backgrounds/bg_3_gray.jpg"),
    include_bytes!("assets/backgrounds/bg_4_gray.jpg"),
    include_bytes!("assets/backgrounds/bg_5_gray.jpg"),
];

/// 按设备码选一张默认背景：同一设备稳定同一张；在线给彩色、离线给灰度。
pub fn default_background_for_device(device_id: &str, online: bool) -> &'static [u8] {
    let hash = device_id
        .bytes()
        .fold(0u64, |acc, b| (acc.wrapping_mul(31)).wrapping_add(b as u64));
    let set = if online { &COLOR } else { &GRAY };
    set[(hash % set.len() as u64) as usize]
}
