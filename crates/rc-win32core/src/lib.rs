//! RabbitControl Windows 系统基础层。
//!
//! 集中管理所有后端共用的 Win32 进程级设施，避免各 crate 各自重复初始化：
//!
//! - **COM 套间** [`ComApartment`]：WASAPI、Media Foundation、WGC、剪贴板
//!   监听都要求在正确初始化的 COM 套间内运行；用 RAII 守卫保证
//!   `CoInitializeEx`/`CoUninitialize` 配对。**已实现**。
//! - **MF 设施** [`mf`]：`MFStartup` 守卫与视频 MFT 枚举（探测/能力上报）。
//!   **已实现**。
//! - **消息窗口** [`MessageWindow`]：Windows 上大量系统事件（剪贴板变更
//!   `WM_CLIPBOARDUPDATE`、托盘回调、显示器拓扑变化 `WM_DISPLAYCHANGE`、
//!   会话锁屏 `WTS_SESSION_LOCK`）只通过窗口消息派发。本类型提供隐藏
//!   消息窗口与专用消息泵线程，各后端以订阅方式接入，而不是各自创建
//!   隐藏窗口。
//! - **线程 QoS** [`promote_current_thread_qos`]：采集/编码/渲染线程经
//!   MMCSS（`AvSetMmThreadCharacteristics`，"Pro Audio"/"Playback" 类别）
//!   注册，获得比普通优先级更稳定的调度延迟。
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
//!
//! # 当前状态
//!
//! [`ComApartment`]、[`mf`]、[`power`]、[`net`]、[`sysinfo`]、[`thread`]、[`cursor`] 已实现；
//! [`MessageWindow`] 与 MMCSS 线程 QoS（[`promote_current_thread_qos`]）仍是骨架占位。
//! unsafe 策略：crate 级 `deny(unsafe_code)`，FFI 边界模块
//! （`com`/`cursor`/`mf`/`power`/`net`/`sysinfo`）定点 `allow` 并在模块头注明安全不变量。

#![deny(missing_docs)]
#![deny(unsafe_code)]

pub mod auth_win;
mod com;
pub mod cursor;
pub mod image;
pub mod mf;
pub mod net;
pub mod net_monitor;
pub mod power;
pub mod privacy_curtain;
pub mod sysinfo;
pub mod thread;
pub mod timer;

pub use com::ApartmentModel;
pub use com::ComApartment;
pub use power::{
    display_is_asleep, lock_workstation, screen_is_locked, wake_display_if_asleep, PowerRequest,
};
pub use thread::{per_call_ms, thread_cpu_time, ThreadWork};
pub use timer::{enable_high_res_timer, HighResTimerGuard};

/// 宽字符（UTF-16）缓冲转 Rust 字符串，按首个 NUL 截断。
///
/// 供各探测/日志路径共用（DXGI/MF 描述字段都是固定长度宽字符数组）。
pub fn wide_to_string(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

/// 隐藏消息窗口与专用消息泵线程。
///
/// 后端通过订阅消息（剪贴板/显示变更/会话锁定）接入统一消息循环，
/// 避免每个后端各自创建隐藏窗口与线程。
///
/// TODO: 专用线程上 `CreateWindowExW`（`HWND_MESSAGE`）+ `GetMessageW` 泵；
/// 订阅表按消息 ID 分发；Drop 时 `PostMessageW(WM_CLOSE)` 并入线程。
pub struct MessageWindow;

/// 系统消息订阅句柄。Drop 自动退订。
pub struct Subscription;

impl MessageWindow {
    /// 创建消息窗口并启动消息泵线程（进程内幂等单例）。
    pub fn shared() -> std::result::Result<&'static MessageWindow, String> {
        // TODO: OnceLock 单例实现。
        Err("message window not yet implemented".into())
    }

    /// 订阅一类系统消息，回调在消息泵线程执行。
    pub fn subscribe(
        &self,
        _message_id: u32,
        _handler: Box<dyn Fn() + Send>,
    ) -> std::result::Result<Subscription, String> {
        Err("message subscription not yet implemented".into())
    }
}

/// 提升当前线程调度质量（MMCSS）。
///
/// 采集、编码、渲染线程在启动时调用一次即可。
/// TODO: `AvSetMmThreadCharacteristicsW("Pro Audio")`，句柄线程退出前
/// `AvRevertMmThreadCharacteristics`。
pub fn promote_current_thread_qos() {}

/// 主机单调时钟（微秒），采集帧时间戳与管线时钟的统一基准。
///
/// TODO: `QueryPerformanceCounter`/`QueryPerformanceFrequency`（启动时缓存
/// 频率倒数避免每次除法）。骨架期以进程内单调时钟代替。
pub fn host_time_us() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN.get_or_init(Instant::now).elapsed().as_micros() as u64
}
