//! 会话页：连接流、视图渲染与输入注入。

use super::{super::actions::*, super::App};
use windows::core::Result;

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
};

use rc_client_core::app_prefs::{ConnectionMode, StreamPrefsPatch};
use rc_client_core::platform::PreallocatedRenderSurface;
use rc_client_core::session_bridge::SessionHandle;
use rc_input::InputEvent;
use windows::core::Interface;
use windows::core::HSTRING;
use windows::System::VirtualKey;
use windows::UI::Xaml::Controls::Control;
use windows::UI::Xaml::Controls::Primitives::ToggleButton;
use windows::UI::Xaml::Controls::{PasswordBox, SwapChainPanel};
use windows::UI::Xaml::Media::Animation::Storyboard;
use windows::UI::Xaml::{Controls::TextBlock, FocusState, UIElement};

use rc_client_core::session_bridge::SessionCommand;

use crate::biz::session as sess;
use crate::biz::session::SessionView;

impl App {
    /// 从 `SessionPanel` 一次性读取当前可见且校验通过的面板几何（物理像素 + 合成比例 + 逆矩阵）。
    pub(crate) fn stage_panel_geometry(&self) -> Option<rc_render_win::panel::PanelGeometry> {
        let panel = self.find_opt::<SwapChainPanel>("SessionPanel")?;
        super::super::session_geometry::sample_panel_geometry(&panel)
    }

    /// 把键盘焦点交给舞台的焦点宿主：XAML 的 KeyDown 只从有键盘焦点的元素往上冒，
    /// 画面面板和舞台自己都拿不到焦点，不给一次就一个按键也收不到。
    pub(crate) fn focus_stage_keyboard(&self) {
        if let Some(host) = self.find_opt::<Control>("SessionKeyHost") {
            let _ = host.Focus(FocusState::Programmatic);
            if host.FocusState().is_ok_and(|s| s != FocusState::Unfocused) {
                super::super::session_pointer::set_key_host_focused(true);
            }
        }
    }

    /// 将当前 `AppPrefs` 中的系统快捷键开关与例外列表同步到无锁原子快照，并刷新低级钩子安装态。
    pub(crate) fn sync_shortcut_policy_from_prefs(&self) {
        let (send_sys, exceptions) = {
            let prefs = self.prefs.lock().unwrap();
            (
                prefs.send_system_shortcuts,
                prefs.shortcut_exceptions.clone(),
            )
        };
        crate::app::held_input::update_shortcut_policy_snapshot(send_sys, &exceptions);
        self.sync_shortcut_hook();
    }

    /// 同步低级系统快捷键钩子的无锁门控状态与安装生命周期（纯原子 + 幂等装卸，零 `prefs` 锁、零 XAML COM 调用）。
    pub(crate) fn sync_shortcut_hook(&self) {
        let session_hwnd = self.session_host.as_ref().map(|h| h.hwnd().0).unwrap_or(0);
        let (imm_hwnd, imm_gen) = self
            .immersive_window
            .as_ref()
            .map(|w| (w.hwnd_raw() as isize, w.imm_gen()))
            .unwrap_or((0, 0));
        let controlling = !self.os_screen_locked
            && matches!(self.session_view, SessionView::Negotiated { .. })
            && self
                .session
                .as_ref()
                .is_some_and(|active| !active.watch_only && !active.tools_only);
        let (send_sys, _) = crate::app::held_input::shortcut_policy_snapshot();

        crate::ui::shortcut_hook::set_session_state(session_hwnd, controlling);
        crate::ui::shortcut_hook::set_immersive_target(imm_hwnd, imm_gen);

        let should_install = !crate::ui::no_activate()
            && (imm_hwnd != 0 || (session_hwnd != 0 && controlling && send_sys));
        crate::ui::shortcut_hook::sync_installed(should_install);
    }

    /// 检查会话窗口全部 7 个会接管本地键盘焦点的浮层/模态框是否有任一处于可见态。
    pub(crate) fn any_session_overlay_open(&self) -> bool {
        crate::app::held_input::SESSION_OVERLAY_NAMES
            .iter()
            .any(|name| {
                self.find_opt::<UIElement>(name)
                    .and_then(|e| e.Visibility().ok())
                    == Some(windows::UI::Xaml::Visibility::Visible)
            })
    }

