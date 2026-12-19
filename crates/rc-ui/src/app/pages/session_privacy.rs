//! 远程会话隐私屏保与自定义屏保弹窗/全屏预览子模块（与 macOS 机制逻辑对齐）。

use super::{super::actions::*, super::App};
use rc_client_core::app_prefs::{self, PrivacyPrefsPatch};
use rc_client_core::display_ctrl::{base64_encode, DisplayControlMsg};
use windows::core::{Interface, Result};
use windows::UI::Xaml::Controls::{Control, Image, StackPanel};
use windows::UI::Xaml::RoutedEventHandler;

use crate::app::{as_ui_element, panel_children};
use crate::biz::session::{self as sess, SessionView};
use crate::ui::widgets;

impl App {
    /// 当前会话是否处于只读观看态（在 `Connecting` 尚未挂载 `self.session` 时回退到 `self.peer_watch_only`）。
    pub(crate) fn effective_session_watch_only(&self) -> bool {
        self.session
            .as_ref()
            .map_or(self.peer_watch_only, |s| s.watch_only)
    }

    /// 当前会话是否已完成协商且处于可下发桌面显示控制消息的非纯工具桌面态。
    pub(crate) fn is_desktop_session_negotiated(&self) -> bool {
        matches!(self.session_view, SessionView::Negotiated { .. })
            && self.session.as_ref().is_some_and(|s| !s.tools_only)
    }

    /// 在非观看、非纯工具的桌面会话首次协商就绪后，按已持久化偏好自动补发防窥模式与被控端静音（对齐 macOS `applySavedSessionPrefsIfReady`）。
    pub(crate) fn apply_saved_session_prefs_if_ready(&mut self) -> Result<()> {
        if self.initial_session_prefs_applied {
            return Ok(());
        }
        let negotiated = matches!(self.session_view, SessionView::Negotiated { .. });
        let Some((watch_only, tools_only)) =
            self.session.as_ref().map(|s| (s.watch_only, s.tools_only))
        else {
            return Ok(());
        };
        if !negotiated || watch_only || tools_only {
            return Ok(());
        }
        let (saved_mode, saved_preset, host_mute_on_connect, host_restore_audio_on_exit) = {
            let p = self.prefs.lock().unwrap();
            (
                p.privacy_mode.clone(),
                p.privacy_preset.clone(),
                p.host_mute_on_connect,
                p.host_restore_audio_on_exit,
            )
        };
        let should_apply_privacy = sess::should_auto_apply_saved_privacy(
            self.initial_session_prefs_applied,
            negotiated,
            watch_only,
            tools_only,
            &saved_mode,
        );
        let should_apply_host_mute = sess::should_auto_apply_saved_host_mute(
            self.initial_session_prefs_applied,
            negotiated,
            watch_only,
            tools_only,
            host_mute_on_connect,
        );
        self.initial_session_prefs_applied = true;
        // 捕获防窥分支 UI 同步结果，确保即便防窥 XAML 刷新异常也不短路漏发 SetHostMute
        let privacy_res = if should_apply_privacy {
            self.apply_privacy_mode_and_send_opts(&saved_mode, Some(saved_preset), false, false)
        } else {
            Ok(())
        };
        if should_apply_host_mute {
            self.session_host_muted = true;
            self.session_host_restore_audio = host_restore_audio_on_exit;
            if let Some(active) = self.session.as_ref() {
                active
                    .handle
                    .send_display_ctrl(DisplayControlMsg::SetHostMute {
                        muted: true,
                        restore_on_exit: host_restore_audio_on_exit,
                    });
            }
            self.sync_security_popover_ui()?;
            self.sync_quality_menu()?;
        }
        privacy_res
    }

    pub(crate) fn apply_privacy_mode_and_send(
        &mut self,
        mode: &str,
        preset_override: Option<String>,
    ) -> Result<()> {
        self.apply_privacy_mode_and_send_opts(mode, preset_override, true, true)
    }

