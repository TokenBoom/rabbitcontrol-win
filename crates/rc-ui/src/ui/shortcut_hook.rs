//! Windows 低级系统快捷键拦截钩子（`WH_KEYBOARD_LL`），统一服务常规 `SessionWindow` 与沉浸全屏 `ImmersiveWindow`。
//!
//! ## 核心架构红线（零锁竞争 / 零阻塞 / 零卡键 / 零乱序）
//! - 回调 `ll_keyboard_proc` 在安装线程（UI 线程）同步执行，**全程零 `Mutex`、零跨 Win32 调用持 `RefCell` 借用**，
//!   仅读取原子状态与 `thread_local!` 纯状态机 [`ShortcutHookMachine`]，耗时百纳秒级（远低于 Windows `LowLevelHooksTimeout`）；
//! - **不变量 1（松键与连发优先配对）**：`LLKHF_UP` 与已吞键的自动连发 `KeyDown` 永远先于一切策略/焦点/浮层门控匹配已吞键表 `swallowed`；
//!   只要本钩子曾吞掉按下，后续连发与抬起绝不泄漏给本机 OS，彻底杜绝本机或远端永久卡键；
//! - **不变量 2（`try_swallow_down` 防 OS 卡键与有界容量）**：未被本钩子吞掉但 OS 异步键盘态已按下的键（切窗前就按住）一律放行；
//!   表满 `16` 项时拒绝吞新键；
//! - **不变量 3（`Win` 吞键期间全序转发 + 吞键修饰态折叠）**：只要 `swallowed` 中仍有转发态 `LWin`/`RWin`，后续所有组合键均由本钩子
//!   同一路径压入主 UI `Events` FIFO 队列，且所有已吞修饰键均折入 `mods` 参与热键判定；
//! - **不变量 4（延迟安全卸载与失败熔断）**：请求卸载时若仍有已吞物理键未抬起，先降级 `forward_up = false` 并置位延迟卸载标志，
//!   待最后一枚已吞键 `LLKHF_UP` 清空状态机后经 UI 事件在回调外执行 `UnhookWindowsHookEx`；安装失败自动熔断防高频重试风暴。

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};

use windows58::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows58::Win32::System::LibraryLoader::GetModuleHandleW;
use windows58::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_ESCAPE, VK_F4, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RCONTROL,
    VK_RMENU, VK_RSHIFT, VK_RWIN, VK_TAB,
};
use windows58::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetForegroundWindow, SetWindowsHookExW, UnhookWindowsHookEx, HHOOK,
    KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, LLKHF_EXTENDED, LLKHF_INJECTED, LLKHF_UP, WH_KEYBOARD_LL,
};

use crate::app::actions::{Event, Events, SessionKeyEvent};
use crate::app::held_input::{
    is_lock_key_scancode, is_modifier_scancode, normalize_win_scancode, shortcut_policy_snapshot,
    EXC_ALT_F4, EXC_ALT_TAB, EXC_CTRL_SHIFT_ESC, EXC_WIN_ANY_MASK,
};
use crate::app::session_pointer::InputTargetStamp;

/// 钩子最多同时跟踪的已吞按键数（满额时拒绝吞新键，防 `KeyUp` 丢失）。
pub(crate) const MAX_SWALLOWED_KEYS: usize = 16;

