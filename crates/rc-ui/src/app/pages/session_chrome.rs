//! 远程会话窗口外壳控制面（S1–S4 对齐 macOS）：
//! 顶栏多屏选项卡 / 虚拟屏创建、3 柱网络信号与 4 段式详情浮层、
//! S2 安全状态气泡（防窥模式 / 被控静音 / 自动锁屏 / mTLS 指纹）、
//! S3 控制中心多级菜单、隐私屏保与快捷键例外配置弹窗、以及会话内 Toast。

use super::{super::actions::*, super::App};
use rc_client_core::app_prefs::{self, ConnectionMode, PeripheralsPrefsPatch, PrivacyPrefsPatch};
use rc_client_core::codec_selector::CodecSelectionPref;
use rc_client_core::display_ctrl::DisplayControlMsg;
use windows::core::{Interface, Result};
use windows::UI::Xaml::Controls::Primitives::{ButtonBase, ToggleButton};
use windows::UI::Xaml::Controls::{Control, StackPanel};
use windows::UI::Xaml::RoutedEventHandler;

use crate::app::{as_ui_element, panel_children};
use crate::biz::session::{self as sess, NetworkSignalLevel, SessionView};
use crate::ui::widgets;

const SESSION_TOOLBAR_HEIGHT: f64 = 40.0;

impl App {
    /// 统一接管 `sync_quality_menu` 入口：刷新顶部控制中心按钮、双栏浮层与顶栏状态。
    pub(crate) fn sync_quality_menu(&mut self) -> Result<()> {
        if self.session_host.is_none() {
            return Ok(());
        }
        let interactive = self.quality_menu_interactive();
        if let Some(button) = self.find_opt::<Control>("SessionControlCenterBtn") {
            button.SetIsEnabled(interactive)?;
        }
        if !interactive {
            let _ = self.set_visible("ControlCenterPopoverOverlay", false);
        } else if self
            .find_opt::<windows::UI::Xaml::UIElement>("ControlCenterPopoverOverlay")
            .and_then(|e| e.Visibility().ok())
            == Some(windows::UI::Xaml::Visibility::Visible)
        {
            self.render_control_center()?;
        }
        self.render_display_tabs()?;
        self.sync_net_signal_icon();
        if self
            .find_opt::<windows::UI::Xaml::UIElement>("NetDetailPopoverOverlay")
            .and_then(|e| e.Visibility().ok())
            == Some(windows::UI::Xaml::Visibility::Visible)
        {
            self.render_net_detail_popover()?;
        }
        self.sync_security_popover_ui()?;
        Ok(())
    }

    pub(crate) fn quality_menu_interactive(&self) -> bool {
        if matches!(self.session_view, SessionView::Negotiated { .. }) {
            return true;
        }
        #[cfg(debug_assertions)]
        if self.in_terminal_demo() {
            return true;
        }
        false
    }

