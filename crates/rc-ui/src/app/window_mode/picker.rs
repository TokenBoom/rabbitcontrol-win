//! 单应用无缝窗口模式应用选择器模态弹窗渲染。

use windows::core::{Interface, Result};
use windows::UI::Xaml::Controls::Primitives::{ButtonBase, Selector};
use windows::UI::Xaml::Controls::{Button, ComboBox, Control, StackPanel, TextBlock};
use windows::UI::Xaml::Markup::XamlReader;
use windows::UI::Xaml::{FrameworkElement, RoutedEventHandler, UIElement, Visibility};

use rc_client_core::display_ctrl::WindowDisplaySchemeMode;

use crate::app::{as_ui_element, panel_children, Action, App, Event};

const APP_ROW_XAML: &str = r##"
<Border xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
        xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        Background="#1A2029" BorderBrush="#26303F" BorderThickness="1"
        CornerRadius="8" Padding="12,10">
  <Grid ColumnSpacing="8">
    <Grid.ColumnDefinitions>
      <ColumnDefinition Width="*"/>
      <ColumnDefinition Width="Auto"/>
      <ColumnDefinition Width="Auto"/>
      <ColumnDefinition Width="Auto"/>
    </Grid.ColumnDefinitions>
    <StackPanel Spacing="2" VerticalAlignment="Center">
      <TextBlock x:Name="AppRowName" FontSize="13" FontWeight="SemiBold" Foreground="#E7ECF4" TextTrimming="CharacterEllipsis"/>
      <TextBlock x:Name="AppRowSub" FontSize="11.5" Foreground="#8C99AD" TextTrimming="CharacterEllipsis"/>
    </StackPanel>
    <Button x:Name="AppRowOpenBtn" Grid.Column="1" Content="打开" Height="30" Padding="10,0"
            Background="#2B59FF" Foreground="#FFFFFF" CornerRadius="6"/>
    <Button x:Name="AppRowCloseBtn" Grid.Column="2" Content="停止共享" Height="30" Padding="10,0"
            Background="#26303F" Foreground="#D6DFEC" CornerRadius="6"/>
    <Button x:Name="AppRowQuitBtn" Grid.Column="3" Content="退出应用" Height="30" Padding="10,0"
            Background="#3B1D24" Foreground="#FCA5A5" CornerRadius="6"/>
  </Grid>
</Border>
"##;

impl App {
    /// 根据当前对端能力和连接态同步顶栏「应用窗口」按钮与选择器弹窗内容。
    pub(crate) fn sync_window_mode_ui(&self) -> Result<()> {
        if self.session_host.is_none() {
            return Ok(());
        }
        let supported = self.window_mode.supports_window_mode()
            && matches!(
                self.session_view,
                crate::biz::session::SessionView::Negotiated { .. }
            );
        let _ = self.set_visible("SessionWindowModeBtn", supported);
        if self.window_mode.is_picker_open() {
            self.render_app_picker()?;
        }
        Ok(())
    }

    /// 打开或关闭应用选择器弹窗。
    pub(crate) fn set_app_picker_open(&mut self, open: bool) -> Result<()> {
        if open {
            self.release_pressed_input();
        }
        self.window_mode.set_picker_open(open);
        let _ = self.set_visible("AppPickerModalOverlay", open);
        if open {
            self.render_app_picker()?;
            let _ = self.sync_security_popover_ui();
            self.evaluate_desktop_auto_unlock();
        }
        Ok(())
    }