    fn load_saved_custom_privacy_image_bytes(&self) -> Option<Vec<u8>> {
        let filename = {
            let prefs = self.prefs.lock().unwrap();
            prefs.privacy_custom_image.clone()
        }?;
        let bytes =
            app_prefs::load_privacy_custom_image(&app_prefs::default_privacy_dir(), &filename)?;
        if bytes.is_empty() || bytes.len() > sess::PRIVACY_CUSTOM_IMAGE_MAX_BYTES {
            tracing::warn!(
                "[privacy] 忽略超限或空自定义屏保图：len={} max={}",
                bytes.len(),
                sess::PRIVACY_CUSTOM_IMAGE_MAX_BYTES
            );
            return None;
        }
        Some(bytes)
    }

    pub(crate) fn apply_privacy_mode_and_send_opts(
        &mut self,
        mode: &str,
        preset_override: Option<String>,
        persist: bool,
        show_toast: bool,
    ) -> Result<()> {
        if self.effective_session_watch_only() {
            self.sync_security_popover_ui()?;
            if show_toast {
                return self.show_session_toast("观看模式下不可修改被控端防窥隐私设置");
            }
            return Ok(());
        }
        let norm_mode = sess::normalize_privacy_mode(mode);
        let mut eff_preset = sess::normalize_privacy_preset(
            preset_override
                .as_deref()
                .unwrap_or(&self.session_privacy_preset),
        )
        .to_string();
        let custom_b64 = if norm_mode == "privacy" && eff_preset == "custom" {
            match self.load_saved_custom_privacy_image_bytes() {
                Some(bytes) => Some(base64_encode(&bytes)),
                None => {
                    eff_preset = "preset-1".to_string();
                    None
                }
            }
        } else {
            None
        };

        let prev_mode = self.session_privacy_mode.clone();
        let prev_preset = self.session_privacy_preset.clone();

        if persist {
            if let Err(err) = self.save_prefs_patch_checked(|prefs| {
                prefs.apply_privacy_patch(PrivacyPrefsPatch {
                    privacy_mode: Some(norm_mode.to_string()),
                    privacy_preset: Some(eff_preset.clone()),
                    ..Default::default()
                })
            }) {
                self.session_privacy_mode = prev_mode;
                self.session_privacy_preset = prev_preset;
                self.sync_security_popover_ui()?;
                self.sync_quality_menu()?;
                return self.show_session_toast(&err);
            }
        }

        self.session_privacy_preset = eff_preset.clone();
        let desktop_ready = self.is_desktop_session_negotiated();
        if desktop_ready {
            self.session_privacy_mode = norm_mode.to_string();
            if let Some(active) = self.session.as_ref() {
                active
                    .handle
                    .send_display_ctrl(DisplayControlMsg::SetPrivacyMode {
                        mode: norm_mode.to_string(),
                        preset: eff_preset,
                        custom_image_base64: custom_b64,
                    });
            }
        }
        self.sync_security_popover_ui()?;
        self.sync_quality_menu()?;
        if show_toast {
            let msg = if !desktop_ready {
                "已保存防窥模式偏好，将在桌面连接就绪后自动生效"
            } else {
                match norm_mode {
                    "privacy" => "已开启被控端隐私屏保",
                    "black" => "已开启被控端黑屏防窥",
                    _ => "已关闭被控端防窥模式",
                }
            };
            self.show_session_toast(msg)?;
        }
        Ok(())
    }

    pub(crate) fn open_privacy_modal(&mut self) -> Result<()> {
        if self.effective_session_watch_only() {
            return self.show_session_toast("观看模式下不可配置被控端隐私屏保");
        }
        self.release_pressed_input();
        self.dismiss_session_popovers()?;
        self.session_privacy_draft_preset =
            sess::normalize_privacy_preset(&self.session_privacy_preset).to_string();
        self.render_privacy_modal()?;
        self.set_visible("PrivacyModalOverlay", true)
    }

