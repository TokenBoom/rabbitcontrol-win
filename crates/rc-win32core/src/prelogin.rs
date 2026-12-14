//! 进程级登录前模式状态标志（零 `unsafe`、单调锁存）。
//!
//! 放在最底层 `rc-win32core` 供 `rc-platform-win`、`rc-capture-win`、`rc-input-win`
//! 与 `rc-host-win` 单向消费，避免上层 crate 之间产生 Cargo 循环依赖。

use std::sync::atomic::{AtomicBool, Ordering};

/// 当前进程是否运行在「重启后首次登录前（`Winlogon`）」受限代理模式。
///
/// 仅由 `rc-host-agent --prelogin` 在启动门禁通过后一次性置为 `true`，运行期单调不回退。
static PRELOGIN_MODE: AtomicBool = AtomicBool::new(false);

/// 将当前进程标记为登录前受限模式（单调锁存：一旦置为 `true` 不可清除）。
pub fn set_prelogin_mode() {
    PRELOGIN_MODE.store(true, Ordering::Release);
}

/// 当前进程是否处于登录前受限模式。
#[inline]
pub fn is_prelogin_mode() -> bool {
    PRELOGIN_MODE.load(Ordering::Acquire)
}