    /// 渲染应用选择器列表与能力摘要。
    pub(crate) fn render_app_picker(&self) -> Result<()> {
        let caps_text = self.window_mode.capabilities_summary();
        let _ = self.label("AppPickerCapsText", &caps_text);

        let watch_only = self.session.as_ref().is_some_and(|s| s.watch_only);
        let supports_vd = self.window_mode.supports_virtual_display();
        // 1× 非 HiDPI 且对端支持虚拟屏时前置 2× 清晰度引导横幅；对端明确不支持虚拟屏时隐藏横幅并禁用下拉切换
        let hidpi_banner = !watch_only
            && supports_vd
            && !self.window_mode.state.display_hidpi
            && self.window_mode.state.capabilities.supports_window_mode;
        self.set_visible("AppPickerHidpiBanner", hidpi_banner)?;
        // 显示方案下拉与当前会话方案对齐（程序化回填与用户操作的互斥由数值判等保证）
        if let Some(combo) = self.find_opt::<ComboBox>("AppPickerSchemeCombo") {
            if let Ok(ctrl) = combo.cast::<Control>() {
                let _ = ctrl.SetIsEnabled(!watch_only && supports_vd);
            }
            let selector: Selector = combo.cast()?;
            let idx = if !supports_vd {
                0
            } else {
                match self.window_mode.state.display_scheme {
                    WindowDisplaySchemeMode::VirtualDisplay => 1,
                    WindowDisplaySchemeMode::PhysicalScreen => 0,
                }
            };
            if selector.SelectedIndex().ok() != Some(idx) {
                selector.SetSelectedIndex(idx)?;
            }
        }
        // 一键救回主屏、单应用音频开关与在途拖放取消按钮同步
        let _ = self.set_visible("AppPickerRescueBtn", !watch_only && supports_vd);
        if let Some(toggle) =
            self.find_opt::<windows::UI::Xaml::Controls::ToggleSwitch>("AppPickerAudioToggle")
        {
            let audio_ok = !watch_only && self.window_mode.state.capabilities.supports_app_audio;
            if let Ok(ctrl) = toggle.cast::<Control>() {
                let _ = ctrl.SetIsEnabled(audio_ok);
            }
            if toggle.IsOn().ok() != Some(self.window_mode.state.app_audio_enabled) {
                let _ = toggle.SetIsOn(self.window_mode.state.app_audio_enabled);
            }
        }
        let _ = self.set_visible(
            "AppPickerCancelDropBtn",
            !watch_only && self.window_mode.has_active_drops(),
        );

        let Some(panel) = self.find_opt::<StackPanel>("AppPickerList") else {
            return Ok(());
        };
        let children = panel_children(&panel)?;
        children.Clear()?;

        let watch_only = self.session.as_ref().is_some_and(|s| s.watch_only);
        let apps = self.window_mode.filtered_apps();
        if apps.is_empty() {
            let empty = TextBlock::new()?;
            empty.SetText("暂无可共享应用（请点击刷新，或确认被控端已开启可见窗口）")?;
            empty.SetFontSize(12.0)?;
            children.Append(&as_ui_element(&empty)?)?;
            return Ok(());
        }

        let sender = self.sender();
        for app in apps {
            let row: FrameworkElement = XamlReader::Load(APP_ROW_XAML)?.cast()?;
            if let Ok(tb) = row
                .FindName("AppRowName")
                .and_then(|o| o.cast::<TextBlock>())
            {
                let _ = tb.SetText(app.name.as_str());
            }
            if let Ok(sub) = row
                .FindName("AppRowSub")
                .and_then(|o| o.cast::<TextBlock>())
            {
                let mut detail = if app.is_running {
                    format!("运行中 · {} 个窗口", app.window_count.max(1))
                } else {
                    "未运行".to_string()
                };
                if let Some(badge) = &app.badge_label {
                    detail.push_str(&format!(" · {badge}"));
                }
                let _ = sub.SetText(detail.as_str());
            }
            if let Ok(open_btn) = row
                .FindName("AppRowOpenBtn")
                .and_then(|o| o.cast::<Button>())
            {
                if let Ok(ctrl) = open_btn.cast::<Control>() {
                    let _ = ctrl.SetIsEnabled(!watch_only);
                }
                if let Ok(base) = open_btn.cast::<ButtonBase>() {
                    let app_id = app.app_id.clone();
                    let tx = sender.clone();
                    let _ = base.Click(RoutedEventHandler::new(move |_, _| {
                        tx.send(Event::Click(Action::AppPickerOpenApp(app_id.clone())));
                        Ok(())
                    }));
                }
            }
            if let Ok(close_btn) = row
                .FindName("AppRowCloseBtn")
                .and_then(|o| o.cast::<Button>())
            {
                let vis = if app.is_running {
                    Visibility::Visible
                } else {
                    Visibility::Collapsed
                };
                if let Ok(el) = close_btn.cast::<UIElement>() {
                    let _ = el.SetVisibility(vis);
                }
                if let Ok(ctrl) = close_btn.cast::<Control>() {
                    let _ = ctrl.SetIsEnabled(!watch_only);
                }
                if let Ok(base) = close_btn.cast::<ButtonBase>() {
                    let app_id = app.app_id.clone();
                    let tx = sender.clone();
                    let _ = base.Click(RoutedEventHandler::new(move |_, _| {
                        tx.send(Event::Click(Action::AppPickerCloseApp(
                            app_id.clone(),
                            false,
                        )));
                        Ok(())
                    }));
                }
            }
            if let Ok(quit_btn) = row
                .FindName("AppRowQuitBtn")
                .and_then(|o| o.cast::<Button>())
            {
                let vis = if app.is_running {
                    Visibility::Visible
                } else {
                    Visibility::Collapsed
                };
                if let Ok(el) = quit_btn.cast::<UIElement>() {
                    let _ = el.SetVisibility(vis);
                }
                if let Ok(ctrl) = quit_btn.cast::<Control>() {
                    let _ = ctrl.SetIsEnabled(!watch_only);
                }
                if let Ok(base) = quit_btn.cast::<ButtonBase>() {
                    let app_id = app.app_id.clone();
                    let tx = sender.clone();
                    let _ = base.Click(RoutedEventHandler::new(move |_, _| {
                        tx.send(Event::Click(Action::AppPickerCloseApp(
                            app_id.clone(),
                            true,
                        )));
                        Ok(())
                    }));
                }
            }
            children.Append(&as_ui_element(&row)?)?;
        }
        Ok(())
    }