    pub(crate) fn render_privacy_modal(&self) -> Result<()> {
        let watch_only = self.session.as_ref().is_some_and(|s| s.watch_only);
        let custom_bytes = self.load_saved_custom_privacy_image_bytes();
        let has_custom = custom_bytes.is_some();
        let custom_selected = has_custom && self.session_privacy_draft_preset == "custom";

        if let Some(card) = self.find_opt::<Control>("PrivacyCustomCardBtn") {
            let _ = card.SetIsEnabled(!watch_only);
            let border_hex = if custom_selected {
                "#4B7BFF"
            } else {
                "#2A3442"
            };
            if let Ok(brush) = widgets::solid_brush(border_hex) {
                let _ = card.SetBorderBrush(&brush);
            }
        }
        for btn_name in ["PrivacyPickCustomBtn", "PrivacyConfirmBtn"] {
            if let Some(ctrl) = self.find_opt::<Control>(btn_name) {
                let _ = ctrl.SetIsEnabled(!watch_only);
            }
        }
        self.set_visible("PrivacyCustomCheck", custom_selected)?;
        self.set_visible("PrivacyLastUsedBadge", has_custom)?;

        if let Some(bytes) = custom_bytes.as_deref() {
            self.label(
                "PrivacyCustomStatus",
                "点击卡片选中自定义图，或点击右侧更换图片",
            )?;
            let mut decoded = false;
            if let Some(bmp) = crate::ui::brand::decode_image_bitmap(bytes) {
                if let Ok(src) = bmp.cast::<windows::UI::Xaml::Media::ImageSource>() {
                    if let Some(img) = self.find_opt::<Image>("PrivacyCustomPreviewImg") {
                        let _ = img.SetSource(&src);
                        decoded = true;
                    }
                }
            }
            self.set_visible("PrivacyCustomPreviewImg", decoded)?;
            self.set_visible("PrivacyCustomEmptyText", !decoded)?;
        } else {
            self.label(
                "PrivacyCustomStatus",
                "支持 PNG / JPG / WebP（自动压缩 ≤ 220 KiB）",
            )?;
            self.set_visible("PrivacyCustomPreviewImg", false)?;
            self.set_visible("PrivacyCustomEmptyText", true)?;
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
                let (start_hex, end_hex) =
                    sess::PRIVACY_PRESET_GRADIENTS[idx % sess::PRIVACY_PRESET_GRADIENTS.len()];
                let (tile, btn) =
                    widgets::session_privacy_preset(title, start_hex, end_hex, selected)?;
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

    pub(crate) fn on_privacy_custom_card_click(&mut self) -> Result<()> {
        if self.session.as_ref().is_some_and(|s| s.watch_only) {
            return self.show_session_toast("观看模式下不可配置被控端隐私屏保");
        }
        if self.load_saved_custom_privacy_image_bytes().is_some() {
            self.session_privacy_draft_preset = "custom".to_string();
            return self.render_privacy_modal();
        }
        self.pick_privacy_custom_image()
    }

    pub(crate) fn pick_privacy_custom_image(&mut self) -> Result<()> {
        if self.session.as_ref().is_some_and(|s| s.watch_only) {
            return self.show_session_toast("观看模式下不可上传自定义屏保图片");
        }
        let Some(path) = crate::ui::dialogs::pick_image_file() else {
            return Ok(());
        };
        self.privacy_image_op_seq = self.privacy_image_op_seq.wrapping_add(1);
        let seq = self.privacy_image_op_seq;
        let sender = self.sender();
        std::thread::spawn(move || {
            let result = rc_win32core::image::scale_file_to_bounded_jpeg(
                std::path::Path::new(&path),
                1280,
                720,
                sess::PRIVACY_CUSTOM_IMAGE_MAX_BYTES,
            )
            .ok_or_else(|| "所选图片无法解码或压缩后仍超过传输上限（220 KiB）".to_string());
            sender.send(Event::PrivacyImageProcessed { seq, result });
        });
        self.show_session_toast("正在压缩并保存自定义屏保图片…")
    }

    pub(crate) fn on_privacy_image_processed(
        &mut self,
        seq: u64,
        result: std::result::Result<Vec<u8>, String>,
    ) -> Result<()> {
        if seq != self.privacy_image_op_seq {
            return Ok(());
        }
        if self.session.as_ref().is_some_and(|s| s.watch_only) {
            return Ok(());
        }
        let jpeg = match result {
            Ok(bytes) => bytes,
            Err(err) => return self.show_session_toast(&err),
        };
        let filename =
            match app_prefs::save_privacy_custom_image(&app_prefs::default_privacy_dir(), &jpeg) {
                Ok(name) => name,
                Err(err) => return self.show_session_toast(&format!("保存图片失败：{err}")),
            };
        if let Err(err) = self.save_prefs_patch_checked(|prefs| {
            prefs.privacy_custom_image = Some(filename.clone());
            Ok(())
        }) {
            return self.show_session_toast(&err);
        }
        self.session_privacy_draft_preset = "custom".to_string();
        self.render_privacy_modal()?;
        if self
            .find_opt::<windows::UI::Xaml::UIElement>("PrivacyPreviewOverlay")
            .and_then(|e| e.Visibility().ok())
            == Some(windows::UI::Xaml::Visibility::Visible)
        {
            let _ = self.render_privacy_preview();
        }
        self.show_session_toast("自定义屏保图片已保存")
    }

    pub(crate) fn open_privacy_preview(&mut self) -> Result<()> {
        self.render_privacy_preview()?;
        self.set_visible("PrivacyPreviewOverlay", true)
    }

    pub(crate) fn close_privacy_preview(&self) -> Result<()> {
        self.set_visible("PrivacyPreviewOverlay", false)
    }

    pub(crate) fn render_privacy_preview(&self) -> Result<()> {
        let draft = sess::normalize_privacy_preset(&self.session_privacy_draft_preset);
        let idx = sess::privacy_preset_index(draft);
        let (start_hex, end_hex) = sess::PRIVACY_PRESET_GRADIENTS[idx];
        if let (Some(surface), Ok(brush)) = (
            self.find_opt::<windows::UI::Xaml::Controls::Border>("PrivacyPreviewSurface"),
            widgets::linear_gradient_brush(start_hex, end_hex),
        ) {
            let _ = surface.SetBackground(&brush);
        }
        let mut show_custom_img = false;
        if draft == "custom" {
            if let Some(bytes) = self.load_saved_custom_privacy_image_bytes() {
                if let Some(bmp) = crate::ui::brand::decode_image_bitmap(&bytes) {
                    if let Ok(src) = bmp.cast::<windows::UI::Xaml::Media::ImageSource>() {
                        if let Some(img) = self.find_opt::<Image>("PrivacyPreviewImg") {
                            let _ = img.SetSource(&src);
                            show_custom_img = true;
                        }
                    }
                }
            }
        }
        self.set_visible("PrivacyPreviewImg", show_custom_img)?;
        self.set_visible("PrivacyPreviewCaption", !show_custom_img)?;
        if !show_custom_img {
            self.label("PrivacyPreviewTitle", sess::PRIVACY_PRESET_CAPTIONS[idx])?;
        }
        Ok(())
    }

    pub(crate) fn on_privacy_confirm(&mut self) -> Result<()> {
        if self.session.as_ref().is_some_and(|s| s.watch_only) {
            let _ = self.set_visible("PrivacyPreviewOverlay", false);
            let _ = self.set_visible("PrivacyModalOverlay", false);
            return self.show_session_toast("观看模式下不可修改被控端防窥隐私设置");
        }
        let preset = sess::normalize_privacy_preset(&self.session_privacy_draft_preset).to_string();
        if preset == "custom" && self.load_saved_custom_privacy_image_bytes().is_none() {
            return self.show_session_toast("请先选择自定义屏保图片，或选择一个内置预设");
        }
        let _ = self.set_visible("PrivacyPreviewOverlay", false);
        self.privacy_image_op_seq = self.privacy_image_op_seq.wrapping_add(1);
        self.set_visible("PrivacyModalOverlay", false)?;
        self.apply_privacy_mode_and_send_opts("privacy", Some(preset), true, true)
    }
}
