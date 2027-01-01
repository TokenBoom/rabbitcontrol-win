//! RabbitControl Windows 后台被控进程（`rc-host-agent`）。
//!
//! # 双阶段职责（对齐 macOS 代理模式 + Windows 登录前无人值守）
//!
//! - **登录前受限模式（`--prelogin --session <S>`）**：由 Session 0 `rc-daemon` 以剥离特权
//!   `LocalSystem` 拉入活动控制台会话，纯无头运行，不碰 `%USERPROFILE%`，仅经 `rc-daemon` 单点取短期令牌；
//! - **登录后用户态常驻代理模式**：永久独占信令连接、被控服务、LAN 广播、托盘与审批小窗，
//!   永不向 `rc-ui` 让位（托盘打开/关闭/重启主界面对被控会话 **0 断线 0 重连**）。
//!
//! # 模块
//!
//! - [`engine`] / [`engine_events`]：双模式状态机、无锁激活预检与增量事件缓冲；
//! - [`prelogin`]：登录前无头受限代理入口与控制管道；
//! - [`tray`]：托盘图标与安全锁定联动菜单；
//! - [`approval_window`]：独立的连接审批小窗；
//! - [`ipc_server`]：8 并发跨权限命名管道服务；
//! - [`gui_probe`]：主界面原子拉起与激活；
//! - [`app`]：用户态 Win32 消息循环；
//! - [`diag`] / [`win`]：诊断日志与 Win32 小工具。

#![deny(missing_docs)]
#![allow(unsafe_code)] // 托盘 / 窗口 / 进程 FFI 边界

pub mod app;
pub mod approval_window;
pub mod daemon_cert_watcher;
pub mod diag;
pub mod engine;
pub mod engine_events;
pub mod gui_probe;
pub mod ipc_server;
pub mod power_window;
pub mod prelogin;
pub mod tray;
pub mod win;