    /// 选择器「显示方案」下拉变更：按设备持久化（core v0.2.66），并即时生效到本会话后续的窗口打开。
    ///
    /// 远端虚拟屏不可用时（`SessionUpdate::VirtualDisplayError`）仅当次会话回退物理屏，
    /// 不覆写这里持久化的按设备偏好（win#31）。
    pub(crate) fn on_app_picker_scheme_changed(&mut self) -> Result<()> {
        let Some(idx) = self.combo_index("AppPickerSchemeCombo") else {
            return Ok(());
        };
        let scheme = match idx {
            1 => WindowDisplaySchemeMode::VirtualDisplay,
            _ => WindowDisplaySchemeMode::PhysicalScreen,
        };
        let effective_current = if self.window_mode.supports_virtual_display() {
            self.window_mode.state.display_scheme
        } else {
            WindowDisplaySchemeMode::PhysicalScreen
        };
        if scheme == effective_current {
            // 程序化回填触发的事件（含不支持虚拟屏时强制回填 PhysicalScreen）：数值没变就不落盘也不误弹提示
            return Ok(());
        }
        if self.session.as_ref().is_some_and(|s| s.watch_only) {
            let _ = self.render_app_picker();
            return self.show_session_toast("观看模式下不可切换远端窗口显示方案");
        }
        if !self.window_mode.supports_virtual_display() {
            if let Some(combo) = self.find_opt::<ComboBox>("AppPickerSchemeCombo") {
                if let Ok(selector) = combo.cast::<Selector>() {
                    let _ = selector.SetSelectedIndex(0);
                }
            }
            return self.show_session_toast("对端未安装虚拟显示器驱动，已使用物理屏直采");
        }
        if let Some(active) = self.session.as_ref() {
            self.window_mode
                .send_display_scheme(&active.handle, scheme, false);
        } else {
            self.window_mode.set_display_scheme(scheme);
        }
        self.window_mode.state.has_explicit_device_scheme = true;
        let Some(device_key) = self.session.as_ref().map(|s| s.target_id.clone()) else {
            return Ok(());
        };
        let scheme_str = match scheme {
            WindowDisplaySchemeMode::VirtualDisplay => "virtual_display",
            WindowDisplaySchemeMode::PhysicalScreen => "physical_screen",
        };
        self.save_prefs_patch(|prefs| {
            prefs.set_window_display_scheme_for_device(&device_key, scheme_str);
            Ok(())
        })?;
        self.show_session_toast(match scheme {
            WindowDisplaySchemeMode::VirtualDisplay => {
                "已选择虚拟屏：之后打开的应用会迁到 2× 虚拟屏（画面更清晰）"
            }
            WindowDisplaySchemeMode::PhysicalScreen => {
                "已选择物理屏：之后打开的应用直接在物理屏采集"
            }
        })
    }
}
