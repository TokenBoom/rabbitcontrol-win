//! 单应用无缝窗口模式应用选择器模态弹窗渲染。

use windows::core::{Interface, Result};
use windows::UI::Xaml::Controls::Primitives::ButtonBase;
use windows::UI::Xaml::Controls::{Button, Control, StackPanel, TextBlock};
use windows::UI::Xaml::Markup::XamlReader;
use windows::UI::Xaml::{FrameworkElement, RoutedEventHandler, UIElement, Visibility};

use crate::app::{as_ui_element, panel_children, Action, App, Event};

const APP_ROW_XAML: &str = r##"
<Border xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
        xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
        Background="#1A2029" BorderBrush="#26303F" BorderThickness="1"
        CornerRadius="8" Padding="12,10">
  <Grid ColumnSpacing="10">
    <Grid.ColumnDefinitions>
      <ColumnDefinition Width="*"/>
      <ColumnDefinition Width="Auto"/>
      <ColumnDefinition Width="Auto"/>
    </Grid.ColumnDefinitions>
    <StackPanel Spacing="2" VerticalAlignment="Center">
      <TextBlock x:Name="AppRowName" FontSize="13" FontWeight="SemiBold" Foreground="#E7ECF4" TextTrimming="CharacterEllipsis"/>
      <TextBlock x:Name="AppRowSub" FontSize="11.5" Foreground="#8C99AD" TextTrimming="CharacterEllipsis"/>
    </StackPanel>
    <Button x:Name="AppRowOpenBtn" Grid.Column="1" Content="打开" Height="30" Padding="12,0"
            Background="#2B59FF" Foreground="#FFFFFF" CornerRadius="6"/>
    <Button x:Name="AppRowCloseBtn" Grid.Column="2" Content="关闭" Height="30" Padding="12,0"
            Background="#26303F" Foreground="#D6DFEC" CornerRadius="6"/>
  </Grid>
</Border>
"##;

impl App {
    /// 根据当前对端能力和连接态同步顶栏「应用窗口」按钮与选择器弹窗内容。
    pub(crate) fn sync_window_mode_ui(&self) -> Result<()> {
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
        self.window_mode.set_picker_open(open);
        let _ = self.set_visible("AppPickerModalOverlay", open);
        if open {
            self.render_app_picker()?;
        }
        Ok(())
    }

    /// 渲染应用选择器列表与能力摘要。
    pub(crate) fn render_app_picker(&self) -> Result<()> {
        let caps_text = self.window_mode.capabilities_summary();
        let _ = self.label("AppPickerCapsText", &caps_text);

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
                        tx.send(Event::Click(Action::AppPickerCloseApp(app_id.clone())));
                        Ok(())
                    }));
                }
            }
            children.Append(&as_ui_element(&row)?)?;
        }
        Ok(())
    }
}
