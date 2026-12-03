//! 远程会话窗口外壳控制面（S1–S4 对齐 macOS）：
//! 顶栏多屏选项卡 / 虚拟屏创建、3 柱网络信号与 4 段式详情浮层、
//! S2 安全状态气泡（防窥模式 / 被控静音 / 自动锁屏 / mTLS 指纹）、
//! S3 控制中心多级菜单、隐私屏保与快捷键例外配置弹窗、以及会话内 Toast。

use super::{super::actions::*, super::App};
use rc_client_core::app_prefs::{self, ConnectionMode, PeripheralsPrefsPatch, PrivacyPrefsPatch};
use rc_client_core::codec_selector::CodecSelectionPref;
use rc_client_core::display_ctrl::{base64_encode, DisplayControlMsg, DisplayPreset};
use windows::core::{Interface, Result, HSTRING};
use windows::UI::Xaml::Controls::Primitives::{FlyoutBase, ToggleButton};
use windows::UI::Xaml::Controls::{
    Control, FontIcon, IconElement, Image, MenuFlyout, MenuFlyoutItem, MenuFlyoutItemBase,
    MenuFlyoutSeparator, MenuFlyoutSubItem, StackPanel,
};
use windows::UI::Xaml::RoutedEventHandler;

use crate::app::{as_ui_element, panel_children, set_checked};
use crate::biz::session::{self as sess, NetworkSignalLevel, SessionView};
use crate::ui::widgets;

const SESSION_TOOLBAR_HEIGHT: f64 = 40.0;
const PRIVACY_PRESET_COLORS: [&str; 6] = [
    "#1D3557", "#1F2937", "#1B4332", "#311B58", "#2B303A", "#0B0D11",
];