    /// 渲染 S1 顶部多屏选项卡条（激活屏点击直达控制中心「显示」分类）。
    pub(crate) fn render_display_tabs(&self) -> Result<()> {
        let Some(panel) = self.find_opt::<StackPanel>("SessionDisplayTabs") else {
            return Ok(());
        };
        let children = panel_children(&panel)?;
        children.Clear()?;
        let watch_only = self.session.as_ref().is_some_and(|s| s.watch_only);
        let negotiating = self.quality_menu_interactive();
        if let Some(add_btn) = self.find_opt::<Control>("SessionAddScreenBtn") {
            let _ = add_btn.SetIsEnabled(
                matches!(self.session_view, SessionView::Negotiated { .. }) && !watch_only,
            );
        }
        if self.quality.display_items.is_empty() {
            let placeholder_name = if self.quality.displays.is_empty() {
                "主显示器".to_string()
            } else {
                self.quality.displays[0].1.clone()
            };
            let (tab_el, btn, _) = widgets::session_display_tab(
                &placeholder_name,
                true,
                false,
                "当前显示画面 · 点击调整分辨率",
            )?;
            if negotiating {
                let sender = self.sender();
                btn.Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::SessionControlCenterOpenTab(0)));
                    Ok(())
                }))?;
            }
            children.Append(&as_ui_element(&tab_el)?)?;
            return Ok(());
        }

        let active_id = self.quality.active_display_id;
        for disp in &self.quality.display_items {
            let is_active = disp.id == active_id;
            let tooltip = if is_active {
                format!("{} — 点击在控制中心调整分辨率", disp.name)
            } else {
                format!("{} — 点击切换至此屏", disp.name)
            };
            let (tab_el, select_btn, close_opt) =
                widgets::session_display_tab(&disp.name, is_active, disp.is_virtual, &tooltip)?;
            if is_active {
                if negotiating {
                    let sender = self.sender();
                    select_btn.Click(RoutedEventHandler::new(move |_, _| {
                        sender.send(Event::Click(Action::SessionControlCenterOpenTab(0)));
                        Ok(())
                    }))?;
                }
            } else {
                let sender = self.sender();
                let did = disp.id;
                select_btn.Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::SessionSwitchDisplay(did)));
                    Ok(())
                }))?;
            }
            if let Some(close_btn) = close_opt {
                let sender = self.sender();
                let did = disp.id;
                close_btn.Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::SessionRemoveVirtualDisplay(did)));
                    Ok(())
                }))?;
            }
            children.Append(&as_ui_element(&tab_el)?)?;
        }
        Ok(())
    }

    /// 打开控制中心并定位到指定分类（点击顶栏显示器胶囊等入口时调用）。
    pub(crate) fn open_control_center_tab(&mut self, tab: u8) -> Result<()> {
        if !self.quality_menu_interactive() {
            return Ok(());
        }
        self.release_pressed_input();
        self.ctrl_center_tab = tab.min(5);
        self.dismiss_session_popovers()?;
        self.render_control_center()?;
        self.set_visible("ControlCenterPopoverOverlay", true)
    }

    /// 渲染 S3 深色双栏「控制中心」浮层。
    pub(crate) fn render_control_center(&self) -> Result<()> {
        const NAV_TABS: [(u8, &str, &str, &str); 6] = [
            (0, "monitor", "显示", "当前显示器分辨率、多屏切换与窗口贴合"),
            (
                1,
                "image",
                "画质",
                "画质模式、码率上限、目标帧率、编码器与连接通道",
            ),
            (
                2,
                "app-window",
                "窗口与声音",
                "窗口适配、全屏、远端声音与剪贴板同步",
            ),
            (
                3,
                "shield",
                "安全",
                "观看模式、锁屏策略、被控端静音与防窥屏保",
            ),
            (
                4,
                "joystick",
                "外设",
                "系统快捷键、鼠标光标模式与快捷发送组合键",
            ),
            (
                5,
                "box",
                "工具与更多",
                "远程工具抽屉、性能 HUD 与强制关键帧",
            ),
        ];
        let active_tab = self.ctrl_center_tab.min(5);
        self.label(
            "CtrlCenterQuickFullscreenText",
            if self.fullscreen {
                "退出全屏幕"
            } else {
                "进入全屏幕"
            },
        )?;

        if let Some(nav_panel) = self.find_opt::<StackPanel>("CtrlCenterNavList") {
            let nav_children = panel_children(&nav_panel)?;
            nav_children.Clear()?;
            for &(tab_id, icon, title, _) in &NAV_TABS {
                self.push_ctrl_row(
                    &nav_children,
                    title,
                    None,
                    Some(icon),
                    tab_id == active_tab,
                    false,
                    true,
                    Some(Action::SessionControlCenterSelectTab(tab_id)),
                )?;
            }
        }

        let (_, _, section_title, section_hint) = NAV_TABS[usize::from(active_tab)];
        self.label("CtrlCenterSectionTitle", section_title)?;
        self.label("CtrlCenterSectionHint", section_hint)?;

        let Some(content_panel) = self.find_opt::<StackPanel>("CtrlCenterContent") else {
            return Ok(());
        };
        let children = panel_children(&content_panel)?;
        children.Clear()?;

        let (
            bitrate_preset,
            show_hud,
            prefs_still_refine,
            codec_pref,
            conn_mode,
            lock_on_exit,
            send_sys_shortcuts,
        ) = {
            let prefs = self.prefs.lock().unwrap();
            (
                prefs.bitrate_preset.clone(),
                prefs.show_hud,
                prefs.still_refinement_enabled,
                prefs.codec_selection_pref,
                prefs.connection_mode,
                prefs.lock_on_exit,
                prefs.send_system_shortcuts,
            )
        };
        let still_refine = self
            .session
            .as_ref()
            .map(|s| s.still_refinement_enabled)
            .unwrap_or(prefs_still_refine);
        let watch_only = self.session.as_ref().is_some_and(|s| s.watch_only);
        let groups = sess::setting_groups(
            &self.quality,
            &self.quality_fps_options,
            &bitrate_preset,
            watch_only,
        );

        match active_tab {
            0 => {
                let active_disp_name = self
                    .quality
                    .display_items
                    .iter()
                    .find(|d| d.id == self.quality.active_display_id)
                    .map(|d| d.name.clone())
                    .unwrap_or_else(|| "当前屏幕分辨率".to_string());
                Self::push_ctrl_label(&children, &active_disp_name)?;

                let (primary_presets, secondary_presets) =
                    sess::partitioned_menu_presets(&self.quality, 5);
                let selected_idx = groups
                    .iter()
                    .find(|g| g.setting == StreamSetting::Resolution)
                    .map_or(0, |g| g.selected);
                for (one_based_idx, preset) in &primary_presets {
                    let label = sess::preset_option_label(preset, &self.quality);
                    self.push_ctrl_row(
                        &children,
                        &label,
                        None,
                        None,
                        selected_idx == *one_based_idx,
                        true,
                        true,
                        Some(Action::StreamSettingPicked(
                            StreamSetting::Resolution,
                            *one_based_idx,
                        )),
                    )?;
                }
                if !secondary_presets.is_empty() {
                    Self::push_ctrl_label(&children, "其他分辨率")?;
                    for (one_based_idx, preset) in &secondary_presets {
                        let label = sess::preset_option_label(preset, &self.quality);
                        self.push_ctrl_row(
                            &children,
                            &label,
                            None,
                            None,
                            selected_idx == *one_based_idx,
                            true,
                            true,
                            Some(Action::StreamSettingPicked(
                                StreamSetting::Resolution,
                                *one_based_idx,
                            )),
                        )?;
                    }
                }
                if sess::can_one_click_enable_hevc(&self.quality, watch_only) {
                    self.push_ctrl_row(
                        &children,
                        "一键切换 HEVC（跑满高刷）",
                        Some("当前 H.264 超出高刷甜点"),
                        None,
                        false,
                        false,
                        true,
                        Some(Action::SessionCodecChoicePicked(
                            rc_client_core::display_ctrl::StreamCodec::Hevc,
                        )),
                    )?;
                } else if self.quality.advisory.level
                    == rc_client_core::display_ctrl::HighRefreshLevel::AboveSweetSpot
                {
                    if let Some(hint) = sess::adaptive_advisory_notice(&self.quality) {
                        Self::push_ctrl_hint(&children, &hint)?;
                    }
                }

                Self::push_ctrl_label(&children, "屏幕与窗口操作")?;
                let display_count = self
                    .quality
                    .display_items
                    .len()
                    .max(self.quality.displays.len());
                if display_count > 1 {
                    let next_id = if !self.quality.display_items.is_empty() {
                        let cur = self
                            .quality
                            .display_items
                            .iter()
                            .position(|d| d.id == self.quality.active_display_id)
                            .unwrap_or(0);
                        self.quality.display_items[(cur + 1) % self.quality.display_items.len()].id
                    } else {
                        let cur = self
                            .quality
                            .displays
                            .iter()
                            .position(|(id, _)| *id == self.quality.active_display_id)
                            .unwrap_or(0);
                        self.quality.displays[(cur + 1) % self.quality.displays.len()].0
                    };
                    self.push_ctrl_row(
                        &children,
                        "切换下一个屏幕",
                        None,
                        Some("arrow-right-left"),
                        false,
                        false,
                        true,
                        Some(Action::SessionSwitchDisplay(next_id)),
                    )?;
                } else {
                    self.push_ctrl_row(
                        &children,
                        "切换下一个屏幕（当前仅单屏）",
                        None,
                        Some("arrow-right-left"),
                        false,
                        false,
                        false,
                        None,
                    )?;
                }
                self.push_ctrl_row(
                    &children,
                    "一键消除黑边",
                    None,
                    Some("maximize"),
                    false,
                    false,
                    true,
                    Some(Action::SessionFitWindow),
                )?;
            }
            1 => {
                Self::push_ctrl_label(&children, "画质模式")?;
                let pref_seg: Vec<(&str, bool, bool, Action)> = sess::CODEC_PREF_OPTIONS
                    .iter()
                    .map(|&p| {
                        (
                            sess::codec_pref_label(p),
                            codec_pref == p,
                            true,
                            Action::SessionCodecPrefPicked(p),
                        )
                    })
                    .collect();
                self.push_ctrl_seg(&children, &pref_seg)?;
                Self::push_ctrl_hint(&children, sess::codec_pref_hint(codec_pref))?;

                let refine_paused = codec_pref == CodecSelectionPref::UltraLowLatency;
                let peer_unsupported = self.quality.peer_supports_still_refinement == Some(false);
                let refine_enabled = !refine_paused && !peer_unsupported;
                let refine_subtitle = if peer_unsupported {
                    "当前被控端不支持静止画面无损文字锐化"
                } else if refine_paused {
                    "游戏模式下已自动暂停"
                } else if self.quality.peer_true_rgb_capture == Some(true) {
                    "画面静止约 0.5 秒后无损补全文字细节（支持真 RGB 采集）"
                } else {
                    "画面静止约 0.5 秒后无损补全文字细节"
                };
                self.push_ctrl_toggle(
                    &children,
                    "静止画面无损文字锐化",
                    Some(refine_subtitle),
                    still_refine && refine_enabled,
                    refine_enabled,
                    Action::SessionStillRefinementToggle,
                )?;

                Self::push_ctrl_label(&children, "码率上限")?;
                if let Some(bg) = groups.iter().find(|g| g.setting == StreamSetting::Bitrate) {
                    for (idx, opt) in bg.options.iter().enumerate() {
                        self.push_ctrl_row(
                            &children,
                            opt,
                            None,
                            None,
                            idx == bg.selected,
                            true,
                            true,
                            Some(Action::StreamSettingPicked(StreamSetting::Bitrate, idx)),
                        )?;
                    }
                }

                Self::push_ctrl_label(&children, "目标帧率")?;
                if let Some(fg) = groups.iter().find(|g| g.setting == StreamSetting::Fps) {
                    for (idx, fps) in self.quality_fps_options.iter().enumerate() {
                        let label = sess::fps_option_label(*fps, self.quality.max_fps);
                        self.push_ctrl_row(
                            &children,
                            &label,
                            None,
                            None,
                            fg.selected == idx + 1,
                            true,
                            true,
                            Some(Action::StreamSettingPicked(StreamSetting::Fps, idx + 1)),
                        )?;
                    }
                }

                Self::push_ctrl_label(&children, "视频编码器")?;
                let codec_entries =
                    crate::biz::session_codec_choice::build_codec_menu_entries(&self.quality);
                for entry in &codec_entries {
                    self.push_ctrl_row(
                        &children,
                        &entry.label,
                        entry.subtitle.as_deref(),
                        None,
                        entry.checked,
                        true,
                        entry.enabled,
                        entry
                            .enabled
                            .then_some(Action::SessionCodecChoicePicked(entry.choice)),
                    )?;
                }
                if sess::can_one_click_enable_hevc(&self.quality, watch_only) {
                    self.push_ctrl_row(
                        &children,
                        "一键切换 HEVC（跑满高刷）",
                        Some("当前 H.264 超出高刷甜点"),
                        None,
                        false,
                        false,
                        true,
                        Some(Action::SessionCodecChoicePicked(
                            rc_client_core::display_ctrl::StreamCodec::Hevc,
                        )),
                    )?;
                }
                let is_probing = self
                    .quality
                    .codec_choice
                    .as_ref()
                    .is_some_and(|c| c.probing)
                    || rc_client_core::codec_selector::is_default_hardware_caps_probe_in_flight();
                self.push_ctrl_row(
                    &children,
                    if is_probing {
                        "正在重新检测硬件能力…"
                    } else {
                        "重新检测硬件能力"
                    },
                    None,
                    None,
                    false,
                    false,
                    !is_probing,
                    Some(Action::SessionCodecReprobe),
                )?;
                if let Some(hint) = self
                    .quality
                    .codec_choice
                    .as_ref()
                    .and_then(crate::biz::session_codec_choice::format_codec_choice_status_hint)
                {
                    Self::push_ctrl_hint(&children, &hint)?;
                }

                Self::push_ctrl_label(&children, "连接模式")?;
                let conn_seg = [
                    (
                        "自动",
                        conn_mode == ConnectionMode::Auto,
                        true,
                        Action::SessionConnectionModePicked(ConnectionMode::Auto),
                    ),
                    (
                        "仅 P2P",
                        conn_mode == ConnectionMode::P2pOnly,
                        true,
                        Action::SessionConnectionModePicked(ConnectionMode::P2pOnly),
                    ),
                    (
                        "TCP 中继",
                        conn_mode == ConnectionMode::TcpRelay,
                        true,
                        Action::SessionConnectionModePicked(ConnectionMode::TcpRelay),
                    ),
                ];
                self.push_ctrl_seg(&children, &conn_seg)?;
                Self::push_ctrl_hint(&children, "切换连接模式会持久化保存并按新模式重新连接")?;
            }
            2 => {
                Self::push_ctrl_label(&children, "窗口")?;
                self.push_ctrl_row(
                    &children,
                    "一键消除黑边",
                    None,
                    Some("maximize"),
                    false,
                    false,
                    true,
                    Some(Action::SessionFitWindow),
                )?;
                self.push_ctrl_row(
                    &children,
                    if self.fullscreen {
                        "退出全屏幕"
                    } else {
                        "进入全屏幕"
                    },
                    None,
                    Some("maximize"),
                    false,
                    false,
                    true,
                    Some(Action::SessionFullscreen),
                )?;

                Self::push_ctrl_label(&children, "声音与剪贴板")?;
                self.push_ctrl_toggle(
                    &children,
                    "播放远端声音",
                    Some("关闭后本端静音，被控端同时暂停音频编码"),
                    !self.chrome.local_prefs.audio_muted,
                    true,
                    Action::SessionMuteToggle,
                )?;
                self.push_ctrl_toggle(
                    &children,
                    "剪贴板同步",
                    Some("开启后双向同步本端与被控端文本剪贴板"),
                    self.session_clipboard_enabled,
                    !watch_only,
                    Action::SessionToggleClipboard,
                )?;
            }
            3 => {
                Self::push_ctrl_label(&children, "控制与锁屏")?;
                self.push_ctrl_toggle(
                    &children,
                    "观看模式（禁止操作）",
                    Some("只读观看远程画面，不发送任何键鼠输入"),
                    watch_only,
                    true,
                    Action::SessionWatchOnlyToggle,
                )?;
                self.push_ctrl_row(
                    &children,
                    "立即锁定被控端屏幕",
                    None,
                    Some("lock"),
                    false,
                    false,
                    !watch_only,
                    Some(Action::SessionLockRemoteNow),
                )?;
                self.push_ctrl_toggle(
                    &children,
                    "远程结束后自动锁屏",
                    None,
                    lock_on_exit,
                    true,
                    Action::SessionAutoLockExitToggle,
                )?;

                Self::push_ctrl_label(&children, "被控端声音")?;
                self.push_ctrl_toggle(
                    &children,
                    "被控端静音运行",
                    None,
                    self.session_host_muted,
                    !watch_only,
                    Action::SessionHostMuteToggle,
                )?;
                self.push_ctrl_toggle(
                    &children,
                    "远程结束后恢复声音设置",
                    None,
                    self.session_host_restore_audio,
                    true,
                    Action::SessionHostRestoreAudioToggle,
                )?;

                Self::push_ctrl_label(&children, "被控端防窥模式")?;
                let priv_seg = [
                    (
                        "不启用",
                        self.session_privacy_mode == "off",
                        !watch_only,
                        Action::SessionPrivacyModePicked("off".to_string()),
                    ),
                    (
                        "隐私屏保",
                        self.session_privacy_mode == "privacy",
                        !watch_only,
                        Action::SessionPrivacyModePicked("privacy".to_string()),
                    ),
                    (
                        "黑屏防窥",
                        self.session_privacy_mode == "black",
                        !watch_only,
                        Action::SessionPrivacyModePicked("black".to_string()),
                    ),
                ];
                self.push_ctrl_seg(&children, &priv_seg)?;
                self.push_ctrl_action_btn(
                    &children,
                    "设置隐私屏保…",
                    Some("image"),
                    !watch_only,
                    Action::SessionPrivacyOpenModal,
                )?;
            }
            4 => {
                Self::push_ctrl_label(&children, "系统快捷键")?;
                self.push_ctrl_toggle(
                    &children,
                    "发送系统快捷键到被控端",
                    Some("关闭时 Alt+Tab、Win 等系统热键保留在本机响应"),
                    send_sys_shortcuts,
                    !watch_only,
                    Action::SessionSendSysShortcutsToggle,
                )?;
                self.push_ctrl_action_btn(
                    &children,
                    "配置快捷键例外…",
                    Some("keyboard"),
                    true,
                    Action::SessionShortcutsOpenModal,
                )?;

                Self::push_ctrl_label(&children, "鼠标模式")?;
                if let Some(mg) = groups.iter().find(|g| g.setting == StreamSetting::Mouse) {
                    let mouse_seg: Vec<(&str, bool, bool, Action)> = mg
                        .options
                        .iter()
                        .enumerate()
                        .map(|(idx, opt)| {
                            (
                                opt.as_str(),
                                idx == mg.selected,
                                mg.enabled,
                                Action::StreamSettingPicked(StreamSetting::Mouse, idx),
                            )
                        })
                        .collect();
                    self.push_ctrl_seg(&children, &mouse_seg)?;
                }

                Self::push_ctrl_label(&children, "快捷发送组合键")?;
                for (idx, (_, title, key_tip, _)) in sess::QUICK_COMBOS.iter().enumerate() {
                    self.push_ctrl_row(
                        &children,
                        title,
                        Some(key_tip),
                        None,
                        false,
                        false,
                        !watch_only,
                        Some(Action::SessionSendCombo(idx)),
                    )?;
                }
            }
            _ => {
                Self::push_ctrl_label(&children, "远程工具")?;
                self.push_ctrl_row(
                    &children,
                    "文件传输",
                    None,
                    Some("arrow-right-left"),
                    false,
                    false,
                    self.tool_perms.allow_file_transfer && !watch_only,
                    Some(Action::SessionOpenToolPanelTab(1)),
                )?;
                self.push_ctrl_row(
                    &children,
                    "远程终端",
                    None,
                    Some("terminal"),
                    false,
                    false,
                    self.tool_perms.allow_terminal && !watch_only,
                    Some(Action::SessionOpenToolPanelTab(0)),
                )?;
                self.push_ctrl_row(
                    &children,
                    "端口映射",
                    None,
                    Some("network"),
                    false,
                    false,
                    self.tool_perms.allow_port_map && !watch_only,
                    Some(Action::SessionOpenToolPanelTab(2)),
                )?;

                Self::push_ctrl_label(&children, "诊断与调试")?;
                self.push_ctrl_toggle(
                    &children,
                    "显示网络与性能 HUD",
                    Some("在画面右下角显示帧率、码率、RTT 与丢包"),
                    show_hud,
                    true,
                    Action::SessionToggleHud,
                )?;
                self.push_ctrl_row(
                    &children,
                    "请求强制关键帧 (IDR)",
                    None,
                    Some("refresh-cw"),
                    false,
                    false,
                    true,
                    Some(Action::SessionRequestIdr),
                )?;
            }
        }
        Ok(())
    }

    fn push_ctrl_label(
        children: &windows::UI::Xaml::Controls::UIElementCollection,
        title: &str,
    ) -> Result<()> {
        children.Append(&as_ui_element(&widgets::ctrl_section_label(title)?)?)
    }

    fn push_ctrl_hint(
        children: &windows::UI::Xaml::Controls::UIElementCollection,
        text: &str,
    ) -> Result<()> {
        children.Append(&as_ui_element(&widgets::ctrl_hint_text(text)?)?)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_ctrl_row(
        &self,
        children: &windows::UI::Xaml::Controls::UIElementCollection,
        label: &str,
        trailing: Option<&str>,
        icon_key: Option<&str>,
        checked: bool,
        show_check: bool,
        enabled: bool,
        action: Option<Action>,
    ) -> Result<()> {
        let (row, btn) =
            widgets::ctrl_option_row(label, trailing, icon_key, checked, show_check, enabled)?;
        if let Some(act) = action {
            self.bind_ctrl_action(&btn, act)?;
        }
        children.Append(&as_ui_element(&row)?)
    }

    fn push_ctrl_toggle(
        &self,
        children: &windows::UI::Xaml::Controls::UIElementCollection,
        label: &str,
        subtitle: Option<&str>,
        checked: bool,
        enabled: bool,
        action: Action,
    ) -> Result<()> {
        let (row, btn) = widgets::ctrl_toggle_row(label, subtitle, checked, enabled)?;
        self.bind_ctrl_action(&btn, action)?;
        children.Append(&as_ui_element(&row)?)
    }

    fn push_ctrl_seg(
        &self,
        children: &windows::UI::Xaml::Controls::UIElementCollection,
        items: &[(&str, bool, bool, Action)],
    ) -> Result<()> {
        let specs: Vec<(&str, bool, bool)> =
            items.iter().map(|&(l, sel, en, _)| (l, sel, en)).collect();
        let (seg_el, btns) = widgets::ctrl_segmented_group(&specs)?;
        for (btn, (_, _, _, act)) in btns.iter().zip(items.iter()) {
            self.bind_ctrl_action(btn, act.clone())?;
        }
        children.Append(&as_ui_element(&seg_el)?)
    }

    fn push_ctrl_action_btn(
        &self,
        children: &windows::UI::Xaml::Controls::UIElementCollection,
        label: &str,
        icon_key: Option<&str>,
        enabled: bool,
        action: Action,
    ) -> Result<()> {
        let (btn_el, btn) = widgets::ctrl_action_button(label, icon_key, enabled)?;
        self.bind_ctrl_action(&btn, action)?;
        children.Append(&as_ui_element(&btn_el)?)
    }

    fn bind_ctrl_action(&self, btn: &ButtonBase, action: Action) -> Result<()> {
        let sender = self.sender();
        btn.Click(RoutedEventHandler::new(move |_, _| {
            sender.send(Event::Click(action.clone()));
            Ok(())
        }))?;
        Ok(())
    }

    /// 刷新顶栏 3 柱信号图标与颜色，并与 4 段详情浮层一致。
    pub(crate) fn sync_net_signal_icon(&self) {
        let model = sess::build_network_popover_model(
            &self.session_view,
            self.session_hud.as_ref(),
            &self.quality,
            self.session_net_diag.as_ref(),
            self.session_seen_connected,
        );
        Self::paint_signal_bars(self, model.level, "NetBar1", "NetBar2", "NetBar3");
    }

    fn paint_signal_bars(&self, level: NetworkSignalLevel, n1: &str, n2: &str, n3: &str) {
        let (c1, c2, c3) = match level {
            NetworkSignalLevel::Good => ("#3FB950", "#3FB950", "#3FB950"),
            NetworkSignalLevel::Warn => ("#F0B429", "#F0B429", "#334155"),
            NetworkSignalLevel::Poor => ("#FF6B6B", "#334155", "#334155"),
            NetworkSignalLevel::Offline => ("#64748B", "#64748B", "#64748B"),
        };
        for (name, hex) in [(n1, c1), (n2, c2), (n3, c3)] {
            if let (Some(rect), Ok(brush)) = (
                self.find_opt::<windows::UI::Xaml::Shapes::Shape>(name),
                widgets::solid_brush(hex),
            ) {
                let _ = rect.SetFill(&brush);
            }
        }
    }

    /// 填充 4 段式网络与媒体详情浮层内容。
    pub(crate) fn render_net_detail_popover(&self) -> Result<()> {
        let model = sess::build_network_popover_model(
            &self.session_view,
            self.session_hud.as_ref(),
            &self.quality,
            self.session_net_diag.as_ref(),
            self.session_seen_connected,
        );
        self.paint_signal_bars(model.level, "PopNetBar1", "PopNetBar2", "PopNetBar3");
        self.label("PopNetRtt", &model.rtt_text)?;
        self.label("PopNetFrameMs", &model.frame_ms_text)?;
        self.label("PopNetFps", &model.fps_text)?;
        self.label("PopNetBitrate", &model.bitrate_text)?;
        self.label("PopNetLoss", &model.loss_text)?;
        self.label("PopNetChannel", &model.channel_text)?;
        // IP 两行仅直连展示；mTLS 中继时两端互不可达，按隐私策略收起（win#33 对齐 macOS v0.2.63）
        self.set_visible("PopNetRemoteIpRow", model.show_ip_rows)?;
        self.set_visible("PopNetLocalIpRow", model.show_ip_rows)?;
        self.label("PopNetRemoteIp", &model.remote_ip_text)?;
        self.label("PopNetLocalIp", &model.local_ip_text)?;
        self.label("PopNetSelfNat", &model.self_nat_text)?;
        self.label("PopNetPeerNat", &model.peer_nat_text)?;
        self.label("PopNetDirectDiag", &model.direct_diag_text)?;
        self.tooltip("PopNetDirectDiag", &model.direct_diag_tooltip)?;
        self.label("PopNetClientVer", &model.client_ver_text)?;
        self.label("PopNetClientOs", &model.client_os_text)?;
        self.label("PopNetHwCodec", &model.hw_codec_text)?;
        self.label("PopNetCodec", &model.codec_mode_text)?;
        self.label("PopNetCapture", &model.capture_text)
    }

    /// 刷新 S2 安全状态浮层及盾徽指示圆点（顶栏 `SessionShieldBtn` 与窗口选择器 `AppPickerShieldBtn` 共用同一口径）。
    pub(crate) fn sync_security_popover_ui(&mut self) -> Result<()> {
        struct SuppressGuard<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for SuppressGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        self.session_security_ui_suppress
            .store(true, std::sync::atomic::Ordering::Release);
        let _suppress_guard = SuppressGuard(&self.session_security_ui_suppress);
        let mode = sess::normalize_privacy_mode(&self.session_privacy_mode);
        let privacy_idx = match mode {
            "privacy" => 0,
            "black" => 1,
            _ => 2,
        };
        let _ = self.set_combo_index("SecPrivacyCombo", privacy_idx);
        let desc = if !self.session_privacy_supported && mode == "off" {
            "被控端系统暂不支持物理防窥幕布"
        } else {
            match mode {
                "privacy" => "被控端屏幕已防护，遮挡屏幕内容",
                "black" => "被控端已黑屏，防止周围窥视",
                _ => "被控端屏幕内容当前可见",
            }
        };
        let _ = self.label("SecPrivacyDesc", desc);

        let (lock_on_exit, saved_privacy_mode) = {
            let p = self.prefs.lock().unwrap();
            (p.lock_on_exit, p.privacy_mode.clone())
        };
        let shield = sess::privacy_shield_indicator(mode, lock_on_exit);
        let _ = self.set_visible("SecurityWarningPill", shield.show_warning_pill);
        for dot_name in ["SessionShieldWarnDot", "AppPickerShieldDot"] {
            let _ = self.set_visible(dot_name, shield.dot_visible);
            if shield.dot_visible {
                if let (Some(shape), Ok(brush)) = (
                    self.find_opt::<windows::UI::Xaml::Shapes::Shape>(dot_name),
                    widgets::solid_brush(shield.dot_color_hex),
                ) {
                    let _ = shape.SetFill(&brush);
                }
            }
        }
        let _ = self.tooltip("SessionShieldBtn", shield.tooltip);
        let _ = self.tooltip("AppPickerShieldBtn", shield.tooltip);
        if let Some(check) =
            self.find_opt::<windows::UI::Xaml::Controls::ContentControl>("SecUnlockPrivacyCheck")
        {
            let label = if sess::normalize_privacy_mode(&saved_privacy_mode) == "black" {
                "解锁后立即开启黑屏防窥"
            } else {
                "解锁后立即开启隐私屏保"
            };
            if let Ok(text) = windows::Foundation::PropertyValue::CreateString(
                windows::core::HSTRING::from(label),
            ) {
                let _ = check.SetContent(&text);
            }
        }
        let _ = self.set_switch_on("SecHostMuteToggle", self.session_host_muted);
        let _ = self.label(
            "SecHostMuteValue",
            if self.session_host_muted {
                "已静音"
            } else {
                "已外放"
            },
        );
        let _ = self.set_switch_on("SecAutoLockToggle", lock_on_exit);
        let _ = self.label(
            "SecAutoLockValue",
            if lock_on_exit {
                "已开启"
            } else {
                "未开启"
            },
        );

        let (transport, mtls, fp) = match &self.session_view {
            SessionView::Negotiated {
                transport,
                mtls_active,
                peer_cert_fingerprint,
                ..
            } => (
                transport.as_str(),
                *mtls_active,
                peer_cert_fingerprint.as_deref(),
            ),
            _ => ("未连接", false, None),
        };
        let _ = self.label("SecTransportBadge", transport);
        let _ = self.label(
            "SecMtlsStatus",
            if mtls {
                "mTLS 1.3 双向证书已验证"
            } else {
                "未开启端到端 mTLS"
            },
        );
        let fp_text = fp
            .filter(|s| !s.trim().is_empty())
            .map(|s| format!("对端证书指纹：{}", &s[..s.len().min(16)]))
            .unwrap_or_else(|| "对端证书指纹：--".to_string());
        let _ = self.label("SecPeerFingerprint", &fp_text);
        let watch_only = self.effective_session_watch_only();
        for name in [
            "SecPrivacyCombo",
            "SecPrivacyCustomizeBtn",
            "SecHostMuteToggle",
        ] {
            if let Some(ctrl) = self.find_opt::<Control>(name) {
                let _ = ctrl.SetIsEnabled(!watch_only);
            }
        }
        let _ = self.sync_remote_update_ui();
        Ok(())
    }

    /// 打开或切换 S2 安全状态 / S1 网络详情 / S3 控制中心浮层，并自动关闭其余浮层。
    pub(crate) fn toggle_session_popover(&mut self, target: &str) -> Result<()> {
        let was_visible = self
            .find_opt::<windows::UI::Xaml::UIElement>(target)
            .and_then(|e| e.Visibility().ok())
            == Some(windows::UI::Xaml::Visibility::Visible);
        self.dismiss_session_popovers()?;
        if !was_visible {
            self.release_pressed_input();
            if target == "NetDetailPopoverOverlay" {
                self.render_net_detail_popover()?;
            } else if target == "SecurityPopoverOverlay" {
                self.sync_security_popover_ui()?;
            } else if target == "ControlCenterPopoverOverlay" {
                if !self.quality_menu_interactive() {
                    return Ok(());
                }
                self.render_control_center()?;
            }
            self.set_visible(target, true)?;
        }
        Ok(())
    }

    pub(crate) fn dismiss_session_popovers(&self) -> Result<()> {
        let _ = self.set_visible("SecurityPopoverOverlay", false);
        let _ = self.set_visible("NetDetailPopoverOverlay", false);
        let _ = self.set_visible("ControlCenterPopoverOverlay", false);
        Ok(())
    }

    /// 会话窗内底部 1.8 秒单条轻提示。
    pub(crate) fn show_session_toast(&mut self, msg: &str) -> Result<()> {
        if self.session_host.is_none() || msg.trim().is_empty() {
            return Ok(());
        }
        self.label("SessionToastText", msg)?;
        self.set_visible("SessionToastBorder", true)?;
        self.session_toast_until = Some(self.tick + 36);
        Ok(())
    }

    /// 同步顶栏等宽 `HH:MM:SS` 会话计时器。
    pub(crate) fn sync_session_timer(&self) -> Result<()> {
        if self.session_host.is_none() {
            return Ok(());
        }
        let elapsed = if let Some(hud) = &self.session_hud {
            hud.elapsed.clone()
        } else if matches!(self.session_view, SessionView::Negotiated { .. }) {
            let secs = self.tick.saturating_sub(self.session_started_tick) * 50 / 1000;
            format!(
                "{:02}:{:02}:{:02}",
                secs / 3600,
                (secs % 3600) / 60,
                secs % 60
            )
        } else {
            "00:00:00".to_string()
        };
        self.label("SessionTimer", &elapsed)
    }

    pub(crate) fn on_fit_session_window(&mut self) -> Result<()> {
        let video = self.session.as_ref().and_then(|s| s.video);
        let Some((vw, vh)) = video else {
            return self.show_session_toast("尚未协商画面分辨率");
        };
        if let Some(host) = self.session_host.as_ref() {
            if host.fit_to_video(vw, vh, SESSION_TOOLBAR_HEIGHT) {
                self.show_session_toast("已适配窗口比例，消除黑边")?;
            } else {
                self.show_session_toast("全屏状态下无需适配窗口")?;
            }
        }
        Ok(())
    }

    pub(crate) fn on_codec_pref_picked(&mut self, pref: CodecSelectionPref) -> Result<()> {
        let pref_str = pref.as_user_mode_str().to_string();
        self.save_prefs_patch(|prefs| {
            prefs.apply_stream_patch(app_prefs::StreamPrefsPatch {
                codec_selection_pref: Some(pref_str.clone()),
                ..Default::default()
            })
        })?;
        if let Some(active) = self.session.as_ref() {
            active.handle.set_codec_pref(pref);
        }
        let _ = self.set_combo_index(
            "DefaultCodecPrefBox",
            match pref {
                CodecSelectionPref::OfficeClear => 1,
                CodecSelectionPref::UltraLowLatency => 2,
                CodecSelectionPref::Auto | CodecSelectionPref::Manual(_) => 0,
            },
        );
        self.sync_quality_menu()?;
        self.show_session_toast(&format!(
            "已切换画质模式：{}（{}）",
            sess::codec_pref_label(pref),
            sess::codec_pref_hint(pref)
        ))
    }

    pub(crate) fn on_codec_choice_picked(
        &mut self,
        codec: rc_client_core::display_ctrl::StreamCodec,
    ) -> Result<()> {
        let Some(active) = self.session.as_ref() else {
            return Ok(());
        };
        if active.watch_only {
            return self.show_session_toast("观看模式下不可切换视频编码器");
        }
        // 双重门禁（覆盖 codec_choice == None 首包空窗与界面状态瞬时滞后）：
        // 统一按当前菜单模型校验目标编码是否可选，不支持双端硬编/硬解一律拦截并提示原因。
        let menu = crate::biz::session_codec_choice::build_codec_menu_entries(&self.quality);
        if let Some(entry) = menu.iter().find(|e| e.choice == codec) {
            if !entry.enabled {
                let reason = entry.subtitle.as_deref().unwrap_or("不支持硬编/硬解");
                return self.show_session_toast(&format!(
                    "{} 暂不可用：{reason}",
                    crate::biz::session_codec_choice::format_codec_display_name(codec)
                ));
            }
        }
        // 新发起一次切换/重试时清掉上次终态去重键，确保连续重试再次被拒/回退时仍弹提示。
        self.session_codec_feedback_key.clear();
        // 绝不在收到被控端与出画两阶段确认前篡改 self.quality.codec 或伪报成功。
        active.handle.send(
            rc_client_core::session_bridge::SessionCommand::SetCodecChoice {
                mode: rc_client_core::display_ctrl::CodecChoiceMode::Manual,
                codec: Some(codec),
            },
        );
        self.show_session_toast(&format!(
            "正在尝试切换至 {}…",
            crate::biz::session_codec_choice::format_codec_display_name(codec)
        ))
    }

    pub(crate) fn on_codec_reprobe(&mut self) -> Result<()> {
        if self
            .quality
            .codec_choice
            .as_ref()
            .is_some_and(|c| c.probing)
            || rc_client_core::codec_selector::is_default_hardware_caps_probe_in_flight()
        {
            return self.show_session_toast("正在检测硬件编解码能力，请稍候…");
        }
        let rev_before = rc_client_core::codec_selector::default_hardware_caps_revision();
        if let Some(active) = self.session.as_ref() {
            active
                .handle
                .send(rc_client_core::session_bridge::SessionCommand::TriggerCodecReprobe);
        } else {
            let _ = rc_client_core::codec_selector::trigger_forced_default_hardware_caps_probe();
        }
        crate::biz::session_codec_choice::notify_host_agent_reload_media_caps_async(rev_before);
        self.show_session_toast("已发起硬件编解码能力重新检测…")
    }

    pub(crate) fn apply_host_mute_and_send(
        &mut self,
        muted: bool,
        restore_on_exit: bool,
    ) -> Result<()> {
        if self.effective_session_watch_only() {
            self.sync_security_popover_ui()?;
            return self.show_session_toast("观看模式下不可修改被控端静音设置");
        }
        let prev_muted = self.session_host_muted;
        let prev_restore = self.session_host_restore_audio;
        if let Err(err) = self.save_prefs_patch_checked(|prefs| {
            prefs.apply_privacy_patch(PrivacyPrefsPatch {
                host_mute_on_connect: Some(muted),
                host_restore_audio_on_exit: Some(restore_on_exit),
                ..Default::default()
            })
        }) {
            self.session_host_muted = prev_muted;
            self.session_host_restore_audio = prev_restore;
            self.sync_security_popover_ui()?;
            self.sync_quality_menu()?;
            return self.show_session_toast(&err);
        }
        self.session_host_restore_audio = restore_on_exit;
        let desktop_ready = self.is_desktop_session_negotiated();
        if desktop_ready {
            self.session_host_muted = muted;
            if let Some(active) = self.session.as_ref() {
                active
                    .handle
                    .send_display_ctrl(DisplayControlMsg::SetHostMute {
                        muted,
                        restore_on_exit,
                    });
            }
        }
        self.sync_security_popover_ui()?;
        self.sync_quality_menu()?;
        if !desktop_ready {
            self.show_session_toast("已保存静音偏好，将在桌面连接就绪后自动生效")?;
        } else if muted != prev_muted {
            self.show_session_toast(if muted {
                "已开启被控端静音运行"
            } else {
                "已关闭被控端静音运行"
            })?;
        }
        Ok(())
    }

    pub(crate) fn apply_host_restore_audio_on_exit(&mut self, restore_on_exit: bool) -> Result<()> {
        let prev_restore = self.session_host_restore_audio;
        if let Err(err) = self.save_prefs_patch_checked(|prefs| {
            prefs.apply_privacy_patch(PrivacyPrefsPatch {
                host_restore_audio_on_exit: Some(restore_on_exit),
                ..Default::default()
            })
        }) {
            self.session_host_restore_audio = prev_restore;
            self.sync_quality_menu()?;
            return self.show_session_toast(&err);
        }
        self.session_host_restore_audio = restore_on_exit;
        if self.session_host_muted {
            if let Some(active) = self.session.as_ref().filter(|s| !s.watch_only) {
                active
                    .handle
                    .send_display_ctrl(DisplayControlMsg::SetHostMute {
                        muted: true,
                        restore_on_exit,
                    });
            }
        }
        self.sync_quality_menu()?;
        self.show_session_toast(if restore_on_exit {
            "已开启退出时恢复被控端声音"
        } else {
            "已关闭退出时恢复被控端声音"
        })
    }

    pub(crate) fn open_shortcuts_modal(&mut self) -> Result<()> {
        self.release_pressed_input();
        self.dismiss_session_popovers()?;
        let saved = self.prefs.lock().unwrap().shortcut_exceptions.clone();
        let Some(panel) = self.find_opt::<StackPanel>("ShortcutsListPanel") else {
            return Ok(());
        };
        let children = panel_children(&panel)?;
        children.Clear()?;
        self.session_shortcut_checks.clear();
        for item in &sess::SHORTCUT_CATALOG {
            let checked = saved.iter().any(|s| s.eq_ignore_ascii_case(item.id));
            let (row, cb) = widgets::session_shortcut_row(item.label, item.key_display, checked)?;
            children.Append(&as_ui_element(&row)?)?;
            self.session_shortcut_checks.push((item.id.to_string(), cb));
        }
        self.set_visible("ShortcutsModalOverlay", true)
    }

    pub(crate) fn save_shortcuts_modal(&mut self) -> Result<()> {
        let mut selected = Vec::new();
        for (id, cb) in &self.session_shortcut_checks {
            let on = cb
                .clone()
                .cast::<ToggleButton>()
                .and_then(|t| t.IsChecked())
                .and_then(|v| v.Value())
                .unwrap_or(false);
            if on {
                selected.push(id.clone());
            }
        }
        self.save_prefs_patch(|prefs| {
            prefs.apply_peripherals_patch(PeripheralsPrefsPatch {
                shortcut_exceptions: Some(selected.clone()),
                ..Default::default()
            })
        })?;
        self.sync_shortcut_policy_from_prefs();
        self.set_visible("ShortcutsModalOverlay", false)?;
        self.show_session_toast("已保存系统快捷键例外设置")
    }

    pub(crate) fn reset_shortcuts_modal(&mut self) -> Result<()> {
        for (_, cb) in &self.session_shortcut_checks {
            if let (Ok(t), Ok(prop)) = (
                cb.clone().cast::<ToggleButton>(),
                windows::Foundation::PropertyValue::CreateBoolean(false),
            ) {
                if let Ok(b) = prop.cast::<windows::Foundation::IReference<bool>>() {
                    let _ = t.SetIsChecked(&b);
                }
            }
        }
        Ok(())
    }
}