const VK_G: u16 = 0x47;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookTargetMode {
    SessionWindow,
    ImmersiveWindow,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AsyncModifierSnapshot {
    pub(crate) lctrl: bool,
    pub(crate) rctrl: bool,
    pub(crate) lshift: bool,
    pub(crate) rshift: bool,
    pub(crate) lalt: bool,
    pub(crate) ralt: bool,
    pub(crate) lwin: bool,
    pub(crate) rwin: bool,
}

impl AsyncModifierSnapshot {
    pub(crate) fn any_ctrl(self) -> bool {
        self.lctrl || self.rctrl
    }

    pub(crate) fn any_shift(self) -> bool {
        self.lshift || self.rshift
    }

    pub(crate) fn any_alt(self) -> bool {
        self.lalt || self.ralt
    }

    pub(crate) fn any_win(self) -> bool {
        self.lwin || self.rwin
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HookKeyInput {
    pub(crate) vk: u16,
    pub(crate) raw_scan: u16,
    pub(crate) is_extended: bool,
    pub(crate) pressed: bool,
    pub(crate) injected: bool,
    pub(crate) alt_down_flag: bool,
    pub(crate) target_mode: Option<HookTargetMode>,
    pub(crate) send_system_shortcuts: bool,
    pub(crate) exceptions_mask: u16,
    pub(crate) relative_lock_active: bool,
    pub(crate) key_already_down_async: bool,
    pub(crate) mods: AsyncModifierSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HookKeyEmit {
    pub(crate) vk: u16,
    pub(crate) scancode: u16,
    pub(crate) pressed: bool,
    pub(crate) was_key_down: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HookAction {
    SendKeys {
        mode: HookTargetMode,
        keys: Vec<HookKeyEmit>,
    },
    ToggleRelativeMouse(bool),
    ExitFullscreen,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HookDecision {
    pub(crate) swallow: bool,
    pub(crate) actions: Vec<HookAction>,
}

impl HookDecision {
    fn pass() -> Self {
        Self {
            swallow: false,
            actions: Vec::new(),
        }
    }

    fn swallow_only() -> Self {
        Self {
            swallow: true,
            actions: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SwallowedEntry {
    vk: u16,
    scancode: u16,
    mode: HookTargetMode,
    /// `true` 表示该键已转发远端，抬起时需补发配对 `KeyUp`；`false` 表示仅本地静默吞净（本地热键或已失焦降级）。
    forward_up: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SeededModEntry {
    vk: u16,
    scancode: u16,
    mode: HookTargetMode,
    /// 若该条由 `LLKHF_ALTDOWN` 兜底（未能区分左右 Alt）产生，则释放任一左右 Alt 时均可配对释放该条。
    any_alt_release: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwallowDownResult {
    /// 首次成功登记吞键。
    NewlySwallowed,
    /// OS 已看到按下（切窗前就按住）或容量已满：拒绝吞键，交由 OS 放行。
    Rejected,
}

/// 纯逻辑、零 Win32 依赖的系统快捷键钩子状态机（可完全离线确定性单测）。
#[derive(Debug, Default)]
pub(crate) struct ShortcutHookMachine {
    swallowed: Vec<SwallowedEntry>,
    /// 为 `Alt+Tab` / `Alt+F4` / `Ctrl+Shift+Esc` 等前置补种、但未吞掉本体的修饰键观测表：
    /// 抬起时放行 OS（不吞），同时向远端补发兜底 `KeyUp`（若窗口通道也发则由 `on_session_key` 去重）。
    observed_seeded_mods: Vec<SeededModEntry>,
    /// 最近在目标窗口观察到的左右 Alt VK（用于 `LLKHF_ALTDOWN` 异步竞态时准确还原左右 Alt）。
    last_alt_vk: Option<u16>,
}

impl ShortcutHookMachine {
    /// 失焦 / 浮层打开 / `release_pressed_input` 时调用：
    /// 不删除仍在物理按住的 `swallowed` 项，而是统一降级为 `forward_up = false`：
    /// 立即终止 `has_swallowed_win()` 组合键拦截，同时持续静默吞净剩余连发与最终 `LLKHF_UP`，
    /// 绝不向本机 Windows 泄漏 `LWin` 弹开始菜单或造成远端误重按。
    pub(crate) fn clear_remote_keys(&mut self) {
        for entry in &mut self.swallowed {
            entry.forward_up = false;
        }
        self.observed_seeded_mods.clear();
        self.last_alt_vk = None;
    }

    /// 彻底清空所有记录（本机锁屏 Secure Desktop / 真正卸载钩子调用）。
    pub(crate) fn clear_all(&mut self) {
        self.swallowed.clear();
        self.observed_seeded_mods.clear();
        self.last_alt_vk = None;
    }

    #[cfg(test)]
    pub(crate) fn swallowed_len(&self) -> usize {
        self.swallowed.len()
    }

    pub(crate) fn has_any_swallowed(&self) -> bool {
        !self.swallowed.is_empty()
    }

    pub(crate) fn has_swallowed_win(&self) -> bool {
        self.swallowed
            .iter()
            .any(|e| e.forward_up && is_win_vk(e.vk))
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.swallowed.is_empty()
            && self.observed_seeded_mods.is_empty()
            && self.last_alt_vk.is_none()
    }

    fn is_vk_swallowed(&self, vk: u16) -> bool {
        self.swallowed.iter().any(|e| e.vk == vk)
    }

    fn find_swallowed_pos(&self, vk: u16, scancode: u16) -> Option<usize> {
        self.swallowed.iter().position(|e| e.vk == vk).or_else(|| {
            if scancode != 0 {
                self.swallowed.iter().position(|e| e.scancode == scancode)
            } else {
                None
            }
        })
    }

    fn try_swallow_new_down(
        &mut self,
        vk: u16,
        scancode: u16,
        mode: HookTargetMode,
        forward_up: bool,
        key_already_down_async: bool,
    ) -> SwallowDownResult {
        // OS 已经记录该键按下（如切窗前按住）时绝不吞键，否则 OS 会永久卡键。
        if key_already_down_async {
            return SwallowDownResult::Rejected;
        }
        if self.swallowed.len() >= MAX_SWALLOWED_KEYS {
            return SwallowDownResult::Rejected;
        }
        self.swallowed.push(SwallowedEntry {
            vk,
            scancode,
            mode,
            forward_up,
        });
        SwallowDownResult::NewlySwallowed
    }

    fn seed_preheld_mods(
        &mut self,
        mode: HookTargetMode,
        mods: AsyncModifierSnapshot,
        seed_flags: (bool, bool, bool),
        fallback_alt_used: bool,
        out: &mut Vec<HookKeyEmit>,
    ) {
        let (include_ctrl, include_shift, include_alt) = seed_flags;
        let candidates: [(bool, u16, u16, bool); 6] = [
            (include_ctrl && mods.lctrl, VK_LCONTROL.0, 0x001D, false),
            (include_ctrl && mods.rctrl, VK_RCONTROL.0, 0xE01D, false),
            (include_shift && mods.lshift, VK_LSHIFT.0, 0x002A, false),
            (include_shift && mods.rshift, VK_RSHIFT.0, 0x0036, false),
            (
                include_alt && mods.lalt,
                VK_LMENU.0,
                0x0038,
                fallback_alt_used,
            ),
            (
                include_alt && mods.ralt,
                VK_RMENU.0,
                0xE038,
                fallback_alt_used,
            ),
        ];
        for (active, mod_vk, mod_sc, any_alt_release) in candidates {
            if !active || self.is_vk_swallowed(mod_vk) {
                continue;
            }
            if let Some(existing) = self
                .observed_seeded_mods
                .iter_mut()
                .find(|e| e.vk == mod_vk && e.mode == mode)
            {
                existing.any_alt_release |= any_alt_release;
            } else {
                self.observed_seeded_mods.push(SeededModEntry {
                    vk: mod_vk,
                    scancode: mod_sc,
                    mode,
                    any_alt_release,
                });
            }
            out.push(HookKeyEmit {
                vk: mod_vk,
                scancode: mod_sc,
                pressed: true,
                was_key_down: false,
            });
        }
    }

    /// 单步处理一次低级键盘事件。
    pub(crate) fn process_key(&mut self, input: HookKeyInput) -> HookDecision {
        // 忽略所有注入事件，防自激死循环。
        if input.injected {
            return HookDecision::pass();
        }

        let scancode = resolve_hook_scancode(input.vk, input.raw_scan, input.is_extended);

        // 不变量 1a：LLKHF_UP 永远先于一切焦点 / 浮层 / 策略门控匹配已吞键与前置补种修饰键。
        if !input.pressed {
            if (input.vk == VK_LMENU.0 || input.vk == VK_RMENU.0)
                && self.last_alt_vk == Some(input.vk)
            {
                self.last_alt_vk = None;
            }
            if let Some(pos) = self.find_swallowed_pos(input.vk, scancode) {
                let entry = self.swallowed.remove(pos);
                let mut actions = Vec::new();
                if entry.forward_up {
                    let emit_sc = if entry.scancode != 0 {
                        entry.scancode
                    } else {
                        scancode
                    };
                    actions.push(HookAction::SendKeys {
                        mode: entry.mode,
                        keys: vec![HookKeyEmit {
                            vk: entry.vk,
                            scancode: emit_sc,
                            pressed: false,
                            was_key_down: false,
                        }],
                    });
                }
                return HookDecision {
                    swallow: true,
                    actions,
                };
            }

            // 未吞掉但曾前置补种的修饰键抬起：优先精确匹配同 VK，再回落 any_alt_release；
            // 放行给 OS（不吞），同时补发一条远端兜底 KeyUp。
            let is_alt_vk = input.vk == VK_LMENU.0 || input.vk == VK_RMENU.0;
            let pos = self
                .observed_seeded_mods
                .iter()
                .position(|e| e.vk == input.vk)
                .or_else(|| {
                    if is_alt_vk {
                        self.observed_seeded_mods
                            .iter()
                            .position(|e| e.any_alt_release)
                    } else {
                        None
                    }
                });
            if let Some(pos) = pos {
                let entry = self.observed_seeded_mods.remove(pos);
                return HookDecision {
                    swallow: false,
                    actions: vec![HookAction::SendKeys {
                        mode: entry.mode,
                        keys: vec![HookKeyEmit {
                            vk: entry.vk,
                            scancode: entry.scancode,
                            pressed: false,
                            was_key_down: false,
                        }],
                    }],
                };
            }

            return HookDecision::pass();
        }

        // 不变量 1b：凡已存在于 `swallowed` 的按键，无论焦点、浮层、策略或修饰键是否中途变化，
        // 其自动连发 `KeyDown` 必须无条件继续吞掉（绝不向本机 OS 漏发 Down 后又吞掉 Up 导致本机永久卡键）。
        if let Some(pos) = self.find_swallowed_pos(input.vk, scancode) {
            let entry = self.swallowed[pos];
            if entry.forward_up
                && input.target_mode == Some(entry.mode)
                && input.send_system_shortcuts
                && !is_modifier_scancode(entry.scancode)
                && !is_lock_key_scancode(entry.scancode)
            {
                let emit_sc = if entry.scancode != 0 {
                    entry.scancode
                } else {
                    scancode
                };
                return HookDecision {
                    swallow: true,
                    actions: vec![HookAction::SendKeys {
                        mode: entry.mode,
                        keys: vec![HookKeyEmit {
                            vk: entry.vk,
                            scancode: emit_sc,
                            pressed: true,
                            was_key_down: true,
                        }],
                    }],
                };
            }
            return HookDecision::swallow_only();
        }

        let Some(mode) = input.target_mode else {
            return HookDecision::pass();
        };

        // 记录目标窗口内最近按下的左右 Alt，辅助 `LLKHF_ALTDOWN` 竞态兜底。
        if input.vk == VK_LMENU.0 || input.vk == VK_RMENU.0 {
            self.last_alt_vk = Some(input.vk);
        }

        // 合并实时异步修饰键与本钩子已吞转发态修饰键（防止 Win 后按 Shift/Ctrl/Alt 并先松 Win 时误判热键）。
        let mut mods = input.mods;
        for entry in &self.swallowed {
            if !entry.forward_up {
                continue;
            }
            match entry.vk {
                x if x == VK_LCONTROL.0 => mods.lctrl = true,
                x if x == VK_RCONTROL.0 => mods.rctrl = true,
                x if x == VK_LSHIFT.0 => mods.lshift = true,
                x if x == VK_RSHIFT.0 => mods.rshift = true,
                x if x == VK_LMENU.0 => mods.lalt = true,
                x if x == VK_RMENU.0 => mods.ralt = true,
                x if x == VK_LWIN.0 => mods.lwin = true,
                x if x == VK_RWIN.0 => mods.rwin = true,
                _ => {}
            }
        }
        let mut fallback_alt_used = false;
        if input.alt_down_flag && !mods.any_alt() {
            fallback_alt_used = true;
            if self.last_alt_vk == Some(VK_RMENU.0) {
                mods.ralt = true;
            } else {
                mods.lalt = true;
            }
        }

        let ctrl_down = mods.any_ctrl();
        let shift_down = mods.any_shift();
        let alt_down = mods.any_alt();
        let win_down = mods.any_win();

        // 1. 沉浸全屏本地热键（与 send_system_shortcuts 无关，且绝不劫持 Win+Esc / Ctrl+Shift+Esc / Alt+Esc）
        if mode == HookTargetMode::ImmersiveWindow {
            if ctrl_down && alt_down && shift_down && !win_down && input.vk == VK_G {
                return match self.try_swallow_new_down(
                    input.vk,
                    scancode,
                    mode,
                    false,
                    input.key_already_down_async,
                ) {
                    SwallowDownResult::NewlySwallowed => HookDecision {
                        swallow: true,
                        actions: vec![HookAction::ToggleRelativeMouse(!input.relative_lock_active)],
                    },
                    SwallowDownResult::Rejected => HookDecision::pass(),
                };
            }

            if input.vk == VK_ESCAPE.0 && !ctrl_down && !alt_down && !shift_down && !win_down {
                return match self.try_swallow_new_down(
                    input.vk,
                    scancode,
                    mode,
                    false,
                    input.key_already_down_async,
                ) {
                    SwallowDownResult::NewlySwallowed => {
                        let action = if input.relative_lock_active {
                            HookAction::ToggleRelativeMouse(false)
                        } else {
                            HookAction::ExitFullscreen
                        };
                        HookDecision {
                            swallow: true,
                            actions: vec![action],
                        }
                    }
                    SwallowDownResult::Rejected => HookDecision::pass(),
                };
            }
        }

        // 2. 远端系统快捷键转发（仅 send_system_shortcuts 开启时生效）
        if !input.send_system_shortcuts {
            return HookDecision::pass();
        }

        // 2a. LWin / RWin：仅当未勾选任何 Win+* 例外时吞键转发；勾选任意 Win+* 例外时整体放行本机 Windows。
        if is_win_vk(input.vk) {
            if (input.exceptions_mask & EXC_WIN_ANY_MASK) != 0 {
                return HookDecision::pass();
            }
            return self.swallow_and_emit_key(
                input.vk,
                scancode,
                mode,
                input.key_already_down_async,
                mods,
                (false, false, false),
                false,
            );
        }

        // 2b. 不变量 3：只要本钩子当前吞着 Win 键，后续所有组合键一律走同一 FIFO 全序转发。
        if self.has_swallowed_win() {
            return self.swallow_and_emit_key(
                input.vk,
                scancode,
                mode,
                input.key_already_down_async,
                mods,
                (true, true, true),
                fallback_alt_used,
            );
        }

        // 2c. Alt + Tab（含 Alt + Shift + Tab），未勾选 alt+tab 例外时拦截转发。
        if alt_down
            && !ctrl_down
            && !win_down
            && input.vk == VK_TAB.0
            && (input.exceptions_mask & EXC_ALT_TAB) == 0
        {
            return self.swallow_and_emit_key(
                input.vk,
                scancode,
                mode,
                input.key_already_down_async,
                mods,
                (false, true, true),
                fallback_alt_used,
            );
        }

        // 2d. Alt + Esc（窗口循环切换）。
        if alt_down && !ctrl_down && !win_down && input.vk == VK_ESCAPE.0 {
            return self.swallow_and_emit_key(
                input.vk,
                scancode,
                mode,
                input.key_already_down_async,
                mods,
                (false, true, true),
                fallback_alt_used,
            );
        }

        // 2e. 纯 Alt + F4（不误伤 Ctrl+Alt+F4 / Shift+Alt+F4），未勾选 alt+f4 例外时拦截转发。
        if alt_down
            && !ctrl_down
            && !shift_down
            && !win_down
            && input.vk == VK_F4.0
            && (input.exceptions_mask & EXC_ALT_F4) == 0
        {
            return self.swallow_and_emit_key(
                input.vk,
                scancode,
                mode,
                input.key_already_down_async,
                mods,
                (false, false, true),
                fallback_alt_used,
            );
        }

        // 2f. Ctrl + Esc（系统开始菜单热键）。
        if ctrl_down && !alt_down && !shift_down && !win_down && input.vk == VK_ESCAPE.0 {
            return self.swallow_and_emit_key(
                input.vk,
                scancode,
                mode,
                input.key_already_down_async,
                mods,
                (true, false, false),
                false,
            );
        }

        // 2g. Ctrl + Shift + Esc（任务管理器），未勾选 ctrl+shift+escape 例外时拦截转发。
        if ctrl_down
            && shift_down
            && !alt_down
            && !win_down
            && input.vk == VK_ESCAPE.0
            && (input.exceptions_mask & EXC_CTRL_SHIFT_ESC) == 0
        {
            return self.swallow_and_emit_key(
                input.vk,
                scancode,
                mode,
                input.key_already_down_async,
                mods,
                (true, true, false),
                false,
            );
        }

        HookDecision::pass()
    }

    #[allow(clippy::too_many_arguments)]
    fn swallow_and_emit_key(
        &mut self,
        vk: u16,
        scancode: u16,
        mode: HookTargetMode,
        key_already_down_async: bool,
        mods: AsyncModifierSnapshot,
        seed_flags: (bool, bool, bool),
        fallback_alt_used: bool,
    ) -> HookDecision {
        match self.try_swallow_new_down(vk, scancode, mode, true, key_already_down_async) {
            SwallowDownResult::NewlySwallowed => {
                let mut keys = Vec::with_capacity(4);
                self.seed_preheld_mods(mode, mods, seed_flags, fallback_alt_used, &mut keys);
                keys.push(HookKeyEmit {
                    vk,
                    scancode,
                    pressed: true,
                    was_key_down: false,
                });
                HookDecision {
                    swallow: true,
                    actions: vec![HookAction::SendKeys { mode, keys }],
                }
            }
            SwallowDownResult::Rejected => HookDecision::pass(),
        }
    }
}

fn is_win_vk(vk: u16) -> bool {
    vk == VK_LWIN.0 || vk == VK_RWIN.0
}

fn resolve_hook_scancode(vk: u16, raw_scan: u16, is_extended: bool) -> u16 {
    let sc = normalize_win_scancode(vk, raw_scan, is_extended);
    if sc != 0 {
        return sc;
    }
    match vk {
        x if x == VK_TAB.0 => 0x000F,
        x if x == VK_ESCAPE.0 => 0x0001,
        x if x == VK_F4.0 => 0x003E,
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// 无锁原子目标与 UI 线程全局实例（回调全程零 Mutex）
// ---------------------------------------------------------------------------

static HOOK_HANDLE: AtomicIsize = AtomicIsize::new(0);
static HOOK_INSTALL_FAILED: AtomicBool = AtomicBool::new(false);
static DEFERRED_UNINSTALL: AtomicBool = AtomicBool::new(false);
static TARGET_SESSION_HWND: AtomicIsize = AtomicIsize::new(0);
static TARGET_IMMERSIVE_HWND: AtomicIsize = AtomicIsize::new(0);
static TARGET_IMMERSIVE_GEN: AtomicU64 = AtomicU64::new(0);
static HOOK_CONTROLLING: AtomicBool = AtomicBool::new(false);
static HOOK_OVERLAY_OPEN: AtomicBool = AtomicBool::new(false);
static HOOK_RELATIVE_LOCK: AtomicBool = AtomicBool::new(false);

thread_local! {
    static HOOK_EVENTS: RefCell<Option<Events>> = const { RefCell::new(None) };
    static HOOK_TARGET_STAMP: Cell<InputTargetStamp> = const {
        Cell::new(InputTargetStamp {
            session_gen: 0,
            window_gen: 0,
            surface_gen: 0,
            target_gen: 0,
            stream_gen: 0,
        })
    };
    static HOOK_MACHINE: RefCell<ShortcutHookMachine> = RefCell::new(ShortcutHookMachine::default());
}

/// 绑定主 UI FIFO 事件发送端（进程初始化 `App::new` 时调用一次）。
pub(crate) fn attach_events(events: Events) {
    HOOK_EVENTS.with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            *guard = Some(events);
        }
    });
}

/// 更新常规会话窗口的 `InputTargetStamp`（`App::sync_pointer_context_only` 调用，零锁）。
pub(crate) fn update_target_stamp(stamp: InputTargetStamp) {
    HOOK_TARGET_STAMP.with(|cell| cell.set(stamp));
}

/// 同步会话窗口目标与可控态原子快照（零 COM 调用，可安全在高频路径调用）。
pub(crate) fn set_session_state(session_hwnd: isize, controlling: bool) {
    TARGET_SESSION_HWND.store(session_hwnd, Ordering::Release);
    HOOK_CONTROLLING.store(controlling, Ordering::Release);
}

/// 同步 7 项会话浮层的可见态原子快照（仅在 `set_visible` 改动浮层及建窗/关窗时调用）。
pub(crate) fn set_overlay_open(open: bool) {
    HOOK_OVERLAY_OPEN.store(open, Ordering::Release);
}

/// 清除匹配的会话窗口目标（`session_wndproc` `WM_DESTROY` 调用）。
pub(crate) fn clear_session_target(hwnd_raw: isize) {
    if TARGET_SESSION_HWND
        .compare_exchange(hwnd_raw, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        HOOK_OVERLAY_OPEN.store(false, Ordering::Release);
        clear_swallowed_remote_keys();
    }
}

/// 设置沉浸全屏窗口目标：
/// 非零时先写 gen 再写 hwnd（确保 Acquire 读到非零 hwnd 时 gen 已就绪）；
/// 归零时先写 hwnd=0 再写 gen=0（与 `clear_immersive_target` 对称）。
pub(crate) fn set_immersive_target(hwnd_raw: isize, imm_gen: u64) {
    if hwnd_raw == 0 {
        TARGET_IMMERSIVE_HWND.store(0, Ordering::Release);
        TARGET_IMMERSIVE_GEN.store(0, Ordering::Release);
    } else {
        TARGET_IMMERSIVE_GEN.store(imm_gen, Ordering::Release);
        TARGET_IMMERSIVE_HWND.store(hwnd_raw, Ordering::Release);
    }
}

/// 查询当前低级快捷键钩子是否已安装（供沉浸窗口裸 Esc 兜底判断）。
pub(crate) fn is_installed() -> bool {
    HOOK_HANDLE.load(Ordering::Acquire) != 0
}

/// 清除匹配的沉浸全屏窗口目标（`stop_input_and_hide` / `WM_DESTROY` 调用）。
pub(crate) fn clear_immersive_target(hwnd_raw: isize) {
    if TARGET_IMMERSIVE_HWND
        .compare_exchange(hwnd_raw, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        TARGET_IMMERSIVE_GEN.store(0, Ordering::Release);
        HOOK_RELATIVE_LOCK.store(false, Ordering::Release);
        clear_swallowed_remote_keys();
    }
}

/// 更新沉浸全屏相对鼠标锁定态（唯一真值源，供沉浸全屏窗口与钩子共享）。
pub(crate) fn set_relative_lock_active(active: bool) {
    HOOK_RELATIVE_LOCK.store(active, Ordering::Release);
}

/// 失焦或释放按键时将已吞键降级为仅本地静默吞净（绝不泄漏给本机 OS，也不再向远端转发）。
pub(crate) fn clear_swallowed_remote_keys() {
    HOOK_MACHINE.with(|slot| {
        if let Ok(mut machine) = slot.try_borrow_mut() {
            machine.clear_remote_keys();
        }
    });
}

/// 本机锁屏或彻底卸载钩子时清空全部吞键状态。
pub(crate) fn clear_all_swallowed() {
    HOOK_MACHINE.with(|slot| {
        if let Ok(mut machine) = slot.try_borrow_mut() {
            machine.clear_all();
        }
    });
}

fn has_any_swallowed() -> bool {
    HOOK_MACHINE.with(|slot| {
        slot.try_borrow()
            .map(|m| m.has_any_swallowed())
            .unwrap_or(false)
    })
}

/// 幂等安装或安全延迟卸载进程级 `WH_KEYBOARD_LL`（仅在 UI 线程离散状态变更时调用）。
///
/// - 若 `SetWindowsHookExW` 失败，置位 `HOOK_INSTALL_FAILED` 熔断，直至 `should_install` 回落 `false` 后才重新尝试；
/// - 若请求卸载但仍有已吞物理键尚未抬起，先降级 `forward_up = false` 并置位 `DEFERRED_UNINSTALL`，
///   待最后一枚已吞键 `LLKHF_UP` 到来清空状态机后经 `Event::ShortcutHookSync` 在回调外执行 `UnhookWindowsHookEx`。
pub(crate) fn sync_installed(should_install: bool) {
    let installed = HOOK_HANDLE.load(Ordering::Acquire) != 0;
    if should_install {
        DEFERRED_UNINSTALL.store(false, Ordering::Release);
        if !installed && !HOOK_INSTALL_FAILED.load(Ordering::Acquire) {
            install();
        }
    } else {
        HOOK_INSTALL_FAILED.store(false, Ordering::Release);
        if installed {
            if has_any_swallowed() {
                clear_swallowed_remote_keys();
                DEFERRED_UNINSTALL.store(true, Ordering::Release);
            } else {
                uninstall();
            }
        } else {
            DEFERRED_UNINSTALL.store(false, Ordering::Release);
        }
    }
}

fn install() {
    if HOOK_HANDLE.load(Ordering::Acquire) != 0 {
        return;
    }
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        match SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hinst, 0) {
            Ok(hook) if !hook.is_invalid() => {
                HOOK_HANDLE.store(hook.0 as isize, Ordering::Release);
                HOOK_INSTALL_FAILED.store(false, Ordering::Release);
            }
            Ok(_) => {
                HOOK_INSTALL_FAILED.store(true, Ordering::Release);
                tracing::warn!(
                    "[shortcut_hook] SetWindowsHookExW 返回无效句柄（本次会话熔断重试）"
                );
            }
            Err(err) => {
                HOOK_INSTALL_FAILED.store(true, Ordering::Release);
                tracing::warn!("[shortcut_hook] 安装系统快捷键钩子失败（本次会话熔断重试）：{err}");
            }
        }
    }
}

/// 立即无条件卸载 `WH_KEYBOARD_LL` 并清空全部状态（关窗 / 锁屏 / 退出进程调用）。
pub(crate) fn uninstall() {
    DEFERRED_UNINSTALL.store(false, Ordering::Release);
    HOOK_INSTALL_FAILED.store(false, Ordering::Release);
    let raw = HOOK_HANDLE.swap(0, Ordering::AcqRel);
    clear_all_swallowed();
    if raw != 0 {
        unsafe {
            let _ = UnhookWindowsHookEx(HHOOK(raw as *mut core::ffi::c_void));
        }
    }
}

unsafe fn query_async_modifiers() -> AsyncModifierSnapshot {
    AsyncModifierSnapshot {
        lctrl: GetAsyncKeyState(i32::from(VK_LCONTROL.0)) < 0,
        rctrl: GetAsyncKeyState(i32::from(VK_RCONTROL.0)) < 0,
        lshift: GetAsyncKeyState(i32::from(VK_LSHIFT.0)) < 0,
        rshift: GetAsyncKeyState(i32::from(VK_RSHIFT.0)) < 0,
        lalt: GetAsyncKeyState(i32::from(VK_LMENU.0)) < 0,
        ralt: GetAsyncKeyState(i32::from(VK_RMENU.0)) < 0,
        lwin: GetAsyncKeyState(i32::from(VK_LWIN.0)) < 0,
        rwin: GetAsyncKeyState(i32::from(VK_RWIN.0)) < 0,
    }
}

unsafe fn current_target_mode() -> (Option<HookTargetMode>, bool) {
    let fg = GetForegroundWindow();
    let fg_raw = fg.0 as isize;
    if fg_raw == 0 {
        return (None, false);
    }

    let imm_hwnd = TARGET_IMMERSIVE_HWND.load(Ordering::Acquire);
    if imm_hwnd != 0 && fg_raw == imm_hwnd {
        return (
            Some(HookTargetMode::ImmersiveWindow),
            HOOK_CONTROLLING.load(Ordering::Acquire),
        );
    }

    let sess_hwnd = TARGET_SESSION_HWND.load(Ordering::Acquire);
    if sess_hwnd != 0
        && fg_raw == sess_hwnd
        && crate::ui::session_window::is_session_window_active()
        && !crate::ui::session_window::is_session_in_modal_loop()
        && crate::app::session_pointer::is_key_host_focused()
        && !HOOK_OVERLAY_OPEN.load(Ordering::Acquire)
        && HOOK_CONTROLLING.load(Ordering::Acquire)
    {
        return (Some(HookTargetMode::SessionWindow), true);
    }

    (None, false)
}

unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
    let injected = (kb.flags.0 & LLKHF_INJECTED.0) != 0;
    if injected {
        return CallNextHookEx(None, code, wparam, lparam);
    }

    let pressed = (kb.flags.0 & LLKHF_UP.0) == 0;
    let vk = kb.vkCode as u16;
    let raw_scan = (kb.scanCode & 0xFF) as u16;
    let is_extended = (kb.flags.0 & LLKHF_EXTENDED.0) != 0;
    let alt_down_flag = (kb.flags.0 & LLKHF_ALTDOWN.0) != 0;

    // 极速快路径：抬起事件且状态机为空时直接放行，零额外系统调用。
    if !pressed {
        let idle = HOOK_MACHINE.with(|slot| slot.try_borrow().map(|m| m.is_idle()).unwrap_or(true));
        if idle {
            return CallNextHookEx(None, code, wparam, lparam);
        }
    }

    let (target_mode, can_forward_remote) = if pressed {
        current_target_mode()
    } else {
        (None, false)
    };

    // 非目标前台窗口的按下事件：仅当 swallowed 非空（可能正在吞连发已吞按键）时才进入状态机。
    if pressed && target_mode.is_none() {
        let has_swallowed = HOOK_MACHINE.with(|slot| {
            slot.try_borrow()
                .map(|m| m.has_any_swallowed())
                .unwrap_or(false)
        });
        if !has_swallowed {
            return CallNextHookEx(None, code, wparam, lparam);
        }
    }

    let (policy_send_sys, exceptions_mask) = shortcut_policy_snapshot();
    let send_system_shortcuts = can_forward_remote && policy_send_sys;
    let relative_lock_active = HOOK_RELATIVE_LOCK.load(Ordering::Acquire);
    let (key_already_down_async, mods) = if pressed && target_mode.is_some() {
        (GetAsyncKeyState(i32::from(vk)) < 0, query_async_modifiers())
    } else {
        (false, AsyncModifierSnapshot::default())
    };

    let input = HookKeyInput {
        vk,
        raw_scan,
        is_extended,
        pressed,
        injected,
        alt_down_flag,
        target_mode,
        send_system_shortcuts,
        exceptions_mask,
        relative_lock_active,
        key_already_down_async,
        mods,
    };

    let (decision, trigger_deferred_uninstall) = HOOK_MACHINE.with(|slot| {
        if let Ok(mut machine) = slot.try_borrow_mut() {
            let dec = machine.process_key(input);
            let need_sync = !pressed
                && !machine.has_any_swallowed()
                && DEFERRED_UNINSTALL.load(Ordering::Acquire);
            (dec, need_sync)
        } else {
            (HookDecision::pass(), false)
        }
    });

    // 先释放 HOOK_MACHINE / HOOK_EVENTS 借用，再向主 UI FIFO 入队，杜绝重入借用冲突。
    if !decision.actions.is_empty() || trigger_deferred_uninstall {
        let events = HOOK_EVENTS.with(|slot| slot.try_borrow().ok().and_then(|g| g.clone()));
        if let Some(events) = events {
            let target_stamp = HOOK_TARGET_STAMP.with(Cell::get);
            for action in decision.actions {
                dispatch_hook_action(&events, target_stamp, action);
            }
            if trigger_deferred_uninstall {
                events.send(Event::ShortcutHookSync);
            }
        }
    }

    if decision.swallow {
        LRESULT(1)
    } else {
        CallNextHookEx(None, code, wparam, lparam)
    }
}

fn dispatch_hook_action(events: &Events, target_stamp: InputTargetStamp, action: HookAction) {
    use crate::ui::immersive_window::ImmersiveEvent;
    match action {
        HookAction::SendKeys { mode, keys } => match mode {
            HookTargetMode::SessionWindow => {
                for key in keys {
                    events.send(Event::SessionKey(SessionKeyEvent {
                        key: windows::System::VirtualKey(i32::from(key.vk)),
                        scancode: key.scancode,
                        was_key_down: key.was_key_down,
                        pressed: key.pressed,
                        from_hook: true,
                        target: target_stamp,
                    }));
                }
            }
            HookTargetMode::ImmersiveWindow => {
                let imm_gen = TARGET_IMMERSIVE_GEN.load(Ordering::Acquire);
                if imm_gen != 0 {
                    for key in keys {
                        events.send(Event::Immersive {
                            imm_gen,
                            event: ImmersiveEvent::Key {
                                vk: key.vk,
                                scancode: key.scancode,
                                was_key_down: key.was_key_down,
                                pressed: key.pressed,
                                from_hook: true,
                            },
                        });
                    }
                }
            }
        },
        HookAction::ToggleRelativeMouse(enable) => {
            let imm_gen = TARGET_IMMERSIVE_GEN.load(Ordering::Acquire);
            if imm_gen != 0 {
                // 乐观同步原子态，防止 FIFO 排空前连续 Ctrl+Alt+Shift+G 或 Ctrl+Alt+Shift+G → Esc 读到旧值；
                // 最终生效态仍由主 UI 线程 ImmersiveWindow::apply_relative_lock 校验并回写。
                HOOK_RELATIVE_LOCK.store(enable, Ordering::Release);
                events.send(Event::Immersive {
                    imm_gen,
                    event: ImmersiveEvent::ToggleRelativeMouse(enable),
                });
            }
        }
        HookAction::ExitFullscreen => {
            let imm_gen = TARGET_IMMERSIVE_GEN.load(Ordering::Acquire);
            if imm_gen != 0 {
                events.send(Event::Immersive {
                    imm_gen,
                    event: ImmersiveEvent::ExitFullscreen,
                });
            }
        }
    }
}

#[cfg(test)]
#[path = "shortcut_hook_test.rs"]
mod tests;