impl App {
    /// 统一接管 `sync_quality_menu` 入口：重建或刷新顶部「控制中心」菜单与当前会话顶栏状态。
    pub(crate) fn sync_quality_menu(&mut self) -> Result<()> {
        let interactive = self.quality_menu_interactive();
        if let Some(button) = self.find_opt::<Control>("SessionControlCenterBtn") {
            button.SetIsEnabled(interactive)?;
        }
        self.rebuild_control_center_menu()?;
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

    /// 渲染 S1 顶部多屏选项卡条与激活屏快捷分辨率 Flyout。
    pub(crate) fn render_display_tabs(&self) -> Result<()> {
        let Some(panel) = self.find_opt::<StackPanel>("SessionDisplayTabs") else {
            return Ok(());
        };
        let children = panel_children(&panel)?;
        children.Clear()?;
        let watch_only = self.session.as_ref().is_some_and(|s| s.watch_only);
        let negotiating = matches!(self.session_view, SessionView::Negotiated { .. });
        if let Some(add_btn) = self.find_opt::<Control>("SessionAddScreenBtn") {
            let _ = add_btn.SetIsEnabled(negotiating && !watch_only);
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
                let flyout = self.build_resolution_flyout()?;
                if let Ok(base) = flyout.cast::<FlyoutBase>() {
                    if let Ok(button) = btn.cast::<windows::UI::Xaml::Controls::Button>() {
                        let _ = button.SetFlyout(&base);
                    }
                }
            }
            children.Append(&as_ui_element(&tab_el)?)?;
            return Ok(());
        }

        let active_id = self.quality.active_display_id;
        for disp in &self.quality.display_items {
            let is_active = disp.id == active_id;
            let tooltip = if is_active {
                format!("{} — 点击切换分辨率或消除黑边", disp.name)
            } else {
                format!("{} — 点击切换至此屏", disp.name)
            };
            let (tab_el, select_btn, close_opt) =
                widgets::session_display_tab(&disp.name, is_active, disp.is_virtual, &tooltip)?;
            if is_active {
                if negotiating {
                    let flyout = self.build_resolution_flyout()?;
                    if let Ok(base) = flyout.cast::<FlyoutBase>() {
                        if let Ok(button) = select_btn.cast::<windows::UI::Xaml::Controls::Button>()
                        {
                            let _ = button.SetFlyout(&base);
                        }
                    }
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

    fn build_resolution_flyout(&self) -> Result<MenuFlyout> {
        let flyout = MenuFlyout::new()?;
        let items = flyout.Items()?;
        self.append_resolution_items(&items)?;
        items.Append(&MenuFlyoutSeparator::new()?.cast::<MenuFlyoutItemBase>()?)?;
        self.append_menu_item(
            &items,
            "一键消除黑边",
            Some("\u{E740}"),
            false,
            true,
            Action::SessionFitWindow,
        )?;
        Ok(flyout)
    }

    fn append_resolution_items(
        &self,
        items: &windows::Foundation::Collections::IVector<MenuFlyoutItemBase>,
    ) -> Result<()> {
        let presets =
            if self.quality.presets.is_empty() && self.quality.width > 0 && self.quality.height > 0
            {
                vec![DisplayPreset {
                    width: self.quality.width,
                    height: self.quality.height,
                    label: format!("{} × {}", self.quality.width, self.quality.height),
                    is_native: true,
                    is_hidpi: self.quality.display_hidpi,
                }]
            } else {
                self.quality.presets.clone()
            };
        let groups = sess::setting_groups(&self.quality, &self.quality_fps_options, "auto", false);
        let res_group = groups
            .into_iter()
            .find(|g| g.setting == StreamSetting::Resolution);
        let selected_idx = res_group.as_ref().map_or(0, |g| g.selected);
        for (idx, preset) in presets.iter().take(4).enumerate() {
            let checked = selected_idx == idx + 1;
            let label = sess::preset_option_label(preset, &self.quality);
            self.append_menu_item(
                items,
                &label,
                None,
                checked,
                true,
                Action::StreamSettingPicked(StreamSetting::Resolution, idx + 1),
            )?;
        }
        if presets.len() > 4 {
            let more_sub = MenuFlyoutSubItem::new()?;
            more_sub.SetText(HSTRING::from("更多分辨率"))?;
            let more_items = more_sub.Items()?;
            for (offset, preset) in presets.iter().skip(4).enumerate() {
                let idx = offset + 4;
                let checked = selected_idx == idx + 1;
                let label = sess::preset_option_label(preset, &self.quality);
                self.append_menu_item(
                    &more_items,
                    &label,
                    None,
                    checked,
                    true,
                    Action::StreamSettingPicked(StreamSetting::Resolution, idx + 1),
                )?;
            }
            items.Append(&more_sub.cast::<MenuFlyoutItemBase>()?)?;
        }
        Ok(())
    }

    /// 重建 S3「控制中心」完整层级菜单（含显示/画质模式/编码器/连接模式/窗口/声音/安全/外设/工具/更多）。
    fn rebuild_control_center_menu(&self) -> Result<()> {
        let Some(flyout) = self.find_opt::<MenuFlyout>("ControlCenterMenu") else {
            return Ok(());
        };
        let items = flyout.Items()?;
        items.Clear()?;
        let (
            bitrate_preset,
            show_hud,
            still_refine,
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
        let watch_only = self.session.as_ref().is_some_and(|s| s.watch_only);
        let groups = sess::setting_groups(
            &self.quality,
            &self.quality_fps_options,
            &bitrate_preset,
            watch_only,
        );

        // 当前屏幕分辨率与切屏
        let active_disp_name = self
            .quality
            .display_items
            .iter()
            .find(|d| d.id == self.quality.active_display_id)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "当前屏幕".to_string());
        self.append_submenu(&items, &active_disp_name, Some("\u{E7F4}"), true, |sub| {
            self.append_resolution_items(sub)
        })?;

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
            self.append_menu_item(
                &items,
                "切换下一个屏幕",
                Some("\u{E8AB}"),
                false,
                true,
                Action::SessionSwitchDisplay(next_id),
            )?;
        }
        Self::append_menu_sep(&items)?;

        // 画质子菜单（码率 / 帧率 / 画质模式 / 编码器 / 静止锐化 / 连接模式）
        self.append_submenu(&items, "画质", Some("\u{E714}"), true, |q_items| {
            self.append_submenu(q_items, "码率上限", None, true, |sub| {
                if let Some(bg) = groups.iter().find(|g| g.setting == StreamSetting::Bitrate) {
                    for (idx, opt) in bg.options.iter().enumerate() {
                        self.append_menu_item(
                            sub,
                            opt,
                            None,
                            idx == bg.selected,
                            true,
                            Action::StreamSettingPicked(StreamSetting::Bitrate, idx),
                        )?;
                    }
                }
                Ok(())
            })?;
            self.append_submenu(q_items, "目标帧率", None, true, |sub| {
                if let Some(fg) = groups.iter().find(|g| g.setting == StreamSetting::Fps) {
                    let fg_selected = fg.selected;
                    for (idx, fps) in self.quality_fps_options.iter().enumerate() {
                        let label = sess::fps_option_label(*fps, self.quality.max_fps);
                        self.append_menu_item(
                            sub,
                            &label,
                            None,
                            fg_selected == idx + 1,
                            true,
                            Action::StreamSettingPicked(StreamSetting::Fps, idx + 1),
                        )?;
                    }
                }
                Ok(())
            })?;
            self.append_submenu(q_items, "画质模式", None, true, |sub| {
                for &pref in &sess::CODEC_PREF_OPTIONS {
                    self.append_menu_item(
                        sub,
                        sess::codec_pref_label(pref),
                        None,
                        codec_pref == pref,
                        true,
                        Action::SessionCodecPrefPicked(pref),
                    )?;
                }
                Ok(())
            })?;
            if let Some(cg) = groups.iter().find(|g| g.setting == StreamSetting::Codec) {
                self.append_submenu(q_items, "视频编码器", None, cg.enabled, |sub| {
                    for (idx, opt) in
                        cg.options
                            .iter()
                            .enumerate()
                            .skip(if cg.enabled { 1 } else { 0 })
                    {
                        self.append_menu_item(
                            sub,
                            opt,
                            None,
                            idx == cg.selected,
                            cg.enabled,
                            Action::StreamSettingPicked(StreamSetting::Codec, idx),
                        )?;
                    }
                    Ok(())
                })?;
            }
            let refine_paused = codec_pref == CodecSelectionPref::UltraLowLatency;
            let refine_label = if refine_paused {
                "静止画面无损文字锐化（游戏模式已暂停）"
            } else {
                "静止画面无损文字锐化"
            };
            self.append_menu_item(
                q_items,
                refine_label,
                None,
                still_refine && !refine_paused,
                !refine_paused,
                Action::SessionStillRefinementToggle,
            )?;
            self.append_submenu(q_items, "连接模式", None, true, |sub| {
                for (mode, label) in [
                    (ConnectionMode::Auto, "自动"),
                    (ConnectionMode::P2pOnly, "仅 P2P"),
                    (ConnectionMode::TcpRelay, "TCP 中继"),
                ] {
                    self.append_menu_item(
                        sub,
                        label,
                        None,
                        conn_mode == mode,
                        true,
                        Action::SessionConnectionModePicked(mode),
                    )?;
                }
                Ok(())
            })
        })?;

        // 窗口子菜单
        self.append_submenu(&items, "窗口", Some("\u{E737}"), true, |sub| {
            self.append_menu_item(
                sub,
                "一键消除黑边",
                Some("\u{E740}"),
                false,
                true,
                Action::SessionFitWindow,
            )?;
            self.append_menu_item(
                sub,
                if self.fullscreen {
                    "退出全屏幕"
                } else {
                    "进入全屏幕"
                },
                None,
                false,
                true,
                Action::SessionFullscreen,
            )
        })?;

        // 声音子菜单
        self.append_submenu(&items, "声音", Some("\u{E767}"), true, |sub| {
            self.append_menu_item(
                sub,
                "播放远端声音",
                None,
                !self.chrome.local_prefs.audio_muted,
                true,
                Action::SessionMuteClicked,
            )
        })?;

        // 安全子菜单
        self.append_submenu(&items, "安全", Some("\u{E83D}"), true, |sec_items| {
            self.append_menu_item(
                sec_items,
                "观看模式（禁止操作）",
                None,
                watch_only,
                true,
                Action::SessionWatchOnlyToggle,
            )?;
            self.append_menu_item(
                sec_items,
                "立即锁定被控端屏幕",
                Some("\u{E72E}"),
                false,
                !watch_only,
                Action::SessionLockRemoteNow,
            )?;
            self.append_menu_item(
                sec_items,
                "远程结束后自动锁屏",
                None,
                lock_on_exit,
                true,
                Action::SessionAutoLockExitToggle,
            )?;
            Self::append_menu_sep(sec_items)?;
            self.append_menu_item(
                sec_items,
                "被控端静音运行",
                None,
                self.session_host_muted,
                !watch_only,
                Action::SessionHostMuteToggle,
            )?;
            self.append_menu_item(
                sec_items,
                "远程结束后恢复声音设置",
                None,
                self.session_host_restore_audio,
                true,
                Action::SessionHostRestoreAudioToggle,
            )?;
            self.append_submenu(
                sec_items,
                "被控端防窥模式",
                None,
                true,
                |priv_items| {
                    for (mode_val, mode_title) in [
                        ("off", "不启用"),
                        ("privacy", "隐私屏保"),
                        ("black", "黑屏防窥"),
                    ] {
                        self.append_menu_item(
                            priv_items,
                            mode_title,
                            None,
                            self.session_privacy_mode == mode_val,
                            !watch_only,
                            Action::SessionPrivacyModePicked(mode_val.to_string()),
                        )?;
                    }
                    Self::append_menu_sep(priv_items)?;
                    self.append_menu_item(
                        priv_items,
                        "设置隐私屏保…",
                        Some("\u{E722}"),
                        false,
                        !watch_only,
                        Action::SessionPrivacyOpenModal,
                    )
                },
            )
        })?;

        // 外设子菜单
        self.append_submenu(&items, "外设", Some("\u{E962}"), true, |peri_items| {
            self.append_menu_item(
                peri_items,
                "发送系统快捷键到被控端",
                None,
                send_sys_shortcuts,
                !watch_only,
                Action::SessionSendSysShortcutsToggle,
            )?;
            self.append_menu_item(
                peri_items,
                "配置快捷键…",
                None,
                false,
                true,
                Action::SessionShortcutsOpenModal,
            )?;
            self.append_submenu(peri_items, "鼠标模式", None, true, |sub| {
                if let Some(mg) = groups.iter().find(|g| g.setting == StreamSetting::Mouse) {
                    for (idx, opt) in mg.options.iter().enumerate() {
                        self.append_menu_item(
                            sub,
                            opt,
                            None,
                            idx == mg.selected,
                            mg.enabled,
                            Action::StreamSettingPicked(StreamSetting::Mouse, idx),
                        )?;
                    }
                }
                Ok(())
            })?;
            self.append_submenu(peri_items, "快捷发送组合键", None, true, |sub| {
                for (idx, (_, title, key_tip, _)) in sess::QUICK_COMBOS.iter().enumerate() {
                    self.append_menu_item(
                        sub,
                        &format!("{title} ({key_tip})"),
                        None,
                        false,
                        !watch_only,
                        Action::SessionSendCombo(idx),
                    )?;
                }
                Ok(())
            })
        })?;

        // 工具子菜单
        self.append_submenu(&items, "工具", Some("\u{E90F}"), true, |sub| {
            self.append_menu_item(
                sub,
                "文件传输",
                Some("\u{E8AB}"),
                false,
                self.tool_perms.allow_file_transfer && !watch_only,
                Action::SessionOpenToolPanelTab(1),
            )?;
            self.append_menu_item(
                sub,
                "远程终端",
                Some("\u{E756}"),
                false,
                self.tool_perms.allow_terminal && !watch_only,
                Action::SessionOpenToolPanelTab(0),
            )?;
            self.append_menu_item(
                sub,
                "端口映射",
                Some("\u{E8AC}"),
                false,
                self.tool_perms.allow_port_map && !watch_only,
                Action::SessionOpenToolPanelTab(2),
            )
        })?;

        // 剪贴板 / 更多 / 全屏 / 退出
        self.append_menu_item(
            &items,
            "剪贴板同步",
            Some("\u{E77F}"),
            self.session_clipboard_enabled,
            !watch_only,
            Action::SessionToggleClipboard,
        )?;
        self.append_submenu(&items, "更多", Some("\u{E712}"), true, |sub| {
            self.append_menu_item(
                sub,
                "显示网络状态",
                None,
                show_hud,
                true,
                Action::SessionToggleHud,
            )?;
            self.append_menu_item(
                sub,
                "请求强制关键帧 (IDR)",
                None,
                false,
                true,
                Action::SessionRequestIdr,
            )
        })?;
        Self::append_menu_sep(&items)?;
        self.append_menu_item(
            &items,
            if self.fullscreen {
                "退出全屏幕"
            } else {
                "进入全屏幕"
            },
            Some("\u{E740}"),
            false,
            true,
            Action::SessionFullscreen,
        )?;
        Self::append_menu_sep(&items)?;
        self.append_menu_item(
            &items,
            "退出远控",
            Some("\u{E7E8}"),
            false,
            true,
            Action::SessionDisconnect,
        )?;
        Ok(())
    }

    fn append_submenu<F>(
        &self,
        parent: &windows::Foundation::Collections::IVector<MenuFlyoutItemBase>,
        text: &str,
        glyph: Option<&str>,
        enabled: bool,
        build: F,
    ) -> Result<()>
    where
        F: FnOnce(&windows::Foundation::Collections::IVector<MenuFlyoutItemBase>) -> Result<()>,
    {
        let sub = MenuFlyoutSubItem::new()?;
        sub.SetText(HSTRING::from(text))?;
        if let Some(g) = glyph {
            sub.SetIcon(&menu_glyph(g, 14.0)?)?;
        }
        if !enabled {
            sub.clone().cast::<Control>()?.SetIsEnabled(false)?;
        }
        build(&sub.Items()?)?;
        parent.Append(&sub.cast::<MenuFlyoutItemBase>()?)
    }

    fn append_menu_sep(
        items: &windows::Foundation::Collections::IVector<MenuFlyoutItemBase>,
    ) -> Result<()> {
        items.Append(&MenuFlyoutSeparator::new()?.cast::<MenuFlyoutItemBase>()?)
    }

    fn append_menu_item(
        &self,
        items: &windows::Foundation::Collections::IVector<MenuFlyoutItemBase>,
        text: &str,
        glyph: Option<&str>,
        checked: bool,
        enabled: bool,
        action: Action,
    ) -> Result<()> {
        let item = MenuFlyoutItem::new()?;
        item.SetText(HSTRING::from(text))?;
        if checked {
            item.SetIcon(&menu_glyph("\u{E73E}", 12.0)?)?;
        } else if let Some(g) = glyph {
            item.SetIcon(&menu_glyph(g, 13.0)?)?;
        } else {
            item.SetIcon(&menu_glyph(" ", 12.0)?)?;
        }
        item.clone().cast::<Control>()?.SetIsEnabled(enabled)?;
        let sender = self.sender();
        item.Click(RoutedEventHandler::new(move |_, _| {
            sender.send(Event::Click(action.clone()));
            Ok(())
        }))?;
        items.Append(&item.cast::<MenuFlyoutItemBase>()?)
    }

    /// 刷新顶栏 3 柱信号图标与颜色，并与 4 段详情浮层一致。
    pub(crate) fn sync_net_signal_icon(&self) {
        let model = sess::build_network_popover_model(
            &self.session_view,
            self.session_hud.as_ref(),
            &self.quality,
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
        );
        self.paint_signal_bars(model.level, "PopNetBar1", "PopNetBar2", "PopNetBar3");
        self.label("PopNetRtt", &model.rtt_text)?;
        self.label("PopNetFrameMs", &model.frame_ms_text)?;
        self.label("PopNetFps", &model.fps_text)?;
        self.label("PopNetBitrate", &model.bitrate_text)?;
        self.label("PopNetLoss", &model.loss_text)?;
        self.label("PopNetChannel", &model.channel_text)?;
        self.label("PopNetRemoteIp", &model.remote_ip_text)?;
        self.label("PopNetLocalIp", &model.local_ip_text)?;
        self.label("PopNetClientVer", &model.client_ver_text)?;
        self.label("PopNetClientOs", &model.client_os_text)?;
        self.label("PopNetHwCodec", &model.hw_codec_text)?;
        self.label("PopNetCodec", &model.codec_mode_text)?;
        self.label("PopNetCapture", &model.capture_text)
    }

    /// 刷新 S2 安全状态浮层及盾徽警告圆点（仅当防窥=关 且 自动锁屏=关 提示「需关注」）。
    pub(crate) fn sync_security_popover_ui(&mut self) -> Result<()> {
        self.session_syncing_security_ui = true;
        let privacy_idx = match self.session_privacy_mode.as_str() {
            "privacy" => 0,
            "black" => 1,
            _ => 2,
        };
        let _ = self.set_combo_index("SecPrivacyCombo", privacy_idx);
        let desc = match self.session_privacy_mode.as_str() {
            "privacy" => "被控端屏幕已防护，遮挡屏幕内容",
            "black" => "被控端已黑屏，防止周围窥视",
            _ => "被控端屏幕内容当前可见",
        };
        let _ = self.label("SecPrivacyDesc", desc);

        let lock_on_exit = self.prefs.lock().unwrap().lock_on_exit;
        let show_warn = self.session_privacy_mode == "off" && !lock_on_exit;
        let _ = self.set_visible("SecurityWarningPill", show_warn);
        let _ = self.set_visible("SessionShieldWarnDot", show_warn);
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
        self.session_syncing_security_ui = false;
        Ok(())
    }

    /// 打开或切换 S2 安全状态浮层 / 4 段网络详情浮层，并自动关闭对侧浮层。
    pub(crate) fn toggle_session_popover(&mut self, target: &str) -> Result<()> {
        let was_visible = self
            .find_opt::<windows::UI::Xaml::UIElement>(target)
            .and_then(|e| e.Visibility().ok())
            == Some(windows::UI::Xaml::Visibility::Visible);
        self.dismiss_session_popovers()?;
        if !was_visible {
            if target == "NetDetailPopoverOverlay" {
                self.render_net_detail_popover()?;
            } else if target == "SecurityPopoverOverlay" {
                self.sync_security_popover_ui()?;
            }
            self.set_visible(target, true)?;
        }
        Ok(())
    }

    pub(crate) fn dismiss_session_popovers(&self) -> Result<()> {
        let _ = self.set_visible("SecurityPopoverOverlay", false);
        let _ = self.set_visible("NetDetailPopoverOverlay", false);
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

    /// 同步舞台底部 3 档连接模式分段按钮激活态。
    pub(crate) fn sync_stage_conn_mode_buttons(&self) -> Result<()> {
        let mode = self.prefs.lock().unwrap().connection_mode;
        for (name, target) in [
            ("StageConnAuto", ConnectionMode::Auto),
            ("StageConnP2p", ConnectionMode::P2pOnly),
            ("StageConnRelay", ConnectionMode::TcpRelay),
        ] {
            if let Some(btn) = self.find_opt::<ToggleButton>(name) {
                set_checked(&btn, mode == target)?;
            }
        }
        Ok(())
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

    pub(crate) fn apply_privacy_mode_and_send(
        &mut self,
        mode: &str,
        preset_override: Option<String>,
    ) -> Result<()> {
        let preset = preset_override.unwrap_or_else(|| self.session_privacy_preset.clone());
        let custom_b64 = if preset == "custom" {
            let prefs = self.prefs.lock().unwrap();
            prefs
                .privacy_custom_image
                .as_deref()
                .and_then(|file| {
                    app_prefs::load_privacy_custom_image(&app_prefs::default_privacy_dir(), file)
                })
                .map(|bytes| base64_encode(&bytes))
        } else {
            None
        };
        self.session_privacy_mode = mode.to_string();
        self.session_privacy_preset = preset.clone();
        self.save_prefs_patch(|prefs| {
            prefs.apply_privacy_patch(PrivacyPrefsPatch {
                privacy_mode: Some(mode.to_string()),
                privacy_preset: Some(preset.clone()),
                ..Default::default()
            })
        })?;
        if let Some(active) = self.session.as_ref() {
            active
                .handle
                .send_display_ctrl(DisplayControlMsg::SetPrivacyMode {
                    mode: mode.to_string(),
                    preset,
                    custom_image_base64: custom_b64,
                });
        }
        self.sync_security_popover_ui()?;
        self.sync_quality_menu()?;
        let msg = match mode {
            "privacy" => "已开启被控端隐私屏保",
            "black" => "已开启被控端黑屏防窥",
            _ => "已关闭被控端防窥模式",
        };
        self.show_session_toast(msg)
    }

    pub(crate) fn apply_host_mute_and_send(
        &mut self,
        muted: bool,
        restore_on_exit: bool,
    ) -> Result<()> {
        self.session_host_muted = muted;
        self.session_host_restore_audio = restore_on_exit;
        self.save_prefs_patch(|prefs| {
            prefs.apply_privacy_patch(PrivacyPrefsPatch {
                host_mute_on_connect: Some(muted),
                host_restore_audio_on_exit: Some(restore_on_exit),
                ..Default::default()
            })
        })?;
        if let Some(active) = self.session.as_ref() {
            active
                .handle
                .send_display_ctrl(DisplayControlMsg::SetHostMute {
                    muted,
                    restore_on_exit,
                });
        }
        self.sync_security_popover_ui()?;
        self.sync_quality_menu()
    }

    pub(crate) fn open_privacy_modal(&mut self) -> Result<()> {
        self.dismiss_session_popovers()?;
        self.session_privacy_draft_preset = self.session_privacy_preset.clone();
        self.render_privacy_modal()?;
        self.set_visible("PrivacyModalOverlay", true)
    }

    pub(crate) fn render_privacy_modal(&self) -> Result<()> {
        let custom_data_url = {
            let prefs = self.prefs.lock().unwrap();
            prefs.privacy_custom_data_url(&app_prefs::default_privacy_dir())
        };
        self.set_visible("PrivacyUseCustomBtn", custom_data_url.is_some())?;
        if let Some(url) = custom_data_url.as_deref() {
            self.label("PrivacyCustomStatus", "已上传自定义图片")?;
            if let Some(bytes) = sess::parse_data_url_image(url) {
                if let Some(bmp) = crate::ui::brand::decode_image_bitmap(&bytes) {
                    if let Ok(src) = bmp.cast::<windows::UI::Xaml::Media::ImageSource>() {
                        if let Some(img) = self.find_opt::<Image>("PrivacyCustomPreviewImg") {
                            let _ = img.SetSource(&src);
                        }
                        self.set_visible("PrivacyCustomPreviewBox", true)?;
                    }
                }
            }
        } else {
            self.label(
                "PrivacyCustomStatus",
                "支持 JPG / PNG（自动压缩 ≤ 220 KiB）",
            )?;
            self.set_visible("PrivacyCustomPreviewBox", false)?;
        }

        let Some(panel) = self.find_opt::<StackPanel>("PrivacyPresetsPanel") else {
            return Ok(());
        };
        let children = panel_children(&panel)?;
        children.Clear()?;
        for chunk in sess::PRIVACY_PRESETS
            .iter()
            .enumerate()
            .collect::<Vec<_>>()
            .chunks(3)
        {
            let row = StackPanel::new()?;
            row.SetOrientation(windows::UI::Xaml::Controls::Orientation::Horizontal)?;
            row.SetSpacing(8.0)?;
            let row_children = panel_children(&row)?;
            for &(idx, (id, title)) in chunk {
                let selected = self.session_privacy_draft_preset == *id;
                let (tile, btn) = widgets::session_privacy_preset(
                    title,
                    PRIVACY_PRESET_COLORS[idx % PRIVACY_PRESET_COLORS.len()],
                    selected,
                )?;
                let sender = self.sender();
                let preset_id = id.to_string();
                btn.Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::SessionPrivacySelectPreset(
                        preset_id.clone(),
                    )));
                    Ok(())
                }))?;
                row_children.Append(&as_ui_element(&tile)?)?;
            }
            children.Append(&row.cast::<windows::UI::Xaml::UIElement>()?)?;
        }
        Ok(())
    }

