//! RabbitControl Windows 伪终端（ConPTY）被控端实现。
//!
//! 通过 [`register`] 将 [`WinConPtyProvider`] 注入 `rc-tools` 的全局 PTY 提供者槽位，
//! 使 Windows 被控端支持跨平台远程终端（W3）会话：
//! - 严格安全门禁：登录前受限模式（`prelogin`）与 `LocalSystem` 服务令牌下绝对拒绝创建 Shell；
//! - 动态加载 `kernel32.dll` ConPTY 符号，避免在 Windows 10 < 1809 启动崩溃；
//! - 全程非阻塞读写（后台独立读/写线程 + 4 MiB 有界待写队列 + 128 KiB 有界读缓冲），
//!   绝不阻塞媒体采集/编码/输入热路径；
//! - 子进程挂起创建并纳入 `ChildJobGuard`（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`），
//!   析构时按防死锁有界序列回收整棵子进程树与句柄。

#![deny(missing_docs)]
#![deny(unsafe_code)]

mod conpty_api;
mod session;
mod shell;

use std::sync::Arc;

use rc_tools::{register_pty_provider, PtyProvider, PtySession};

/// Windows ConPTY 伪终端提供者。
#[derive(Debug, Default, Clone, Copy)]
pub struct WinConPtyProvider;

impl PtyProvider for WinConPtyProvider {
    fn spawn(&self, cols: u16, rows: u16) -> Result<Box<dyn PtySession>, String> {
        if rc_win32core::is_prelogin_mode() || rc_win32core::token::is_running_as_local_system() {
            return Err("登录前或系统服务模式下不支持远程终端，请先登录系统桌面".to_string());
        }
        let sess = session::WinConPtySession::spawn(cols, rows)?;
        Ok(Box::new(sess))
    }
}

/// 幂等向 `rc-tools` 注册 Windows ConPTY 后端（应在进程启动阶段由 `rc_platform_win::register_all` 调用）。
///
/// 双层纵深防御：在登录前受限模式或 `LocalSystem` 服务令牌下直接跳过注册（返回 `false`），
/// 同时 [`WinConPtyProvider::spawn`] 内部仍保留二次强校验。
pub fn register() -> bool {
    if rc_win32core::is_prelogin_mode() || rc_win32core::token::is_running_as_local_system() {
        return false;
    }
    register_pty_provider(Arc::new(WinConPtyProvider))
}