    /// 当前是否允许执行本机锁屏门控自愈（宽限期 100ms 严格大于 `SECURE_DESKTOP_CACHE` 的 50ms 窗口）。
    pub(crate) fn can_self_heal_os_screen_lock(&self) -> bool {
        self.os_screen_locked
            && self
                .os_screen_locked_at
                .is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(100))
    }

    /// 本机锁屏门控自愈：当会话窗口收到真实用户激活且系统已非锁屏/安全桌面时，复位锁屏标志防止永久卡死。
    pub(crate) fn self_heal_os_screen_lock(&mut self) {
        if self.can_self_heal_os_screen_lock() && !rc_win32core::is_secure_desktop_or_locked() {
            tracing::info!("[session] 会话窗重新激活且本机已解锁，自愈清除 os_screen_locked");
            self.os_screen_locked = false;
            self.os_screen_locked_at = None;
            self.sync_pointer_context();
        }
    }

    pub(crate) fn on_session_key(&mut self, event: SessionKeyEvent) -> Result<()> {
        // 跨会话/跨窗口/切流过期按键拒收（仅校验合法 target；允许全屏与同代次事件）
        let current_target = self.pointer_bridge.snapshot().target;
        if event.target.is_valid_session()
            && current_target.is_valid_session()
            && event.target != current_target
        {
            return Ok(());
        }

        let in_immersive = self.immersive_window.is_some();

        // 若此前 Esc 按下已被本地消费（关浮层/退全屏），吞掉长按重复 Down 与配对 Up，防残留孤立 Esc Up 泄漏到远端。
        if !in_immersive && event.key == VirtualKey::Escape && self.swallow_escape_keyup {
            if !event.pressed {
                self.swallow_escape_keyup = false;
                return Ok(());
            }
            if event.was_key_down {
                return Ok(());
            }
            // 新一轮 fresh Esc Down：复位陈旧标记
            self.swallow_escape_keyup = false;
        }

        // 常规会话窗口下：若全屏隐私预览浮层开启，Esc 仅分层关闭预览，保留下层隐私配置弹窗；
        // 其余模态弹窗或气泡开启时，Esc 本地消费关闭并清理附属状态
        if !in_immersive && event.pressed && !event.was_key_down && event.key == VirtualKey::Escape
        {
            if self
                .find_opt::<UIElement>("PrivacyPreviewOverlay")
                .and_then(|e| e.Visibility().ok())
                == Some(windows::UI::Xaml::Visibility::Visible)
            {
                let _ = self.set_visible("PrivacyPreviewOverlay", false);
                self.swallow_escape_keyup = true;
                return Ok(());
            }
            let mut consumed = false;
            for name in crate::app::held_input::SESSION_OVERLAY_NAMES {
                if self
                    .find_opt::<UIElement>(name)
                    .and_then(|e| e.Visibility().ok())
                    == Some(windows::UI::Xaml::Visibility::Visible)
                {
                    let _ = self.set_visible(name, false);
                    if name == "AppPickerModalOverlay" {
                        self.window_mode.set_picker_open(false);
                    } else if name == "PromptOverlay" {
                        self.file_browser.prompt_mode = super::tools_files::FilePromptMode::None;
                    } else if name == "PrivacyModalOverlay" {
                        self.privacy_image_op_seq = self.privacy_image_op_seq.wrapping_add(1);
                    }
                    consumed = true;
                }
            }
            if consumed {
                self.swallow_escape_keyup = true;
                return Ok(());
            }
        }
        // 裸 Esc（无任何修饰键）：仅非沉浸全屏态下本地消费（沉浸全屏由 shortcut_hook / immersive wnd_proc 独立处理）
        if !in_immersive
            && event.pressed
            && !event.was_key_down
            && event.key == VirtualKey::Escape
            && self.held_keys.modifier_bits_8() == 0
            && self.exit_fullscreen_if_active()
        {
            self.swallow_escape_keyup = true;
            return Ok(());
        }

        // 归一化最终扫描码：优先使用硬件归一化扫描码（含非 ANSI OEM 键），仅 raw=0 时回退 vkey_to_dom。
        let dom_code = Self::vkey_to_dom(event.key);
        let scancode = if event.scancode != 0 {
            event.scancode
        } else if let Some(ref code) = dom_code {
            rc_client_core::input_bridge::scancode_for(code).unwrap_or(0)
        } else {
            0
        };
        if scancode == 0 {
            return Ok(());
        }

        let controlling = !self.os_screen_locked
            && self
                .session
                .as_ref()
                .is_some_and(|active| !active.watch_only)
            && matches!(self.session_view, SessionView::Negotiated { .. });
        let overlay_blocking = !in_immersive && self.any_session_overlay_open();
        if event.pressed {
            if !controlling || overlay_blocking {
                return Ok(());
            }
        } else if !self.held_keys.contains(scancode)
            && !(controlling
                && !overlay_blocking
                && crate::app::held_input::is_lock_key_scancode(scancode))
        {
            return Ok(());
        }

        let is_mod = crate::app::held_input::is_modifier_scancode(scancode);
        let is_win_key = matches!(scancode, 0xE05B | 0xE05C);

        // 按系统快捷键策略决定是否在本地截留组合键（兼容欧洲键盘 AltGr：!send_sys 仅拦 Win 键 / Meta+* / 目录系统热键，不拦普通 Alt+*）
        let (send_sys, exceptions) = {
            let prefs = self.prefs.lock().unwrap();
            (
                prefs.send_system_shortcuts,
                prefs.shortcut_exceptions.clone(),
            )
        };
        if is_win_key {
            let exc_mask = crate::app::held_input::shortcut_exceptions_to_mask(&exceptions);
            let win_blocked = !event.from_hook
                && (!send_sys || (exc_mask & crate::app::held_input::EXC_WIN_ANY_MASK) != 0);
            if win_blocked && (event.pressed || !self.held_keys.contains(scancode)) {
                return Ok(());
            }
        } else if !is_mod {
            if let Some(ref code) = dom_code {
                let mod4 = self.held_keys.shortcut_mod_bits_4();
                let sig = sess::normalize_shortcut_signature(mod4, code);
                let is_catalog_sys = sess::SHORTCUT_CATALOG
                    .iter()
                    .any(|item| item.normalized_match == sig || item.id == sig);
                let has_meta = (mod4 & 8) != 0;
                let blocked_by_policy = if !send_sys {
                    is_catalog_sys || has_meta
                } else {
                    exceptions.iter().any(|ex_id| {
                        let ex = ex_id.trim();
                        sess::SHORTCUT_CATALOG
                            .iter()
                            .find(|item| {
                                item.id.eq_ignore_ascii_case(ex)
                                    || item.normalized_match.eq_ignore_ascii_case(ex)
                            })
                            .is_some_and(|item| item.normalized_match.eq_ignore_ascii_case(&sig))
                            || ex.eq_ignore_ascii_case(&sig)
                    })
                };
                if blocked_by_policy && (event.pressed || !self.held_keys.contains(scancode)) {
                    return Ok(());
                }
            }
        }

        if event.pressed {
            if !self.held_keys.record_down(scancode) {
                // 已按住的修饰键重复 Down（如钩子合成修饰键后迟到的 WM_SYSKEYDOWN）：静默去重
                return Ok(());
            }
        } else {
            self.held_keys.record_up(scancode);
        }
        let modifiers = self.held_keys.modifier_bits_8();
        if event.pressed
            && !event.was_key_down
            && crate::app::held_input::is_paste_key_chord(scancode, modifiers)
        {
            // 粘贴按键落地前立即唤醒剪贴板同步（复用统一安全锁定/剪贴板开关/协商态门控，win#46）。
            self.sync_clipboard_now_to_session();
        }
        if let Some(active) = self.session.as_ref() {
            active.handle.send_input(InputEvent::Key {
                scancode,
                pressed: event.pressed,
                modifiers,
            });
        }
        Ok(())
    }

    /// 立即唤醒剪贴板同步线程把本机最新剪贴板推送至被控端（无锁快路径，零 UI 阻塞，win#46）。
    pub(crate) fn sync_clipboard_now_to_session(&self) {
        let Some(active) = self.session.as_ref() else {
            return;
        };
        if active.watch_only
            || active.tools_only
            || !self.session_clipboard_enabled
            || self.client_lock.locked
            || self.os_screen_locked
            || !matches!(self.session_view, SessionView::Negotiated { .. })
        {
            return;
        }
        active.handle.sync_clipboard_now();
    }

    /// 把本机键盘锁定键状态对齐给被控端（core v0.2.76 的 `SetLockState`
    /// 控制面，会话侧单槽合并、无锁下发）。
    ///
    /// 时机：会话协商完成 / 画面恢复 / 会话窗口获得焦点 / 退出只读观看。
    /// 门控对齐 macOS：客户端安全锁定、只读观看、纯工具（无画面）会话不发。
    pub(crate) fn sync_lock_state_to_session(&mut self) {
        let Some(active) = self.session.as_ref() else {
            return;
        };
        if active.watch_only
            || active.tools_only
            || self.client_lock.locked
            || self.os_screen_locked
        {
            return;
        }
        let snap = rc_win32core::keyboard::keyboard_lock_state();
        active.handle.sync_lock_state(
            Some(snap.caps_lock),
            Some(snap.num_lock),
            Some(snap.scroll_lock),
        );
    }

    fn release_pressed_buttons_inner(&mut self, clear_capture: bool) {
        let mut to_release = self.consumer_pointer.drain_sent_buttons();
        for b in self.pressed_buttons.drain(..) {
            if !to_release.contains(&b) {
                to_release.push(b);
            }
        }
        if clear_capture {
            self.pointer_bridge.clear_capture_ledger();
        }
        let Some(active) = self.session.as_ref() else {
            return;
        };
        for button in to_release {
            active.handle.send_input(InputEvent::MouseButton {
                button: match button {
                    0 => rc_input::MouseButton::Left,
                    1 => rc_input::MouseButton::Right,
                    _ => rc_input::MouseButton::Middle,
                },
                pressed: false,
            });
        }
    }

    /// 系统网络接口 / 路由变化（对齐 macOS v0.2.26）：信令快重连、活跃会话复探、
    /// 等待中的自动重连提前到下一拍。断网边沿发 `ProbeNow` 加速死链感知但不触发无效 P2P 复探；
    /// 恢复联网立即触发；抖动按 3 秒冷却窗合并（`rc_appcore::net_debounce`）。
    pub(crate) fn on_network_changed(&mut self) -> Result<()> {
        let fingerprint = rc_appcore::net_debounce::capture_network_fingerprint();
        let has_connectivity = fingerprint.has_connectivity();
        let was_offline = self.net_debounce.is_offline();
        let triggered = self
            .net_debounce
            .should_trigger_fingerprint(fingerprint, std::time::Instant::now());
        if !has_connectivity {
            if !was_offline {
                // 断网边沿立即清空局域网缓存并发送 ProbeNow 加速死链感知（避免持续断网重复抖动风暴）
                if !self.proxy_mode {
                    self.runtime.clear_and_refresh_lan();
                }
                if let Some(active) = self.session.as_ref() {
                    active
                        .handle
                        .send(rc_client_core::session_bridge::SessionCommand::ProbeNow);
                }
            }
            return Ok(());
        }
        if !triggered {
            return Ok(());
        }
        tracing::info!("[net] 系统网络变化：信令快重连、LAN 刷新与活跃会话复探");
        if !self.proxy_mode {
            self.runtime.clear_and_refresh_lan();
            if let Some(client) = self.runtime.signal_client() {
                client.trigger_reconnect("network_route_changed");
            }
        }
        if let Some(active) = self.session.as_ref() {
            // 复位路径监控的退避并预约快速直连复探（core 的 RuntimePathMonitor），同时立即发快检探针
            active.handle.notify_network_changed();
            active
                .handle
                .send(rc_client_core::session_bridge::SessionCommand::ProbeNow);
        }
        // 自动重连在等待的话，把下一次尝试提前到下一拍
        if self.pending_reconnect_tick.is_some() {
            self.pending_reconnect_tick = Some(self.tick + 1);
        }
        Ok(())
    }

    pub(crate) fn release_pressed_input(&mut self) {
        self.release_pressed_input_inner(true);
    }

    /// 供 `LostFocus` 异步消费路径调用：不清空捕获账本（入队时已清空），避免误抹排在后面的新一轮按压。
    pub(crate) fn release_pressed_input_keep_capture(&mut self) {
        self.release_pressed_input_inner(false);
    }

    fn release_pressed_input_inner(&mut self, clear_capture: bool) {
        self.swallow_escape_keyup = false;
        // 与 capture_ledger 保持一致：异步 FIFO ReleaseAll（clear_capture=false）在入队瞬间已同步降级钩子，
        // 绝不在此再次降级，防止抹掉极速切回后排在 ReleaseAll 后面的新一轮已吞按键。
        if clear_capture {
            crate::ui::shortcut_hook::clear_swallowed_remote_keys();
        }
        if self.session.is_none() {
            self.held_keys.clear();
            self.pressed_buttons.clear();
            self.window_mode.clear_held();
            let _ = self.consumer_pointer.drain_sent_buttons();
            if clear_capture {
                self.pointer_bridge.clear_capture_ledger();
            }
            return;
        }
        // 先释放鼠标按键，再按普通键 LIFO → 修饰键 LIFO 严格释放键盘（逐键重算剩余修饰位）
        self.release_pressed_buttons_inner(clear_capture);
        let events = self.held_keys.drain_release_events();
        if let Some(active) = self.session.as_ref() {
            for ev in events {
                active.handle.send_input(ev);
            }
            // 仅在会话级同步全释放（clear_capture=true：断连/退窗/切只读/全屏切换）时同步释放单应用窗；
            // 常规会话窗失焦（clear_capture=false，如点切至单应用窗）绝不误清单应用窗的新输入。
            if clear_capture {
                self.window_mode.release_all_held(&active.handle);
            }
        }
    }

    /// M3.6：确保独立会话窗口存在并显示（复用既有窗口；首次创建后接线）。
    pub(crate) fn ensure_session_window(&mut self, title: &str) -> Result<()> {
        if self.session_host.is_none() {
            self.session_host = Some(crate::ui::session_window::SessionWindow::new().map_err(
                |e| {
                    tracing::error!("[session_window] 创建失败：{e}");
                    e
                },
            )?);
            self.wire_session_window()?;
        }
        let _ = self.dismiss_session_popovers();
        let _ = self.sync_session_timer();
        let _ = self.render_display_tabs();
        let _ = self.sync_security_popover_ui();
        if let Some(host) = self.session_host.as_ref() {
            host.set_title(&format!("{title} - RabbitControl 远程"));
            host.show();
        }
        Ok(())
    }

    /// 会话窗口画面面板的交换链（预分配渲染表面）。
    ///
    /// 交换链按面板此刻的物理像素尺寸建（拿不到尺寸时回退 1280×720），免得预分配的
    /// 16:9 尺寸被拉伸进任意宽高比的舞台——渲染层和输入映射的黑边比例就此对不上。
    fn session_surface(&mut self) -> Result<PreallocatedRenderSurface> {
        let panel: SwapChainPanel = self.find("SessionPanel")?;
        let initial_geom = self.stage_panel_geometry();
        let (surface, ui_handle, fallback_notice) =
            crate::media::graphics::session_render_surface(&panel, initial_geom).map_err(
                |err| {
                    windows::core::Error::new(
                        windows::core::HRESULT(0x8000_4005u32 as i32), // E_FAIL
                        format!("会话画面表面：{err}").into(),
                    )
                },
            )?;
        if let Some(notice) = fallback_notice {
            let _ = self.show_toast(&notice);
        }
        let notifier = self.events.notifier;
        ui_handle
            .state()
            .set_ui_waker(Some(std::sync::Arc::new(move || notifier.notify())));
        ui_handle.state().clear_pending_retarget();
        self.session_panel_raw = Some(ui_handle.chain_raw());
        self.ui_panel_surface = Some(ui_handle);
        self.sync_pointer_context();
        Ok(surface)
    }

    /// 切换全屏：优先走独立沉浸 HWND + tearing 路径，开关关闭时回退原窗口全屏。
    pub(crate) fn toggle_session_fullscreen(&mut self) {
        self.fullscreen = !self.fullscreen;
        self.sync_fullscreen_chrome();
    }

    /// 全屏切换后同步顶栏显隐、沉浸窗口与舞台交换链尺寸。
    pub(crate) fn sync_fullscreen_chrome(&mut self) {
        let use_immersive = rc_appcore::perf_flags::PerfFlags::from_env().immersive_hwnd
            && self.session_panel_raw.is_some()
            && !self.is_immersive_blocked_by_stuck_retire();
        if use_immersive {
            if self.defer_fullscreen_if_retiring(self.fullscreen) {
                return;
            }
            if self.fullscreen {
                if self.immersive_window.is_some() {
                    return;
                }
                if let Some(host_hwnd) = self.session_host.as_ref().map(|h| h.hwnd()) {
                    let target_gen = self.begin_immersive_target_gen();
                    match crate::ui::immersive_window::ImmersiveWindow::open_on_monitor(
                        host_hwnd,
                        target_gen,
                        self.sender(),
                    ) {
                        Ok(imm) => {
                            self.release_pressed_input();
                            let (w, h) = imm.physical_size();
                            let hwnd_raw = imm.hwnd_raw();
                            self.immersive_window = Some(imm);
                            self.sync_immersive_exit_guard();
                            self.sync_pointer_context();
                            if let Some(ui_handle) = self.ui_panel_surface.as_ref() {
                                let state = ui_handle.state();
                                let ctrl = state.control();
                                ctrl.hud().set_visible(true);
                                ctrl.hud().set_show_perf_bar(true);
                                ctrl.hud().show_exit_hint(std::time::Duration::from_secs(4));
                                self.sync_immersive_hud();
                                state.request_retarget(rc_render_win::SurfaceTarget::Hwnd {
                                    hwnd: hwnd_raw,
                                    width: w,
                                    height: h,
                                    target_gen,
                                });
                            }
                            crate::ui::title_drag::cancel_for_hwnd(host_hwnd.0);
                            unsafe {
                                let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                                    host_hwnd,
                                    windows::Win32::UI::WindowsAndMessaging::SW_HIDE,
                                );
                            }
                            self.sync_stage_rect();
                            return;
                        }
                        Err(err) => {
                            self.stage_sync
                                .switch_target(rc_render_win::panel::RenderTargetKind::Panel);
                            tracing::warn!("[ui] 创建沉浸全屏窗口失败，回退窗口全屏：{err}");
                        }
                    }
                }
            } else if self.immersive_window.is_some() {
                self.leave_immersive_fullscreen();
                return;
            }
        }

        if let Some(host) = self.session_host.as_ref() {
            // 非沉浸路径使用幂等 set_fullscreen，避免状态失步或独立全屏回退后无法退出。
            crate::ui::title_drag::cancel_for_hwnd(host.hwnd().0);
            let actual = host.set_fullscreen(self.fullscreen);
            self.fullscreen = actual;
        }
        let _ = self.set_visible("SessionTopBar", !self.fullscreen);
        if self.fullscreen {
            self.fullscreen_exit_visible = true;
            self.fullscreen_exit_hide_until = Some(self.tick + 36);
            let _ = self.set_visible("SessionExitFullscreenBtn", true);
            // 顶栏按钮隐藏后需立即把键盘焦点交回舞台，保证按 Esc 可退出全屏
            self.focus_stage_keyboard();
            let _ = self.show_session_toast("已进入全屏，按 Esc 退出");
        } else {
            self.fullscreen_exit_visible = false;
            self.fullscreen_exit_hide_until = None;
            let _ = self.set_visible("SessionExitFullscreenBtn", false);
        }
        self.sync_stage_rect();
    }

    pub(crate) fn leave_immersive_fullscreen(&mut self) {
        self.release_pressed_input();
        self.stage_sync
            .switch_target(rc_render_win::panel::RenderTargetKind::Panel);
        self.start_retiring_active_immersive(true);
        if let Some(host) = self.session_host.as_ref() {
            host.show();
        }
        let _ = self.set_visible("SessionTopBar", true);
        self.fullscreen_exit_visible = false;
        self.fullscreen_exit_hide_until = None;
        let _ = self.set_visible("SessionExitFullscreenBtn", false);
        self.sync_stage_rect();
        // 静屏退出兜底：若刚恢复宿主窗口时面板尚未排版出有效几何，仍用现存实际缓冲尺寸唤醒渲染端消费 Panel 切回
        if self.retiring_immersive.is_some() {
            if let (Some(active), Some(ui_handle)) =
                (self.session.as_ref(), self.ui_panel_surface.as_ref())
            {
                let (w, h) = ui_handle.state().actual_buffer_size();
                if w > 0 && h > 0 && !active.tools_only && active.handle.is_running() {
                    active.handle.send(SessionCommand::StageRect {
                        width: w,
                        height: h,
                    });
                }
            }
        }
        self.focus_stage_keyboard();
    }

    pub(crate) fn sync_immersive_hud(&self) {
        if self.immersive_window.is_none() {
            return;
        }
        let Some(ctrl) = self.current_panel_render_control() else {
            return;
        };
        let hud = ctrl.hud();
        let model = sess::build_network_popover_model(
            &self.session_view,
            self.session_hud.as_ref(),
            &self.quality,
            self.session_net_diag.as_ref(),
            self.session_seen_connected,
        );
        let bars = match model.level {
            sess::NetworkSignalLevel::Good => 3,
            sess::NetworkSignalLevel::Warn => 2,
            sess::NetworkSignalLevel::Poor => 1,
            sess::NetworkSignalLevel::Offline => 0,
        };
        let rtt_ms = self
            .session_hud
            .as_ref()
            .and_then(|s| s.rtt_ms)
            .map(|ms| ms.round() as u32);
        let fps = self.session_hud.as_ref().map(|s| s.fps.round() as u32);
        hud.set_network_stats(bars, rtt_ms, fps);
    }

    /// 统一 FIFO 消费沉浸全屏事件（按 `imm_gen` 严格过滤旧窗过期事件，单项异常不中断其余派发）。
    pub(crate) fn on_immersive_event(
        &mut self,
        imm_gen: u64,
        event: crate::ui::immersive_window::ImmersiveEvent,
    ) {
        use crate::ui::immersive_window::ImmersiveEvent;
        let Some(logical) = self
            .immersive_window
            .as_ref()
            .filter(|w| w.imm_gen() == imm_gen)
            .map(|w| w.logical_size())
        else {
            return;
        };

        match event {
            ImmersiveEvent::PointerMove { x, y } => {
                self.forward_immersive_move(x, y, logical);
            }
            ImmersiveEvent::RelativeMove {
                dx: _,
                dy: _,
                mapped_x,
                mapped_y,
            } => {
                self.forward_immersive_move(mapped_x, mapped_y, logical);
            }
            ImmersiveEvent::PointerButton {
                x,
                y,
                button,
                pressed,
            } => {
                self.forward_immersive_button(x, y, button, pressed, logical);
            }
            ImmersiveEvent::Wheel { delta } => {
                self.forward_immersive_wheel(delta);
            }
            ImmersiveEvent::Key {
                vk,
                scancode,
                was_key_down,
                pressed,
                from_hook,
            } => {
                let target = self.pointer_bridge.snapshot().target;
                let _ = self.on_session_key(SessionKeyEvent {
                    key: VirtualKey(i32::from(vk)),
                    scancode,
                    was_key_down,
                    pressed,
                    from_hook,
                    target,
                });
            }
            ImmersiveEvent::ExitFullscreen => {
                self.fullscreen = false;
                self.leave_immersive_fullscreen();
                if let Err(err) = self.sync_session_window_buttons() {
                    tracing::warn!("[immersive] 退出全屏同步窗口按钮失败：{err}");
                }
                if let Err(err) = self.sync_quality_menu() {
                    tracing::warn!("[immersive] 退出全屏同步画质菜单失败：{err}");
                }
            }
            ImmersiveEvent::ToggleRelativeMouse(enable) => {
                let actual = self
                    .immersive_window
                    .as_ref()
                    .is_some_and(|imm| imm.apply_relative_lock(enable));
                let msg = if actual {
                    "已开启相对鼠标锁定（Esc 解除）"
                } else {
                    "已解除相对鼠标锁定"
                };
                if let Some(ctrl) = self.current_panel_render_control() {
                    ctrl.hud()
                        .show_toast(msg, std::time::Duration::from_secs(3));
                }
            }
            ImmersiveEvent::FocusGained => {
                self.self_heal_os_screen_lock();
                self.sync_lock_state_to_session();
                self.sync_clipboard_now_to_session();
            }
            ImmersiveEvent::FocusLost => {
                // 因果取消排在前面的 ToggleRelativeMouse(true)，并保序释放按压态。
                if let Some(imm) = self.immersive_window.as_ref() {
                    imm.apply_relative_lock(false);
                }
                self.release_pressed_input_keep_capture();
            }
            ImmersiveEvent::ReleaseButtons => {
                // WM_CAPTURECHANGED 仅释放已按住的鼠标键，不移动光标也不误释键盘修饰键。
                self.release_pressed_buttons_inner(false);
            }
            ImmersiveEvent::Resized {
                width,
                height,
                scale,
            } => {
                if let Some(imm) = self.immersive_window.as_mut() {
                    imm.update_geometry((width, height), scale);
                }
                if let Some(active) = self.session.as_ref() {
                    active
                        .handle
                        .send(SessionCommand::StageRect { width, height });
                }
            }
        }
    }

    fn forward_immersive_wheel(&self, delta: i32) {
        if self.os_screen_locked {
            return;
        }
        let Some(active) = self.session.as_ref() else {
            return;
        };
        if !matches!(self.session_view, SessionView::Negotiated { .. }) || active.watch_only {
            return;
        }
        active
            .handle
            .send_ui_input(&sess::wheel_event(delta), active.video);
    }

    fn forward_immersive_move(&self, x: f64, y: f64, stage: (f64, f64)) {
        if self.os_screen_locked {
            return;
        }
        let Some(active) = self.session.as_ref() else {
            return;
        };
        if !matches!(self.session_view, SessionView::Negotiated { .. })
            || active.watch_only
            || stage.0 <= 0.0
            || stage.1 <= 0.0
        {
            return;
        }
        let (nx, ny) = sess::normalize_in_video(x, y, stage.0, stage.1, active.video);
        active
            .handle
            .send_input(InputEvent::MouseMove { x: nx, y: ny });
    }

    fn forward_immersive_button(
        &mut self,
        x: f64,
        y: f64,
        button: u8,
        pressed: bool,
        stage: (f64, f64),
    ) {
        if self.os_screen_locked && pressed {
            return;
        }
        let Some(active) = self.session.as_ref() else {
            return;
        };
        if !matches!(self.session_view, SessionView::Negotiated { .. })
            || active.watch_only
            || stage.0 <= 0.0
            || stage.1 <= 0.0
        {
            return;
        }
        if !pressed && !self.pressed_buttons.contains(&button) {
            return;
        }
        let (nx, ny) = sess::normalize_in_video(x, y, stage.0, stage.1, active.video);
        active
            .handle
            .send_input(InputEvent::MouseMove { x: nx, y: ny });
        if pressed {
            if !self.pressed_buttons.contains(&button) {
                self.pressed_buttons.push(button);
            }
        } else {
            self.pressed_buttons.retain(|b| *b != button);
        }
        active.handle.send_input(InputEvent::MouseButton {
            button: match button {
                0 => rc_input::MouseButton::Left,
                1 => rc_input::MouseButton::Right,
                _ => rc_input::MouseButton::Middle,
            },
            pressed,
        });
    }

    /// Esc 退出全屏（在注入远端之前本地消费）。
    fn exit_fullscreen_if_active(&mut self) -> bool {
        if !self.fullscreen {
            return false;
        }
        self.fullscreen = false;
        self.sync_fullscreen_chrome();
        true
    }

    /// 给会话窗口发一条系统命令（最小化 / 最大化 / 还原）：走系统，和点系统标题栏的效果一样。
    pub(crate) fn session_window_command(&self, command: usize) -> Result<()> {
        use windows::Win32::Foundation::WPARAM;
        use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_SYSCOMMAND};
        if let Some(host) = self.session_host.as_ref() {
            unsafe {
                let _ = PostMessageW(host.hwnd(), WM_SYSCOMMAND, WPARAM(command), None);
            }
        }
        Ok(())
    }

    /// 状态条右端的窗口按钮跟着窗口的真实状态走：「最大化 / 还原」图标二选一；全屏时它没有意义，禁用。
    /// 每个 tick 调一次，状态没变就什么都不做。
    pub(crate) fn sync_session_window_buttons(&mut self) -> Result<()> {
        let Some(host) = self.session_host.as_ref() else {
            return Ok(());
        };
        let state = (host.is_maximized(), self.fullscreen);
        if state == self.session_window_state {
            return Ok(());
        }
        self.session_window_state = state;
        let (maximized, fullscreen) = state;
        let button: Control = self.find("SessionMaximize")?;
        button.SetIsEnabled(!fullscreen)?;
        // 放大 ↔ 还原两个图标，读屏名字与悬停提示一并同步
        let icon = if maximized {
            "window-restore"
        } else {
            "window-maximize"
        };
        let label = if maximized { "还原" } else { "最大化" };
        self.set_icon("SessionMaximizeGlyph", icon)?;
        let name = HSTRING::from(label);
        windows::UI::Xaml::Automation::AutomationProperties::SetName(&button, name)?;
        self.tooltip("SessionMaximize", label)?;
        Ok(())
    }

    /// 设置页「静止画面无损文字锐化」开关（core v0.2.17）：记进偏好，下次连接沿用；会话进行
    /// 中就当场开关——关的时候 core 顺手清掉已经叠上去的无损层，并让被控端停发。
    /// 和已保存的值一致就不是用户在操作（程序回填控件时它也会发 `Toggled`）。
    pub(crate) fn on_refine_toggled(&mut self, on: bool) -> Result<()> {
        if on == self.prefs.lock().unwrap().still_refinement_enabled {
            return Ok(());
        }
        if self
            .find_opt::<windows::UI::Xaml::Controls::ToggleSwitch>("RefineToggle")
            .and_then(|t| t.IsOn().ok())
            .is_some_and(|live| live != on)
        {
            return Ok(());
        }
        self.apply_user_still_refinement_toggle(on)?;
        self.sync_quality_menu()
    }

    /// 显式执行用户手动切换「静止画面无损文字锐化」（不走设置页回填防抖门卫）：
    /// 持久化并置 `still_refinement_user_override = true`，同步当前会话状态与被控端开关。
    pub(crate) fn apply_user_still_refinement_toggle(&mut self, on: bool) -> Result<()> {
        self.save_prefs_patch(|prefs| {
            prefs.apply_stream_patch(rc_client_core::app_prefs::StreamPrefsPatch {
                still_refinement_enabled: Some(on),
                ..Default::default()
            })
        })?;
        if let Some(active) = self.session.as_mut() {
            active.still_refinement_enabled = on;
            tracing::info!(
                "[session] 静止画面无损文字锐化：SetStillRefinementEnabled {{ enabled: {on} }}"
            );
            active.handle.set_still_refinement_enabled(on);
        }
        Ok(())
    }

    /// 舞台上的系统光标按鼠标模式走（规则见 `sess::cursor_policy`）：「远程光标」时藏起来、
    /// 光标在画面里；「智能跟踪」时用被控端推来的形状；其余系统默认。只在控制时生效，
    /// 仅观看的会话一律系统默认（和 macOS 一致）。
    pub(crate) fn sync_stage_cursor(&self) -> Result<()> {
        let controlling = matches!(self.session_view, SessionView::Negotiated { .. })
            && self
                .session
                .as_ref()
                .is_some_and(|active| !active.watch_only);
        crate::ui::cursor::set_policy(sess::cursor_policy(
            self.quality.mouse_mode.as_deref(),
            self.remote_cursor.as_ref(),
            controlling,
        ));
        if self
            .immersive_window
            .as_ref()
            .is_some_and(|imm| imm.is_foreground_with_cursor_in_bounds())
        {
            crate::ui::cursor::apply_immersive_current();
        }
        Ok(())
    }

    /// 状态条的「静音」开关被点了一下：按钮的选中态就是用户要的状态，照它生效。
    ///
    /// 对端有没有在发声音这里不知道（core 没有这方面的通知），所以按钮常在：对端不发声音时
    /// 点它没有可听的变化，状态照样记下来。
    pub(crate) fn on_session_mute_clicked(&mut self) -> Result<()> {
        let muted = self
            .find_opt::<ToggleButton>("SessionMute")
            .and_then(|toggle| toggle.IsChecked().ok())
            .and_then(|checked| checked.Value().ok())
            .unwrap_or(false);
        self.set_audio_muted(muted)
    }

    /// 静音 / 恢复远端声音：有会话就下发（core 同时让被控端暂停 / 恢复编码音频）；偏好落盘，
    /// 下次连接沿用。
    pub(crate) fn set_audio_muted(&mut self, muted: bool) -> Result<()> {
        if muted != self.chrome.local_prefs.audio_muted {
            self.chrome.local_prefs.audio_muted = muted;
            self.save_local_prefs()?;
        }
        if let Some(active) = self.session.as_ref() {
            tracing::info!("[session] 远端声音：SetAudioMuted {{ muted: {muted} }}");
            active.handle.send(SessionCommand::SetAudioMuted { muted });
        }
        self.sync_mute_button()?;
        self.sync_quality_menu()
    }

    /// 「静音」开关的外观跟着偏好走：选中 = 静音（喇叭划线），否则是喇叭。
    pub(crate) fn sync_mute_button(&self) -> Result<()> {
        if self.session_host.is_none() {
            return Ok(());
        }
        let muted = self.chrome.local_prefs.audio_muted;
        self.set_checked_named("SessionMute", muted)?;
        self.set_icon(
            "SessionMuteGlyph",
            if muted { "volume-x" } else { "volume-2" },
        )?;
        let text = if muted {
            "已静音（点击恢复远端声音）"
        } else {
            "静音远端声音"
        };
        self.tooltip("SessionMute", text)?;
        let toggle: UIElement = self.find("SessionMute")?;
        windows::UI::Xaml::Automation::AutomationProperties::SetName(&toggle, text)?;
        Ok(())
    }

    /// 退出前的收尾（主窗口的消息循环结束之后调用）：断开会话、销毁会话窗口。
    /// 会话窗口是独立的顶层窗口，必须在界面框架关闭之前自己销毁，否则进程会在系统的输入组件里
    /// 快速失败退出。
    fn close_session_windows(&mut self) {
        if let Some(mut subs) = self.panel_layout_subs.take() {
            subs.revoke();
        }
        if let Some(mut subs) = self.panel_pointer_subs.take() {
            subs.revoke();
        }
        // 先发起独立全屏两阶段退役（停止输入、隐藏并由 `retiring_immersive` 跟踪交换链释放，§5.4.3）
        self.start_retiring_active_immersive(false);
        if let Some(ui_handle) = self.ui_panel_surface.take() {
            ui_handle.state().control().hud().set_visible(false);
            ui_handle.state().clear_pending_retarget();
            // 若没有正在退役中的全屏窗口依赖该 surface_state 的唤醒器，则清除唤醒器
            if self.retiring_immersive.is_none() {
                ui_handle.state().set_ui_waker(None);
            }
            if let Some(panel) = self.find_opt::<SwapChainPanel>("SessionPanel") {
                crate::media::graphics::unbind_panel_swapchain(&panel);
            }
        }
        self.session_panel_raw = None;
        self.tool_panel_visible = false;
        self.tool_splitter_drag = None;
        self.stage_sync.detach_window();
        crate::ui::shortcut_hook::set_overlay_open(false);
        if let Some(host) = self.session_host.take() {
            host.close();
        }
        // 在 session_host 释放后再同步钩子：无残留已吞键时立即卸载，仍有物理键按住时走安全延迟卸载。
        self.sync_pointer_context();
    }

    pub fn shutdown(&mut self) -> Result<()> {
        self.stop_agent_sync();
        self.auth.stop_maintainer();
        // 独立回退模式下处理 OS 注销/关机：注销发 SessionSwitching 供主控无缝重连，关机发 Normal
        if !self.proxy_mode
            && crate::ui::shell::exit_kind() == crate::ui::shell::ExitKind::OsSessionEnding
        {
            let reason = if crate::ui::shell::is_os_session_logoff() {
                rc_session::proto::ByeReason::SessionSwitching
            } else {
                rc_session::proto::ByeReason::Normal
            };
            self.host_rt.stop_with_reason(reason);
            self.runtime.stop();
        }
        self.cancel_in_flight_connect();
        self.cancel_host_start_if_any();
        self.cancel_vdd_download_if_any();
        self.session_switch_reconnect = None;
        self.pending_reconnect_tick = None;
        self.release_pressed_input();
        if let Some(active) = self.session.as_ref() {
            let _ = self.window_mode.cancel_active_drops(&active.handle);
        }
        self.window_mode.reset();
        // 先分离并关闭独立远程终端窗口（发 Detach 保留远端后台 PTY，且必须在 WindowsXamlManager 析构前完成）
        self.close_terminal_window(true);
        if let Some(active) = self.session.take() {
            sess::disconnect_and_detach(active.handle);
        }
        self.stage_sync.clear_session();
        self.sync_pointer_context();
        // 消息循环已结束：不等待消息/渲染锁/定时器，幂等收尾独立全屏窗口后再关闭会话宿主（§5.4.3）
        self.finalize_immersive_after_pump_exit();
        self.close_session_windows();
        // 消息泵已退出，无条件卸载低级钩子防止进程收尾残留。
        crate::ui::shortcut_hook::uninstall();
        // 先撤掉系统网络变化监听：它的回调还挂着往事件通道发消息，得赶在界面框架收尾之前
        self.net_monitor.take();
        // 显式摘除更新说明富文本中已注册的 Hyperlink.Click 句柄，避免回调闭包滞留到 XAML 宿主析构之后
        self.chrome.update_notes_cache.clear_handlers();
        Ok(())
    }

    /// 发起连接（设备行「连接」、设备码框、收藏、自动重连都走这里）。
    ///
    /// 目标正被别的设备控制着时先问要不要接管：直接连会被服务端以「目标设备正在被控制」
    /// 拒绝；接管则把现有的控制端断开。名单过期、没拦住的情况在连接失败后补问
    /// （见 `Event::SessionLaunched`）。
    pub(crate) fn prepare_controlled_launch(
        &mut self,
        code: &str,
        watch_only_override: Option<bool>,
        launch_target: Option<crate::app::actions::LaunchUiTarget>,
    ) -> Result<bool> {
        if !self.check_signaling_ready()? || !self.guard_remote_control_target(code)? {
            self.pending_launch_target = None;
            return Ok(false);
        }
        let self_id = self.effective_signal_device_id();
        let controllers = self.controlled.get(code).map(Vec::as_slice).unwrap_or(&[]);
        if sess::takeover_needed(controllers, self_id.as_deref()) {
            // 触发接管前同步记录启动目标，确认接管后可按原模式继续
            self.pending_launch_target = launch_target;
            self.open_takeover_prompt(code, None, watch_only_override)?;
            return Ok(false);
        }
        self.pending_launch_target = launch_target;
        Ok(true)
    }

    pub(crate) fn sync_proxy_hide_guard(&self) {
        self.sync_close_ui_only_guard();
    }

    pub(crate) fn device_name_by_id(&self, code: &str) -> String {
        self.devices
            .iter()
            .find(|d| d.device_id == code)
            .map(|d| self.device_name_of(d))
            .unwrap_or_else(|| code.to_string())
    }

    pub(crate) fn start_session(&mut self, code: &str) -> Result<()> {
        if let Some(active) = self.session.as_ref() {
            if active.target_id == code && active.handle.is_running() {
                if active.tools_only || self.session_host.is_none() {
                    return self.upgrade_current_session_to_desktop(Some(false));
                }
                return self.focus_session_window();
            }
        }
        if !self.prepare_controlled_launch(
            code,
            None,
            Some(crate::app::actions::LaunchUiTarget::Desktop),
        )? {
            return Ok(());
        }
        self.session_switch_reconnect = None;
        self.pending_reconnect_tick = None;
        self.launch_session_with_options(
            code,
            false,
            None,
            false,
            crate::app::actions::LaunchUiTarget::Desktop,
        )
    }

    /// 以仅观看模式连接指定设备（供 P1/O1 观看桌面入口调用）。
    pub(crate) fn start_watch_session(&mut self, code: &str) -> Result<()> {
        if let Some(active) = self.session.as_ref() {
            if active.target_id == code && active.handle.is_running() {
                if active.tools_only || self.session_host.is_none() {
                    return self.upgrade_current_session_to_desktop(Some(true));
                }
                return self.focus_session_window();
            }
        }
        if !self.prepare_controlled_launch(
            code,
            Some(true),
            Some(crate::app::actions::LaunchUiTarget::Desktop),
        )? {
            return Ok(());
        }
        self.session_switch_reconnect = None;
        self.pending_reconnect_tick = None;
        self.launch_session_with_options(
            code,
            false,
            Some(true),
            false,
            crate::app::actions::LaunchUiTarget::Desktop,
        )
    }

    /// 针对目标设备打开工具（`0` 路由至独立远程终端窗口；`1` 文件 / `2` 端口映射打开会话窗工具抽屉）。
    pub(crate) fn start_tool_for_device(&mut self, code: &str, tab: u8) -> Result<()> {
        if tab == 0 {
            return self.open_terminal_for_device(code);
        }
        let same_running = self
            .session
            .as_ref()
            .is_some_and(|s| s.target_id == code && s.handle.is_running());
        if same_running {
            self.pending_launch_target = None;
            if self.session_host.is_none() {
                let target_name = self
                    .session
                    .as_ref()
                    .map(|s| s.target_name.clone())
                    .unwrap_or_else(|| self.device_name_by_id(code));
                self.ensure_session_window(&target_name)?;
                self.apply_session_view();
                self.sync_quality_menu()?;
                self.sync_session_timer()?;
            }
            self.focus_session_window()?;
            if !self.tool_panel_visible {
                self.on_tool_toggle()?;
            }
            return self.on_tool_tab(tab);
        }
        let target = crate::app::actions::LaunchUiTarget::ToolPanel(tab);
        if !self.prepare_controlled_launch(code, Some(false), Some(target))? {
            return Ok(());
        }
        self.session_switch_reconnect = None;
        self.pending_reconnect_tick = None;
        self.launch_session_with_options(code, false, Some(false), true, target)
    }

    /// 执行一个「更多工具」：弹层的行与预览台工具条的槽位共用这一套分发
    /// （能不能用见 [`pages::chrome::more_tool_enabled`]，调用方先核过）。
    pub(crate) fn run_more_tool(&mut self, code: &str, key: &str) -> Result<()> {
        match key {
            "files" => self.start_tool_for_device(code, 1),
            "watch" => self.start_watch_session(code),
            "terminal" => self.start_tool_for_device(code, 0),
            "portmap" => self.start_tool_for_device(code, 2),
            // 远程开机：复用 WolWake（经信令转发唤醒请求；入口的置灰条件已经确认
            // 被控端开启了远程开机）
            "wol" => self.on_click(Action::WolWake(code.to_string())),
            "reboot" => {
                self.open_power_confirm(code, rc_client_core::platform::PowerActionKind::Reboot)
            }
            "shutdown" => {
                self.open_power_confirm(code, rc_client_core::platform::PowerActionKind::Shutdown)
            }
            _ => Ok(()),
        }
    }

    /// 将正在运行的纯工具/无头终端会话原地热升级为完整远程桌面会话（不断开连接与现有工具）。
    pub(crate) fn upgrade_current_session_to_desktop(
        &mut self,
        watch_only_override: Option<bool>,
    ) -> Result<()> {
        let Some((target_name, can_upgrade)) = self.session.as_ref().map(|s| {
            (
                s.target_name.clone(),
                s.handle.is_running() && (s.tools_only || self.session_host.is_none()),
            )
        }) else {
            return Ok(());
        };
        if !can_upgrade {
            return Ok(());
        }
        self.pending_launch_target = None;
        if self.session_host.is_none() {
            self.ensure_session_window(&target_name)?;
        }
        self.release_pressed_input();
        self.host_screen_hint.reset();
        self.stage_sync
            .switch_target(rc_render_win::panel::RenderTargetKind::Panel);
        let upgrade_surface = if self.try_rebind_preserved_panel_surface()? {
            None
        } else {
            Some(self.session_surface()?)
        };
        let mut watch_only_updated = None;
        if let Some(active) = self.session.as_mut() {
            if let Some(watch_only) = watch_only_override {
                if active.watch_only != watch_only {
                    active.watch_only = watch_only;
                    active.handle.set_watch_only(watch_only);
                    watch_only_updated = Some(watch_only);
                }
            }
            let still_refinement = {
                let prefs = self.prefs.lock().unwrap();
                if prefs.still_refinement_user_override {
                    prefs.still_refinement_enabled
                } else {
                    let effective_bps = if prefs.bitrate_preset == "auto" && !active.watch_only {
                        if active.auto_bitrate_sent_bps > 0 {
                            active.auto_bitrate_sent_bps
                        } else if self.quality.width > 0
                            && self.quality.height > 0
                            && self.quality.fps > 0
                        {
                            sess::recommended_auto_bitrate(
                                self.quality.width,
                                self.quality.height,
                                self.quality.fps,
                            )
                        } else {
                            sess::auto_start_bitrate_bps()
                        }
                    } else {
                        sess::bitrate_preset_to_bps(&prefs.bitrate_preset)
                    };
                    rc_client_core::app_prefs::default_still_refinement_for_bitrate(effective_bps)
                }
            };
            active.still_refinement_enabled = still_refinement;
            active.handle.set_still_refinement_enabled(still_refinement);
            active.handle.upgrade_to_desktop(upgrade_surface);
        }
        if let Some(watch_only) = watch_only_updated {
            self.window_mode
                .set_watch_only(watch_only, self.session.as_ref().map(|a| &a.handle));
        }
        self.sync_terminal_allowed();
        if !self.client_lock.locked {
            let snap = rc_win32core::keyboard::keyboard_lock_state();
            if let Some(active) = self.session.as_ref() {
                active.handle.sync_lock_state(
                    Some(snap.caps_lock),
                    Some(snap.num_lock),
                    Some(snap.scroll_lock),
                );
            }
        }
        self.last_connect_tools_only = false;
        self.session_view = SessionView::Connecting("正在开启远程桌面画面…".to_string());
        self.apply_session_view();
        self.sync_terminal_window_ui()?;
        self.focus_session_window()?;
        self.show_session_toast("正在无断开切换至远程桌面…")
    }

    /// 将当前会话窗口（或活跃沉浸全屏窗口 / 独立终端窗口）恢复并聚焦到前台。
    pub(crate) fn focus_session_window(&mut self) -> Result<()> {
        if let Some(imm) = self.immersive_window.as_ref() {
            imm.bring_to_foreground();
            return Ok(());
        }
        if self.session_host.is_none() {
            if let Some(th) = self.term.host.as_ref() {
                th.show();
            }
            return Ok(());
        }
        let Some(host) = self.session_host.as_ref() else {
            return Ok(());
        };
        host.show();
        if !crate::ui::no_activate() {
            unsafe {
                let hwnd = host.hwnd();
                if windows::Win32::UI::WindowsAndMessaging::IsIconic(hwnd).as_bool() {
                    let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                        hwnd,
                        windows::Win32::UI::WindowsAndMessaging::SW_RESTORE,
                    );
                }
                let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd);
            }
        }
        Ok(())
    }

    fn check_signaling_ready(&self) -> Result<bool> {
        if !self.logged_in {
            self.label("AssistError", "请先登录。")?;
            return Ok(false);
        }
        if self.effective_signal_device_id().is_none() {
            self.label("AssistError", "信令尚未在线，请稍候重试。")?;
            return Ok(false);
        }
        Ok(true)
    }

    /// 严格拦截本机与未开启「允许被远程控制」的设备，防止通过任何快捷入口强行连入。
    fn guard_remote_control_target(&mut self, code: &str) -> Result<bool> {
        let local_id = self.auth.server_config().cached_device_id;
        let is_local = local_id.as_deref() == Some(code);
        if is_local {
            self.show_toast("不能远程控制当前本机设备")?;
            return Ok(false);
        }
        if let Some(device) = self.devices.iter().find(|d| d.device_id == code) {
            if !super::devices::can_enter_device_control_page(device, false) {
                self.show_toast("该设备未开启「允许被远程控制」，无法发起连接")?;
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn build_connect_params(
        &mut self,
        lan_code: Option<&str>,
        watch_only_override: Option<bool>,
        tools_only: bool,
    ) -> sess::ConnectParams {
        let password = self
            .find_opt::<PasswordBox>("PeerPasswordBox")
            .map(|box_| box_.Password().unwrap_or_default().to_string())
            .filter(|p| !p.is_empty());
        // M3.3：仅观看勾选框读取（或由 P1/O1 入口显式覆写）
        let watch_only = watch_only_override.unwrap_or_else(|| {
            self.find_opt::<windows::UI::Xaml::Controls::CheckBox>("WatchOnlyCheck")
                .and_then(|c| {
                    c.cast::<windows::UI::Xaml::Controls::Primitives::ToggleButton>()
                        .ok()
                })
                .and_then(|t| t.IsChecked().ok())
                .and_then(|v| v.Value().ok())
                .unwrap_or(false)
        });
        self.peer_watch_only = watch_only;
        let (
            bitrate_preset,
            fps,
            initial_mouse_mode,
            still_refinement_enabled,
            codec_selection_pref,
            connection_mode,
        ) = {
            let prefs = self.prefs.lock().unwrap();
            let still_refine = Self::resolve_initial_still_refinement(&prefs);
            let (fps, initial_mouse_mode) = sess::resolve_connect_stream_prefs(&prefs, watch_only);
            (
                prefs.bitrate_preset.clone(),
                fps,
                initial_mouse_mode,
                still_refine,
                prefs.codec_selection_pref,
                prefs.connection_mode,
            )
        };
        let lan_direct_addrs = if self.proxy_mode
            || connection_mode == rc_client_core::app_prefs::ConnectionMode::TcpRelay
        {
            // 代理模式下不在 UI 线程同步阻塞管道查询 LAN 候选，移至 launch_session_with_options 后台线程
            Vec::new()
        } else {
            lan_code
                .map(|code| self.runtime.lookup_lan_addrs(code))
                .unwrap_or_default()
        };
        let lan_direct = lan_direct_addrs.first().map(ToString::to_string);
        sess::ConnectParams {
            password,
            watch_only,
            bitrate_bps: sess::bitrate_preset_to_bps(&bitrate_preset),
            fps,
            initial_mouse_mode,
            lan_direct,
            lan_direct_addrs,
            signal_client: if self.proxy_mode {
                None
            } else {
                self.runtime.signal_client()
            },
            signaling_proxy: self.proxy_mode.then(|| {
                std::sync::Arc::new(
                    rc_appcore::signaling_proxy::WinAgentIpcSignalingProxy::default_agent(),
                )
                    as std::sync::Arc<dyn rc_client_core::session_bridge::SessionSignalingProxy>
            }),
            // core v0.2.8：告诉被控端是谁在控制（设备码 + 计算机名）
            self_device_id: self.effective_signal_device_id(),
            self_device_name: sess::local_device_name(),
            still_refinement_enabled,
            codec_selection_pref,
            connection_mode,
            tools_only,
        }
    }

    fn begin_connect_attempt(
        &mut self,
        target_id: String,
        watch_only: bool,
        tools_only: bool,
    ) -> (u64, Arc<AtomicBool>) {
        self.cancel_in_flight_connect();
        self.release_pressed_input();
        if self.immersive_window.is_some() {
            self.fullscreen = false;
            self.leave_immersive_fullscreen();
        }
        if let Some(prev) = self.session.take() {
            sess::disconnect_and_detach(prev.handle);
        }
        // 新建底层连接前无条件释放旧会话持有的 panel surface（含 session_host 复用场景），防止新会话热升级桌面误复用旧交换链黑屏
        if let Some(ui_handle) = self.ui_panel_surface.take() {
            ui_handle.state().control().hud().set_visible(false);
            if self.retiring_immersive.is_none() {
                ui_handle.state().clear_pending_retarget();
                ui_handle.state().set_ui_waker(None);
            }
            if let Some(panel) = self.find_opt::<SwapChainPanel>("SessionPanel") {
                crate::media::graphics::unbind_panel_swapchain(&panel);
            }
        }
        self.session_panel_raw = None;
        self.stage_sync.begin_new_session();
        self.remote_update.reset_session();
        let _ = self.sync_remote_update_ui();
        self.sync_pointer_context();
        // 换目标重连：上一个会话的工具面板（远端目录/待确认浮层/端口映射/冲突队列）一并作废；
        // 同目标自动重连保留窗口模式 `desired_open_apps` 以便重连后自动恢复
        self.reset_tool_panels_for_session_change();
        self.window_mode.on_begin_connect(&target_id);
        self.pending_reconnect_tick = None;
        // 仅在本次拨号属于同目标在途常规自动重连时保留尝试计数，人工发起新连接一律重置 8 阶预算
        if !self.auto_reconnect_in_flight
            || self.reconnect_target.as_deref() != Some(target_id.as_str())
        {
            self.auto_reconnect_in_flight = false;
            self.reconnect_attempts = 0;
            self.reconnect_target = None;
        }
        // 仅在本次拨号属于同一目标与同模式的 SessionSwitching 在途重试时保留上下文，否则由新一轮人工连接清空
        if self.session_switch_reconnect.as_ref().is_some_and(|sw| {
            sw.target_id != target_id
                || sw.watch_only != watch_only
                || sw.tools_only != tools_only
                || !sw.in_flight_attempt
        }) {
            self.session_switch_reconnect = None;
        }
        self.manual_disconnect = false;
        self.host_unlock_caps = None;
        self.desktop_unlock_in_flight = false;
        self.on_auto_unlock_session_ended();
        let cancel = Arc::new(AtomicBool::new(false));
        self.connect_cancel_flag = Some(Arc::clone(&cancel));
        self.reset_terminal_for_new_connect(&target_id);
        self.last_connect_target = Some((target_id, watch_only));
        self.last_connect_tools_only = tools_only;
        self.session_ended_busy_controlled = false;
        self.session_seen_connected = false;
        self.session_preempted = false;
        self.session_adaptive_notice_key.clear();
        self.session_codec_feedback_key.clear();
        self.quality.codec_choice = None;
        self.quality.advisory = Default::default();
        self.quality.peer_supports_still_refinement = None;
        self.quality.peer_true_rgb_capture = None;
        self.quality.mouse_mode = None;
        self.session_started_tick = 0;
        self.session_clipboard_enabled = true;
        {
            let p = self.prefs.lock().unwrap();
            // 会话生效防窥与静音态以被控端确认为准：连接前绝不预填持久化偏好，避免出现未生效的伪态（对齐 macOS）。
            self.session_privacy_mode = "off".to_string();
            self.session_privacy_preset =
                sess::normalize_privacy_preset(&p.privacy_preset).to_string();
            self.session_privacy_supported = true;
            self.initial_session_prefs_applied = false;
            self.unlock_privacy_default_init = false;
            self.privacy_image_op_seq = self.privacy_image_op_seq.wrapping_add(1);
            self.session_host_muted = false;
            self.session_host_restore_audio = p.host_restore_audio_on_exit;
        }
        (self.connect_attempt_id, cancel)
    }

    fn prepare_session_window(
        &mut self,
        title: &str,
        connecting_label: &str,
        tools_only: bool,
        launch_target: crate::app::actions::LaunchUiTarget,
    ) -> Result<Option<PreallocatedRenderSurface>> {
        // 新会话前清理上一次屏幕挂起与接管标记
        self.host_screen_hint.reset();
        self.host_unlock_caps = None;
        self.desktop_unlock_in_flight = false;
        self.session_preempted = false;
        self.session_ended_busy_controlled = false;
        self.remote_cursor = None;
        self.session_hud = None;
        self.session_net_diag = None;
        crate::ui::cursor::reset();
        self.session_view = SessionView::Connecting(connecting_label.to_string());
        if launch_target == crate::app::actions::LaunchUiTarget::HeadlessTerminal {
            if self.session_host.is_some() || self.ui_panel_surface.is_some() {
                self.close_session_windows();
            }
            self.ensure_terminal_window(title)?;
            return Ok(None);
        }
        self.ensure_session_window(title)?;
        self.apply_session_view();
        if tools_only {
            Ok(None)
        } else {
            self.session_surface().map(Some)
        }
    }

    /// 真正发起连接：按 `launch_target` 准备桌面窗或独立终端窗，后台线程向服务端要连接凭据。
    pub(crate) fn launch_session_with_options(
        &mut self,
        code: &str,
        takeover: bool,
        watch_only_override: Option<bool>,
        tools_only: bool,
        launch_target: crate::app::actions::LaunchUiTarget,
    ) -> Result<()> {
        // 接管确认框开着的时候登录态可能已经变了（登出、被顶下线）
        if !self.check_signaling_ready()? {
            self.pending_launch_target = None;
            if self.term.host.is_some()
                && self.session.is_none()
                && self.connect_cancel_flag.is_none()
                && self.pending_reconnect_tick.is_none()
            {
                let _ = self.on_terminal_session_disconnected("信令尚未在线，请稍候重试", false);
            }
            return Ok(());
        }
        let params = self.build_connect_params(Some(code), watch_only_override, tools_only);
        let name = self.device_name_by_id(code);
        let (attempt_id, cancel) =
            self.begin_connect_attempt(code.to_string(), params.watch_only, tools_only);
        let connecting_label = if takeover {
            "正在接管…"
        } else if tools_only {
            "正在连接工具通道…"
        } else {
            "正在连接…"
        };
        let surface =
            self.prepare_session_window(&name, connecting_label, tools_only, launch_target)?;
        let manager = self.auth.manager();
        let server_path = self.auth.server_path();
        let runtime = Arc::clone(&self.runtime);
        let proxy_mode = self.proxy_mode;
        let proxy_req_id = if proxy_mode {
            Some(self.proxy_view.allocate_connect_request_id())
        } else {
            None
        };
        let events = self.sender();
        let code = code.to_string();
        let connection_mode = params.connection_mode;
        let mut params = params;
        thread::spawn(move || {
            // build_mtls() 前先自愈本地公开设备证书，防第 7 天续签窗口导致出站 mTLS 握手失败
            crate::biz::daemon_auth::ensure_mtls_certs_fresh_before_connect(&manager, &server_path);
            let result = if proxy_mode {
                if connection_mode != rc_client_core::app_prefs::ConnectionMode::TcpRelay {
                    let addrs = crate::biz::agent_proxy::proxy_lookup_lan_addrs(&code);
                    params.lan_direct = addrs.first().map(ToString::to_string);
                    params.lan_direct_addrs = addrs;
                }
                crate::biz::agent_proxy::proxy_request_connect(
                    proxy_req_id.unwrap_or(1),
                    &code,
                    sess::CONNECT_TIMEOUT,
                    takeover,
                    connection_mode,
                    &cancel,
                )
                .and_then(|grant| sess::build_session_config(&manager, grant, &params))
            } else {
                runtime
                    .request_connect_with_mode_cancellable(
                        &code,
                        sess::CONNECT_TIMEOUT,
                        takeover,
                        connection_mode,
                        &cancel,
                    )
                    .and_then(|grant| sess::build_session_config(&manager, grant, &params))
            };
            let outcome = if cancel.load(Ordering::Relaxed) {
                Err("已取消连接".to_string())
            } else {
                match result {
                    // 线程创建失败返回错误而不是 panic（core v0.2.74：panic = "abort" 下
                    // spawn 会直接中止进程，对齐 macOS / android 的零 panic 消费）
                    Ok(cfg) => SessionHandle::try_spawn_with_surface(cfg, surface)
                        .map_err(|err| format!("会话线程启动失败：{err}")),
                    Err(err) => Err(err),
                }
            };
            events.send(Event::SessionLaunched(
                Box::new(SessionLaunchOutcome {
                    result: outcome,
                    target_id: code,
                    target_name: name,
                    takeover,
                    attempt_id,
                    tools_only,
                    launch_target,
                    watch_only: params.watch_only,
                    still_refinement_enabled: params.still_refinement_enabled,
                }),
                String::new(),
                String::new(),
            ));
        });
        Ok(())
    }

    /// 舞台「取消连接」：通知信令发送 `ConnectCancel`，并立即将等待面切换为可重连/关闭态。
    pub(crate) fn cancel_pending_connect(&mut self) -> Result<()> {
        self.cancel_in_flight_connect();
        self.session_switch_reconnect = None;
        self.auto_reconnect_in_flight = false;
        self.reconnect_attempts = 0;
        self.reconnect_target = None;
        self.pending_reconnect_tick = None;
        self.manual_disconnect = true;
        self.release_pressed_input();
        if let Some(active) = self.session.as_ref() {
            let _ = self.window_mode.cancel_active_drops(&active.handle);
        }
        self.window_mode.reset();
        if let Some(active) = self.session.take() {
            sess::disconnect_and_detach(active.handle);
        }
        self.stage_sync.clear_session();
        self.sync_pointer_context();
        // 取消连接：上个会话的冲突队列与占位记录一并作废（#38）
        self.host_screen_hint.reset();
        self.host_unlock_caps = None;
        self.desktop_unlock_in_flight = false;
        self.remote_update.reset_session();
        let _ = self.sync_remote_update_ui();
        self.on_auto_unlock_session_ended();
        self.reset_tool_panels_for_session_change();
        self.session_ended_busy_controlled = false;
        self.pending_launch_target = None;
        self.session_view = SessionView::Ended("已取消连接".to_string());
        self.apply_session_view();
        if self.term.host.is_some() {
            self.term.last_session_running = false;
            let _ = self.on_terminal_session_disconnected("已取消连接", false);
        }
        self.render_p2_session_bar()?;
        if self.page == super::super::Page::DeviceDetail {
            self.render_p1()?;
        }
        Ok(())
    }

    /// 切换会话连接路由模式（自动 / 仅 P2P / TCP 中继）。
    pub(crate) fn switch_session_connection_mode(&mut self, mode: ConnectionMode) -> Result<()> {
        let mode_str = match mode {
            ConnectionMode::Auto => "auto",
            ConnectionMode::P2pOnly => "p2p_only",
            ConnectionMode::TcpRelay => "tcp_relay",
        }
        .to_string();
        self.save_prefs_patch(|prefs| {
            prefs.apply_stream_patch(StreamPrefsPatch {
                connection_mode: Some(mode_str.clone()),
                ..Default::default()
            })
        })?;
        let _ = self.set_combo_index(
            "DefaultConnModeBox",
            match mode {
                ConnectionMode::Auto => 0,
                ConnectionMode::P2pOnly => 1,
                ConnectionMode::TcpRelay => 2,
            },
        );
        self.sync_quality_menu()?;
        let label = match mode {
            ConnectionMode::Auto => "自动",
            ConnectionMode::P2pOnly => "仅 P2P",
            ConnectionMode::TcpRelay => "TCP 中继",
        };
        if matches!(self.session_view, SessionView::Negotiated { .. }) {
            self.show_session_toast(&format!("已切换连接模式：{label}，正在重新连接…"))?;
            return self.trigger_stage_reconnect(Some(false));
        }
        self.show_session_toast(&format!("已选定连接模式：{label}"))
    }

    /// 舞台常驻重连 / 接管，或顶栏点击重连。
    pub(crate) fn trigger_stage_reconnect(&mut self, force_takeover: Option<bool>) -> Result<()> {
        let takeover =
            force_takeover.unwrap_or(self.session_preempted || self.session_ended_busy_controlled);
        let launch_target = if self.last_connect_tools_only && self.session_host.is_none() {
            crate::app::actions::LaunchUiTarget::HeadlessTerminal
        } else if self.last_connect_tools_only {
            crate::app::actions::LaunchUiTarget::ToolPanel(self.tool_tab.max(1))
        } else {
            crate::app::actions::LaunchUiTarget::Desktop
        };
        if let Some((target_id, watch_only)) = self.last_connect_target.clone() {
            return self.launch_session_with_options(
                &target_id,
                takeover,
                Some(watch_only),
                self.last_connect_tools_only,
                launch_target,
            );
        }
        if let Some(target_id) = self.session.as_ref().map(|s| s.target_id.clone()) {
            return self.launch_session_with_options(
                &target_id,
                takeover,
                None,
                self.last_connect_tools_only,
                launch_target,
            );
        }
        Ok(())
    }

    /// 断开并关闭会话窗口：释放输入、按设置决定是否锁屏并销毁独立窗口。
    pub(crate) fn stage_close_action(&mut self, apply_lock_on_exit: bool) -> Result<()> {
        self.pending_launch_target = None;
        self.release_pressed_input();
        if let Some(active) = self.session.as_ref() {
            let _ = self.window_mode.cancel_active_drops(&active.handle);
        }
        self.window_mode.reset();
        self.manual_disconnect = true;
        self.session_switch_reconnect = None;
        self.pending_reconnect_tick = None;
        self.cancel_in_flight_connect();
        let lock_on_exit = apply_lock_on_exit && self.prefs.lock().unwrap().lock_on_exit;
        // §5.4.3：关会话时先启动独立全屏两阶段退役再断开会话，确保渲染器析构回执能由 retiring_immersive 接住
        self.start_retiring_active_immersive(false);
        if let Some(active) = self.session.take() {
            // 仅观看的会话没有控制权，不锁定远端屏幕（与 macOS 一致）
            if lock_on_exit && !active.watch_only {
                active.handle.request_lock_on_disconnect();
            }
            sess::disconnect_and_detach(active.handle);
        }
        self.stage_sync.clear_session();
        self.remote_update.reset_session();
        let _ = self.sync_remote_update_ui();
        self.sync_pointer_context();
        self.reset_tools_state();
        self.close_session_windows();
        if self.term.host.is_some() {
            let need_final_disconnect = self.term.last_session_running
                || (self.takeover_target.is_none()
                    && self.term.manager.notice_message.is_some()
                    && !self.term.manager.notice_allow_reconnect);
            if need_final_disconnect {
                self.term.last_session_running = false;
                let reason = if self.term.manager.last_ended_reason.is_empty() {
                    "连接已断开".to_string()
                } else {
                    self.term.manager.last_ended_reason.clone()
                };
                let _ = self.on_terminal_session_disconnected(&reason, false);
            } else {
                let _ = self.sync_terminal_window_ui();
            }
        }
        self.fullscreen = false;
        self.session_view = SessionView::Idle;
        self.session_hud = None;
        self.session_net_diag = None;
        self.host_screen_hint.reset();
        self.session_seen_connected = false;
        self.session_toast_until = None;
        self.session_privacy_mode = "off".to_string();
        self.session_privacy_supported = true;
        self.session_host_muted = false;
        self.quality.advisory = Default::default();
        self.quality.peer_supports_still_refinement = None;
        self.quality.peer_true_rgb_capture = None;
        self.auto_reconnect_in_flight = false;
        self.reconnect_attempts = 0;
        self.reconnect_target = None;
        self.initial_session_prefs_applied = false;
        self.unlock_privacy_default_init = false;
        self.privacy_image_op_seq = self.privacy_image_op_seq.wrapping_add(1);
        self.host_unlock_caps = None;
        self.desktop_unlock_in_flight = false;
        self.on_auto_unlock_session_ended();
        self.render_p2_session_bar()?;
        if self.page == super::super::Page::DeviceDetail {
            self.render_p1()?;
        }
        Ok(())
    }

    /// S2 安全气泡内防窥模式下拉变更回调。
    pub(crate) fn on_sec_privacy_combo_changed(&mut self) -> Result<()> {
        if self
            .session_security_ui_suppress
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(());
        }
        let Some(idx) = self.combo_index("SecPrivacyCombo") else {
            return Ok(());
        };
        let mode = match idx {
            0 => "privacy",
            1 => "black",
            _ => "off",
        };
        if mode == self.session_privacy_mode {
            return Ok(());
        }
        self.apply_privacy_mode_and_send(mode, None)
    }

    /// S3 控制中心：切换本地/会话观看模式（只读不发送输入）。
    pub(crate) fn toggle_session_watch_only(&mut self) -> Result<()> {
        let Some(current) = self.session.as_ref().map(|s| s.watch_only) else {
            return Ok(());
        };
        let started_watch_only = self.last_connect_target.as_ref().is_some_and(|t| t.1);
        if current && started_watch_only {
            if let Some((target_id, _)) = self.last_connect_target.clone() {
                self.show_session_toast("正在切换为控制模式重新连接…")?;
                return self.launch_session_with_options(
                    &target_id,
                    false,
                    Some(false),
                    self.last_connect_tools_only,
                    crate::app::actions::LaunchUiTarget::Desktop,
                );
            }
        }
        let next = !current;
        if next {
            self.release_pressed_input();
            let _ = self.set_visible("PrivacyPreviewOverlay", false);
            let _ = self.set_visible("PrivacyModalOverlay", false);
            self.privacy_image_op_seq = self.privacy_image_op_seq.wrapping_add(1);
        }
        if let Some(active) = self.session.as_mut() {
            active.watch_only = next;
            active.handle.set_watch_only(next);
        }
        self.window_mode
            .set_watch_only(next, self.session.as_ref().map(|a| &a.handle));
        if let SessionView::Negotiated { watch_only, .. } = &mut self.session_view {
            *watch_only = next;
        }
        self.stage_sync.bump_stream_gen();
        self.sync_pointer_context();
        self.apply_session_view();
        self.sync_stage_cursor()?;
        self.sync_quality_menu()?;
        let _ = self.sync_remote_update_ui();
        if next {
            self.file_browser.clear_transient_interactions();
            if self.session_host.is_some() {
                let _ = self.set_visible("PromptOverlay", false);
                let _ = self.set_visible("FileDeleteConfirmBar", false);
            }
        }
        let _ = self.sync_tool_actions();
        if !next {
            self.apply_saved_session_prefs_if_ready()?;
            self.try_restore_saved_portmaps();
            if self.tool_panel_visible && self.tool_tab == 1 {
                self.maybe_fetch_initial_remote_dir();
            }
        }
        self.sync_terminal_allowed();
        let _ = self.sync_terminal_window_ui();
        self.show_session_toast(if next {
            "已进入仅观看模式（暂停键鼠输入）"
        } else {
            "已恢复远程控制输入"
        })
    }

    /// 「接管设备」确认框：`note` 是连接失败时服务端给的说法（连接前拦下的没有）。
    pub(crate) fn open_takeover_prompt(
        &mut self,
        code: &str,
        note: Option<&str>,
        watch_only: Option<bool>,
    ) -> Result<()> {
        self.takeover_target = Some(code.to_string());
        self.takeover_watch_only = watch_only;
        let name = self
            .devices
            .iter()
            .find(|d| d.device_id == code)
            .map(|d| self.device_name_of(d))
            .unwrap_or_else(|| code.to_string());
        self.label(
            "TakeoverMessage",
            &format!("{name} 正在被远程控制。接管后，正在控制它的设备会被断开。"),
        )?;
        let who = self
            .controlled
            .get(code)
            .map(|controllers| sess::controller_list_text(controllers))
            .unwrap_or_default();
        let note = match note {
            Some(note) if !note.trim().is_empty() => note.to_string(),
            _ => String::new(),
        };
        self.label(
            "TakeoverNote",
            &format!(
                "正在控制它的设备：{}{}",
                if who.is_empty() { "未知" } else { &who },
                if note.is_empty() {
                    String::new()
                } else {
                    format!("（{note}）")
                }
            ),
        )?;
        // 彻底收尾旧会话、在途拨号与桌面切换退避，但保留本次接管待打开的启动目标
        let saved_target = self.pending_launch_target.take();
        let close_res = self.stage_close_action(false);
        self.pending_launch_target = saved_target;
        close_res?;
        // 若主窗口此前隐藏到托盘（例如从独立终端窗口触发重连遇接管），必须先唤回前台以展示接管确认弹窗
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::{
                IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
            };
            let _ = ShowWindow(
                self.hwnd,
                if IsIconic(self.hwnd).as_bool() {
                    SW_RESTORE
                } else {
                    SW_SHOW
                },
            );
            let _ = SetForegroundWindow(self.hwnd);
        }
        self.open_modal(super::chrome::Modal::Takeover, "接管设备")
    }

    pub(crate) fn apply_session_view(&mut self) {
        if self.session_host.is_none() {
            return;
        }
        let view = self.session_view.clone();
        let target = self
            .session
            .as_ref()
            .map(|s| s.target_name.clone())
            .or_else(|| self.last_connect_target.as_ref().map(|t| t.0.clone()))
            .unwrap_or_default();
        match &view {
            SessionView::Idle => {
                let _ = self.set_visible("SessionBackendChip", false);
                let _ = self.set_visible("SessionWatchPill", false);
                let _ = self.set_visible("SessionReconnect", false);
                let _ = self.set_visible("SessionConnectingActions", false);
                let _ = self.set_visible("SessionReconnectingActions", false);
                let _ = self.set_visible("SessionToolsOnlyCard", false);
                let _ = self.set_visible("SessionOverlayDesc", false);
                let _ = self.set_visible("SessionHudPanel", false);
                self.set_session_overlay("", false);
            }
            SessionView::Connecting(text) => {
                let _ = self.label(
                    "SessionStatus",
                    if target.is_empty() {
                        text.as_str()
                    } else {
                        target.as_str()
                    },
                );
                let _ = self.session_dot(PENDING_DOT);
                let _ = self.set_visible("SessionBackendChip", false);
                let _ = self.set_visible("SessionWatchPill", false);
                let _ = self.set_visible("SessionReconnect", false);
                let waiting_retry = self.pending_reconnect_tick.is_some();
                let _ = self.set_visible("SessionConnectingActions", !waiting_retry);
                let _ = self.set_visible("SessionReconnectingActions", waiting_retry);
                let _ = self.set_visible("SessionToolsOnlyCard", false);
                let _ = self.set_visible("SessionOverlayDesc", false);
                let _ = self.set_visible("SessionHudPanel", false);
                self.set_session_overlay(text, true);
            }
            SessionView::Negotiated {
                width,
                height,
                fps,
                transport,
                mtls_active: _,
                watch_only,
                ..
            } => {
                let is_tools_only = self.session.as_ref().is_some_and(|s| s.tools_only);
                // 状态条：左边放设备名，参数详情收进胶囊与顶部浮层
                let _ = self.label("SessionStatus", &target);
                let summary = if is_tools_only {
                    format!("纯工具会话 · {transport}")
                } else {
                    sess::session_summary(*width, *height, *fps, transport, *watch_only)
                };
                let _ = self.label("SessionBackend", &summary);
                let _ = self.set_visible("SessionBackendChip", true);
                let _ = self.set_visible("SessionWatchPill", *watch_only && !is_tools_only);
                let _ = self.set_visible("SessionReconnect", false);
                let _ = self.set_visible("SessionConnectingActions", false);
                let _ = self.set_visible("SessionReconnectingActions", false);
                let _ = self.set_visible("SessionOverlayDesc", false);
                let _ = self.session_dot(ONLINE_DOT);
                if is_tools_only {
                    self.set_session_overlay("", false);
                    let _ = self.set_visible("SessionToolsOnlyCard", true);
                    let _ = self.set_visible("SessionHudPanel", false);
                } else {
                    let _ = self.set_visible("SessionToolsOnlyCard", false);
                    match self.host_screen_hint.active_hint(std::time::Instant::now()) {
                        Some(hint) => self.set_session_overlay(hint, false),
                        None => self.set_session_overlay("", false),
                    }
                    self.apply_hud();
                }
            }
            SessionView::Ended(_) => {
                let status_label = if target.is_empty() {
                    "已断开".to_string()
                } else {
                    format!("{target} · 已断开")
                };
                let _ = self.label("SessionStatus", &status_label);
                let _ = self.session_dot(ENDED_DOT);
                let _ = self.set_visible("SessionBackendChip", false);
                let _ = self.set_visible("SessionWatchPill", false);
                let _ = self.set_visible("SessionToolsOnlyCard", false);
                let _ = self.set_visible("SessionHudPanel", false);
                if self.pending_reconnect_tick.is_some() {
                    let _ = self.set_visible("SessionConnectingActions", false);
                    let _ = self.set_visible("SessionReconnectingActions", true);
                    let _ = self.set_visible("SessionReconnect", false);
                    let _ = self.set_visible("SessionOverlayDesc", false);
                    let current = self.session_overlay_text();
                    let label = if current.is_empty() {
                        "正在自动重连…"
                    } else {
                        current.as_str()
                    };
                    self.set_session_overlay(label, true);
                } else {
                    // 断线且不再自动重连：会话由调用方直接断开并关窗，这里只把面板收干净
                    let _ = self.set_visible("SessionConnectingActions", false);
                    let _ = self.set_visible("SessionReconnectingActions", false);
                    let _ = self.set_visible("SessionReconnect", false);
                    let _ = self.set_visible("SessionOverlayDesc", false);
                    self.set_session_overlay("", false);
                }
            }
        }
    }

    /// HUD 快照 → 右下浮层（core 1s 节流；受设置页 show_hud 开关控制）。
    pub(crate) fn apply_hud(&mut self) {
        let negotiated = matches!(self.session_view, SessionView::Negotiated { .. });
        let show = self.prefs.lock().unwrap().show_hud;
        if !negotiated || !show {
            let _ = self.set_visible("SessionHudPanel", false);
            return;
        }
        let Some(snap) = self.session_hud.clone() else {
            return;
        };
        let _ = self.label(
            "SessionHud",
            &sess::format_hud_rich(&snap, self.quality.codec.as_deref()),
        );
        let _ = self.set_visible("SessionHudPanel", true);
    }

    /// 终端演示窗口（仅调试构建有）：没有会话，也没有真实被控端。
    #[cfg(debug_assertions)]
    pub(super) fn in_terminal_demo(&self) -> bool {
        self.terminal_demo.is_some()
    }

    /// 菜单里选了一项：预钳制后下发（与当前生效值一致时跳过，避免空切换）。
    pub(crate) fn on_stream_setting_picked(
        &mut self,
        setting: StreamSetting,
        index: usize,
    ) -> Result<()> {
        if !self.quality_menu_interactive() {
            return Ok(());
        }
        // 演示窗口：没有会话可下发，只挪菜单里的勾，也不动真实的偏好
        #[cfg(debug_assertions)]
        let demo = self.in_terminal_demo();
        #[cfg(not(debug_assertions))]
        let demo = false;
        // 这次选择要不要跟着重算自适应码率（流尺寸 / 帧率变了）
        let mut stream_changed = false;
        // 鼠标模式切换后需同步更新舞台光标
        let mut cursor_dirty = false;
        // 切换完成后的轻提示文案
        let mut toast_msg: Option<String> = None;
        // 自适应档这次下发的码率：记进偏好（0 = 固定档或没动）
        let mut auto_bps = 0;
        // 固定档位下发的码率
        let mut fixed_bps = 0;
        // 用户在流菜单中实际下发的分辨率 / 帧率 / 鼠标模式（用于会话外持久化到 AppPrefs）
        let mut persisted_res: Option<(u32, u32)> = None;
        let mut persisted_fps: Option<u32> = None;
        let mut persisted_mouse: Option<&'static str> = None;
        if let Some(active) = self.session.as_mut().filter(|_| !demo) {
            let handle = &active.handle;
            match setting {
                StreamSetting::Resolution | StreamSetting::Fps => {
                    // 分辨率：目标档位 + 当前帧率；帧率：宽高发 0——绝不能把当前逻辑分辨率
                    // 一并发回去，那会关掉被控端 Retina 的自动物理直出（core v0.2.9）
                    let request = if setting == StreamSetting::Resolution {
                        sess::resolution_request(index, &self.quality)
                    } else {
                        sess::fps_request(index, &self.quality_fps_options)
                    };
                    let Some((width, height, fps)) = request else {
                        return Ok(());
                    };
                    if sess::stream_request_unchanged((width, height, fps), &self.quality) {
                        return Ok(());
                    }
                    // 预钳制（ios 踩坑：越界静默无流，绝不直接透传）
                    let Some((width, height, fps)) =
                        sess::clamp_stream_request(width, height, fps, &self.quality)
                    else {
                        return Ok(());
                    };
                    // 帧率档宽高必须是 0（见 fps_request）：诊断时靠这一行核对真实下发的内容
                    tracing::info!(
                        "[session] 画质菜单 {setting:?} → SetStreamParams {{ width: {width}, height: {height}, fps: {fps} }}"
                    );
                    handle.send(SessionCommand::SetStreamParams { width, height, fps });
                    // 本地先按目标记（与 macOS 一致）：被控端回传权威值之前，菜单的勾
                    // 跟着用户选的走；对端真的切了会再推一次 DisplayConfig 盖掉
                    if width > 0 && height > 0 {
                        self.quality.width = width;
                        self.quality.height = height;
                        self.quality.display_width = 0;
                        self.quality.display_height = 0;
                        self.quality.display_hidpi = false;
                        if setting == StreamSetting::Resolution
                            && width >= rc_client_core::app_prefs::MIN_RESOLUTION_WIDTH
                            && height >= rc_client_core::app_prefs::MIN_RESOLUTION_HEIGHT
                        {
                            persisted_res = Some((width, height));
                        }
                    }
                    if fps > 0 {
                        self.quality.fps = fps;
                        if setting == StreamSetting::Fps
                            && (rc_client_core::app_prefs::MIN_FPS
                                ..=rc_client_core::app_prefs::MAX_FPS)
                                .contains(&fps)
                        {
                            persisted_fps = Some(fps);
                        }
                    }
                    toast_msg = Some(if setting == StreamSetting::Resolution {
                        format!("已请求切换分辨率：{width}×{height}")
                    } else {
                        format!("已请求切换目标帧率：{fps} fps")
                    });
                    stream_changed = true;
                }
                // 码率：自适应按流尺寸与帧率现算（还不知道尺寸就先给起步值），固定档直接下发
                StreamSetting::Bitrate => {
                    let Some(preset) = sess::BITRATE_PRESETS.get(index) else {
                        return Ok(());
                    };
                    let is_auto = preset.bps == 0;
                    let bps = if is_auto {
                        let (width, height, fps) =
                            (self.quality.width, self.quality.height, self.quality.fps);
                        if width > 0 && height > 0 && fps > 0 {
                            sess::recommended_auto_bitrate(width, height, fps)
                        } else {
                            sess::auto_start_bitrate_bps()
                        }
                    } else {
                        preset.bps
                    };
                    let user_override = self.prefs.lock().unwrap().still_refinement_user_override;
                    tracing::info!(
                        "[session] 画质菜单 → 码率 {}：SetBitrate {{ bps: {bps} }}",
                        preset.name
                    );
                    handle.send(SessionCommand::SetBitrate { bps });
                    if !user_override {
                        let next_still =
                            rc_client_core::app_prefs::default_still_refinement_for_bitrate(bps);
                        if active.still_refinement_enabled != next_still {
                            active.still_refinement_enabled = next_still;
                            tracing::info!(
                                "[session] 画质菜单码率联动文字锐化：{bps} bps → SetStillRefinementEnabled {{ enabled: {next_still} }}"
                            );
                            handle.set_still_refinement_enabled(next_still);
                        }
                    }
                    // 自适应：记住这次下发的值，流变了只补发差值；固定档：清掉，切回自适应时重发
                    active.auto_bitrate_sent_bps = if is_auto { bps } else { 0 };
                    auto_bps = if is_auto { bps } else { 0 };
                    // 固定档位的 bps 也记进偏好（下次连接沿用）
                    if !is_auto {
                        fixed_bps = bps;
                    }
                    toast_msg = Some(format!("已切换码率上限：{}", preset.label));
                }
                StreamSetting::Codec => {
                    if index > 0 {
                        if let Some(codec) = self
                            .quality
                            .supported_codecs
                            .get(index.saturating_sub(1))
                            .and_then(|raw| {
                                rc_client_core::display_ctrl::StreamCodec::parse_lossy(raw)
                            })
                        {
                            let _ = self.on_codec_choice_picked(codec);
                        }
                    }
                }
                // 鼠标模式：仅非观看态允许切换；与当前生效一致时跳过，下发后乐观更新本地状态并同步舞台光标
                StreamSetting::Mouse => {
                    if active.watch_only {
                        return Ok(());
                    }
                    if let Some((mode, label)) = sess::MOUSE_MODES.get(index) {
                        if self.quality.mouse_mode.as_deref() != Some(*mode) {
                            handle.send_display_ctrl(
                                rc_client_core::display_ctrl::DisplayControlMsg::SetMouseMode {
                                    mode: (*mode).to_string(),
                                },
                            );
                            self.quality.mouse_mode = Some((*mode).to_string());
                            persisted_mouse = Some(*mode);
                            cursor_dirty = true;
                            toast_msg = Some(format!("已切换鼠标模式：{label}"));
                        }
                    }
                }
                StreamSetting::Display => {
                    if let Some((display_id, _)) = self.quality.displays.get(index) {
                        if *display_id != self.quality.active_display_id {
                            handle.send_display_ctrl(
                                rc_client_core::display_ctrl::DisplayControlMsg::SwitchDisplay {
                                    display_id: *display_id,
                                },
                            );
                        }
                    }
                }
            }
        }
        if !demo {
            if let Some((w, h)) = persisted_res {
                let _ = self.save_prefs_patch_checked(|prefs| {
                    prefs.apply_stream_patch(rc_client_core::app_prefs::StreamPrefsPatch {
                        resolution_width: Some(w),
                        resolution_height: Some(h),
                        ..Default::default()
                    })
                });
            }
            if let Some(fps) = persisted_fps {
                let _ = self.save_prefs_patch_checked(|prefs| {
                    prefs.apply_stream_patch(rc_client_core::app_prefs::StreamPrefsPatch {
                        fps: Some(fps),
                        ..Default::default()
                    })
                });
            }
            if let Some(mode) = persisted_mouse {
                let _ = self.save_prefs_patch_checked(|prefs| {
                    prefs.apply_peripherals_patch(
                        rc_client_core::app_prefs::PeripheralsPrefsPatch {
                            mouse_mode: Some(mode.to_string()),
                            ..Default::default()
                        },
                    )
                });
            }
        }
        if setting == StreamSetting::Bitrate && !demo {
            // 码率档位记进偏好：下次连接沿用，菜单的勾也以它为准
            let preset = sess::BITRATE_PRESETS[index.min(sess::BITRATE_PRESETS.len() - 1)];
            let bitrate_bps = if auto_bps > 0 {
                Some(auto_bps)
            } else if fixed_bps > 0 {
                Some(fixed_bps)
            } else {
                None
            };
            self.save_prefs_patch(|prefs| {
                prefs.apply_stream_patch(rc_client_core::app_prefs::StreamPrefsPatch {
                    bitrate_preset: Some(preset.name.to_string()),
                    bitrate_bps,
                    ..Default::default()
                })
            })?;
            let saved_still = self.prefs.lock().unwrap().still_refinement_enabled;
            let _ =
                self.set_quality_box_silently(index.min(sess::BITRATE_PRESETS.len() - 1) as i32);
            let _ = self.set_refine_toggle_silently(saved_still);
        }
        if stream_changed {
            self.sync_auto_bitrate()?;
        }
        if cursor_dirty {
            self.sync_stage_cursor()?;
        }
        self.sync_quality_menu()?;
        if let Some(msg) = toast_msg {
            self.show_session_toast(&msg)?;
        }
        Ok(())
    }

    /// 状态条左侧的圆点：连接中琥珀色、已连上绿色、已断开红色。
    pub(super) fn session_dot(&self, color: windows::UI::Color) -> Result<()> {
        let Some(dot) = self.find_opt::<windows::UI::Xaml::Shapes::Ellipse>("SessionDot") else {
            return Ok(());
        };
        let brush = windows::UI::Xaml::Media::SolidColorBrush::new()?;
        brush.SetColor(color)?;
        let shape: windows::UI::Xaml::Shapes::Shape = dot.cast()?;
        shape.SetFill(&brush)
    }

    pub(crate) fn set_session_overlay(&self, text: &str, spinner: bool) {
        let _ = self.label("SessionOverlayText", text);
        let _ = self.set_visible("SessionSpinner", spinner);
        // 连接中的三点脉冲是一段循环动画：开始 / 停下由这里控制
        if let Some(storyboard) = self.find_opt::<Storyboard>("SpinnerPulse") {
            if spinner {
                let _ = storyboard.Begin();
            } else {
                let _ = storyboard.Stop();
            }
        }
        let visible = !text.is_empty() || spinner;
        let _ = self.set_visible("SessionOverlay", visible);
    }

    pub(crate) fn session_overlay_text(&self) -> String {
        self.find_opt::<TextBlock>("SessionOverlayText")
            .and_then(|t| t.Text().ok())
            .map(|t| t.to_string())
            .unwrap_or_default()
    }

    pub(super) fn vkey_to_dom(key: VirtualKey) -> Option<String> {
        use VirtualKey as V;
        let code = match key {
            V::A => "KeyA",
            V::B => "KeyB",
            V::C => "KeyC",
            V::D => "KeyD",
            V::E => "KeyE",
            V::F => "KeyF",
            V::G => "KeyG",
            V::H => "KeyH",
            V::I => "KeyI",
            V::J => "KeyJ",
            V::K => "KeyK",
            V::L => "KeyL",
            V::M => "KeyM",
            V::N => "KeyN",
            V::O => "KeyO",
            V::P => "KeyP",
            V::Q => "KeyQ",
            V::R => "KeyR",
            V::S => "KeyS",
            V::T => "KeyT",
            V::U => "KeyU",
            V::V => "KeyV",
            V::W => "KeyW",
            V::X => "KeyX",
            V::Y => "KeyY",
            V::Z => "KeyZ",
            V::Number0 => "Digit0",
            V::Number1 => "Digit1",
            V::Number2 => "Digit2",
            V::Number3 => "Digit3",
            V::Number4 => "Digit4",
            V::Number5 => "Digit5",
            V::Number6 => "Digit6",
            V::Number7 => "Digit7",
            V::Number8 => "Digit8",
            V::Number9 => "Digit9",
            V::Space => "Space",
            V::Enter => "Enter",
            V::Escape => "Escape",
            V::Back => "Backspace",
            V::Tab => "Tab",
            V::Delete => "Delete",
            V::Insert => "Insert",
            V::CapitalLock => "CapsLock",
            V::Home => "Home",
            V::End => "End",
            V::PageUp => "PageUp",
            V::PageDown => "PageDown",
            V::Up => "ArrowUp",
            V::Down => "ArrowDown",
            V::Left => "ArrowLeft",
            V::Right => "ArrowRight",
            V::LeftControl | V::Control => "ControlLeft",
            V::RightControl => "ControlRight",
            V::LeftShift | V::Shift => "ShiftLeft",
            V::RightShift => "ShiftRight",
            V::LeftMenu | V::Menu => "AltLeft",
            V::RightMenu => "AltRight",
            V::LeftWindows => "MetaLeft",
            V::RightWindows => "MetaRight",
            V::F1 => "F1",
            V::F2 => "F2",
            V::F3 => "F3",
            V::F4 => "F4",
            V::F5 => "F5",
            V::F6 => "F6",
            V::F7 => "F7",
            V::F8 => "F8",
            V::F9 => "F9",
            V::F10 => "F10",
            V::F11 => "F11",
            V::F12 => "F12",
            // 小键盘与标准 ANSI OEM 标点（兼容 Win32 原始 VK 值）
            _ => match key.0 {
                44 => "PrintScreen",
                93 => "ContextMenu",
                96 => "Numpad0",
                97 => "Numpad1",
                98 => "Numpad2",
                99 => "Numpad3",
                100 => "Numpad4",
                101 => "Numpad5",
                102 => "Numpad6",
                103 => "Numpad7",
                104 => "Numpad8",
                105 => "Numpad9",
                106 => "NumpadMultiply",
                107 => "NumpadAdd",
                109 => "NumpadSubtract",
                110 => "NumpadDecimal",
                111 => "NumpadDivide",
                144 => "NumLock",
                145 => "ScrollLock",
                186 => "Semicolon",
                187 => "Equal",
                188 => "Comma",
                189 => "Minus",
                190 => "Period",
                191 => "Slash",
                192 => "Backquote",
                219 => "BracketLeft",
                220 => "Backslash",
                221 => "BracketRight",
                222 => "Quote",
                226 => "IntlBackslash",
                _ => return None,
            },
        };
        Some(code.to_string())
    }
}

/// 状态点的三种颜色（与会话窗口的深色令牌一致）。
const PENDING_DOT: windows::UI::Color = windows::UI::Color {
    A: 255,
    R: 0xF0,
    G: 0xB4,
    B: 0x29,
};
const ONLINE_DOT: windows::UI::Color = windows::UI::Color {
    A: 255,
    R: 0x3F,
    G: 0xB9,
    B: 0x50,
};
const ENDED_DOT: windows::UI::Color = windows::UI::Color {
    A: 255,
    R: 0xFF,
    G: 0x6B,
    B: 0x6B,
};