    pub(crate) fn pick_privacy_custom_image(&mut self) -> Result<()> {
        let Some(path) = crate::ui::dialogs::pick_file() else {
            return Ok(());
        };
        let Some(jpeg) =
            rc_win32core::image::scale_file_to_jpeg(std::path::Path::new(&path), 1280, 720)
        else {
            return self.show_session_toast("所选文件无法解析为图片");
        };
        let filename =
            match app_prefs::save_privacy_custom_image(&app_prefs::default_privacy_dir(), &jpeg) {
                Ok(name) => name,
                Err(err) => return self.show_session_toast(&format!("保存图片失败：{err}")),
            };
        {
            let mut prefs = self.prefs.lock().unwrap();
            prefs.privacy_custom_image = Some(filename);
            if let Err(err) = app_prefs::save_to_path(&app_prefs::default_prefs_path(), &prefs) {
                tracing::warn!("[privacy] 落盘自定义图片配置失败：{err}");
            }
        }
        self.session_privacy_draft_preset = "custom".to_string();
        self.render_privacy_modal()?;
        self.show_session_toast("自定义屏保图片已保存")
    }

    pub(crate) fn open_shortcuts_modal(&mut self) -> Result<()> {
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

fn menu_glyph(glyph: &str, size: f64) -> Result<IconElement> {
    let icon = FontIcon::new()?;
    icon.SetFontFamily(
        windows::UI::Xaml::Media::FontFamily::CreateInstanceWithName(HSTRING::from(
            "Segoe MDL2 Assets",
        ))?,
    )?;
    icon.SetGlyph(HSTRING::from(glyph))?;
    icon.SetFontSize(size)?;
    icon.cast()
}
