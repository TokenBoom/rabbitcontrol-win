//! RabbitControl Windows 系统基础层。
//!
//! 集中管理所有后端共用的 Win32 进程级设施，避免各 crate 各自重复初始化：
//!
//! - **COM 套间** [`ComApartment`]：WASAPI、Media Foundation、WGC、剪贴板
//!   监听都要求在正确初始化的 COM 套间内运行；用 RAII 守卫保证
//!   `CoInitializeEx`/`CoUninitialize` 配对。**已实现**。
//! - **MF 设施** [`mf`]：`MFStartup` 守卫与视频 MFT 枚举（探测/能力上报）。
//!   **已实现**。
//! - **线程 QoS** [`promote_current_thread_qos`] / [`promote_current_thread_audio`]：
//!   采集/编码/渲染与音频线程经 MMCSS（`AvSetMmThreadCharacteristics`，
//!   `"Games"` / `"Pro Audio"` 类别）注册，获得比普通优先级更稳定的调度延迟。**已实现**。
//! - **电源与桌面状态** [`power`]：[`PowerRequest`]（被控会话期间用
//!   `PowerSetRequest` 阻止系统休眠/关屏导致采集中断）、显示器熄屏状态与
//!   唤醒、锁屏查询与锁定桌面。**已实现**。
//! - **网络与硬件信息** [`net`] / [`sysinfo`]：系统代理、主网卡 MAC、CPU 型号、
//!   物理内存总量、操作系统版本。**已实现**。
//! - **线程耗时** [`thread`]：调用线程的 CPU 时间（判断一段活是不是真在显卡上跑）。
//!   **已实现**。
//! - **系统光标** [`cursor`]：此刻光标可不可见、图像是什么（被控端的两种鼠标模式都用，
//!   core v0.2.16）。**已实现**。
//! - **主机时钟** [`host_time_us`]：单调微秒时钟，采集帧时间戳与管线时钟的统一基准。
//! - **高精度定时器** [`timer`]：进程级 1ms 时钟分辨率与 [`precise_wait_until`]
//!   （高分辨率可等待定时器 + 短自旋对齐），消除 15.6ms 系统节拍抖动。**已实现**。
//! - **认证 / 隐私幕布 / 图标** [`auth_win`] / [`privacy_curtain`] / [`image`]：
//!   凭据令牌、物理屏遮挡与品牌图标的 Win32 边界。**已实现**。
//!
//! # 当前状态
//!
//! 全部模块已实现。unsafe 策略：crate 级 `deny(unsafe_code)`，FFI 边界模块
//! （`com`/`cursor`/`mf`/`power`/`net`/`net_monitor`/`sysinfo`/`timer`/`auth_win`/
//! `privacy_curtain`/`privacy_curtain_paint`）定点 `allow` 并在模块头注明安全不变量。

#![deny(missing_docs)]
#![deny(unsafe_code)]

pub mod auth_win;
mod com;
pub mod cursor;
pub mod desktop;
pub mod image;
pub mod job;
pub mod keyboard;
pub mod mf;
pub mod net;
pub mod net_monitor;
pub mod pe_version;
pub mod power;
pub mod prelogin;
pub mod privacy_curtain;
mod privacy_curtain_paint;
pub(crate) mod privacy_curtain_state;
pub(crate) mod privacy_curtain_visual;
mod qos;
pub mod sas;
pub mod session_probe;
pub mod sysinfo;
pub mod terminal_cred;
pub mod terminal_font_win;
pub mod thread;
pub mod timer;
pub mod token;
pub mod wintrust;

pub use com::ApartmentModel;
pub use com::ComApartment;
pub use power::{
    display_is_asleep, initiate_system_power_action, is_secure_desktop_or_locked,
    is_secure_desktop_or_locked_fresh, is_wts_session_locked, lock_workstation,
    register_wake_display_nudge, screen_is_locked, wake_display_if_asleep,
    wake_display_if_asleep_cancellable, PowerRequest, PowerThrottlingGuard,
};
pub use prelogin::{is_prelogin_mode, set_prelogin_mode};
pub use qos::{promote_current_thread_audio, promote_current_thread_qos};
pub use thread::{per_call_ms, thread_cpu_time, ThreadWork};
pub use timer::{enable_high_res_timer, precise_wait_until, HighResTimerGuard};

/// 宽字符（UTF-16）缓冲转 Rust 字符串，按首个 NUL 截断。
///
/// 供各探测/日志路径共用（DXGI/MF 描述字段都是固定长度宽字符数组）。
pub fn wide_to_string(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// 主机单调时钟（微秒），采集帧时间戳与管线时钟的统一基准。
pub fn host_time_us() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN.get_or_init(Instant::now).elapsed().as_micros() as u64
}
