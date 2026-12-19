//! 可复用 UI 构件（XAML 模板 + FindName 装配）。
//!
//! 模板字符串集中在本模块，`XamlReader::Load` 解析后按名字填充内容并
//! 返回根元素；调用方再以 `FindName` 取出内部控件接线。避免手写
//! `createElement` 链，也避免整页 XAML 的重复。

use windows::core::{Interface, Result, HSTRING};
use windows::UI::Text::FontWeights;
use windows::UI::Xaml::{
    Controls::Primitives::{ButtonBase, RangeBase},
    Controls::{MenuFlyoutItem, ProgressBar, TextBlock, ToolTipService},
    FrameworkElement,
    Input::PointerEventHandler,
    Markup::XamlReader,
    Media::Animation::Storyboard,
    Media::{Brush, SolidColorBrush},
    Shapes::Ellipse,
    UIElement, Visibility,
};

/// 列表行描边的平时色 / 悬停色，平时与设计令牌 `CardBorderBrush` 同一个值；悬停时描边亮一点、底色微蓝。
macro_rules! row_hover_storyboards {
    ($radius:literal) => {
        concat!(
            r###"
  <Border.Resources>
    <Storyboard x:Name="RowHoverIn">
      <DoubleAnimation Storyboard.TargetName="Hover" Storyboard.TargetProperty="Opacity" To="1" Duration="0:0:0.1">
        <DoubleAnimation.EasingFunction><ExponentialEase EasingMode="EaseOut" Exponent="4"/></DoubleAnimation.EasingFunction>
      </DoubleAnimation>
      <ColorAnimation Storyboard.TargetName="Stroke" Storyboard.TargetProperty="Color" To="#CFDDFF" Duration="0:0:0.1"/>
    </Storyboard>
    <Storyboard x:Name="RowHoverOut">
      <DoubleAnimation Storyboard.TargetName="Hover" Storyboard.TargetProperty="Opacity" To="0" Duration="0:0:0.18">
        <DoubleAnimation.EasingFunction><ExponentialEase EasingMode="EaseOut" Exponent="4"/></DoubleAnimation.EasingFunction>
      </DoubleAnimation>
      <ColorAnimation Storyboard.TargetName="Stroke" Storyboard.TargetProperty="Color" To="#E5E6EB" Duration="0:0:0.18"/>
    </Storyboard>
  </Border.Resources>
  <Border.BorderBrush><SolidColorBrush x:Name="Stroke" Color="#E5E6EB"/></Border.BorderBrush>
  <Grid>
    <Border x:Name="Hover" Background="#F5F8FF" CornerRadius=""###,
            $radius,
            r###"" Opacity="0" IsHitTestVisible="False"/>"###
        )
    };
}

/// 装配一个设备行，返回行根元素；内容由调用方 `FindName` 填充。
///
/// 悬停效果（整卡底色变浅蓝、描边变亮）由调用方决定是否接上——比如本机行
/// 是纯展示，不接悬停。
pub fn load_device_row() -> Result<FrameworkElement> {
    // 模板解析失败曾让整个列表静默变空（错误一路 `?` 上传没有任何痕迹），
    // 这里必须留一条日志。
    let row: FrameworkElement = XamlReader::Load(DEVICE_ROW_XAML_STR)
        .map_err(|e| {
            tracing::error!("[ui] 设备行模板解析失败：{e}");
            e
        })?
        .cast()?;
    Ok(row)
}

/// 装配一个最近/收藏行（悬停与设备行同一种手感）。
pub fn load_recent_row() -> Result<FrameworkElement> {
    let row: FrameworkElement = XamlReader::Load(RECENT_ROW_XAML_STR)
        .map_err(|e| {
            tracing::error!("[ui] 最近/收藏行模板解析失败：{e}");
            e
        })?
        .cast()?;
    bind_row_hover(&row)?;
    Ok(row)
}

/// 给列表行接上悬停动效：指针进入渐变、离开渐变。
pub(crate) fn bind_row_hover(row: &FrameworkElement) -> Result<()> {
    let pointer: UIElement = row.clone().cast()?;
    let entered = row.clone();
    pointer.PointerEntered(PointerEventHandler::new(move |_, _| {
        set_row_hover(&entered, true)
    }))?;
    let left = row.clone();
    pointer.PointerExited(PointerEventHandler::new(move |_, _| {
        set_row_hover(&left, false)
    }))?;
    Ok(())
}

/// 让一个列表行进入 / 离开悬停态（带过渡）。指针进出时由 [`load_device_row`] 接的事件调用；
/// 模板里没有悬停动效的行什么都不做。
pub fn set_row_hover(row: &FrameworkElement, hovered: bool) -> Result<()> {
    let storyboard = match row.FindName(if hovered { "RowHoverIn" } else { "RowHoverOut" }) {
        Ok(found) => found,
        Err(_) => return Ok(()),
    };
    let storyboard: Storyboard = storyboard.cast()?;
    storyboard.Begin()
}

/// 从已解析的行根元素中按名取菜单项。
pub fn find_menu_item(root: &FrameworkElement, name: &str) -> Result<MenuFlyoutItem> {
    root.FindName(name)?.cast()
}

/// 设备行模板。内部命名控件：
/// `RowName`/`RowCode`/`RowDot`/`RowState`/`RowOsIcon`/`RowLocal`/`RowDisabled`/`RowLan`/`RowControlled`/
/// `RowInfoBtn`/`RowConnect`/`RowEnter`/`RowMore`/`RowFilesItem`/`RowTerminalItem`/`RowPortmapItem`/
/// `RowInfoItem`/`RowFavItem`/`RowRenameItem`/`RowWolItem`/`RowDisconnectItem`/`RowUnbindItem`。
///
/// 结构：白底细描边的卡片，内容下面压着一层悬停底色（平时透明）；描边是行自己的一支画刷，
/// 悬停时它的颜色才能做动画（主题资源里的画刷是共享的，动不了）。
pub const DEVICE_ROW_XAML_STR: &str = concat!(
    r##"<Border
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    Background="{ThemeResource CardBackgroundBrush}" BorderThickness="1"
    CornerRadius="12">"##,
    row_hover_storyboards!(11),
    r##"
    <Grid ColumnSpacing="12" Padding="16,12">
    <Grid.ColumnDefinitions>
      <ColumnDefinition Width="Auto"/>
      <ColumnDefinition Width="*"/>
      <ColumnDefinition Width="Auto"/>
    </Grid.ColumnDefinitions>
    <Border Width="44" Height="44" CornerRadius="12" Background="{ThemeResource AccentSoftBrush}">
      <Viewbox x:Name="RowOsIcon" HorizontalAlignment="Center" VerticalAlignment="Center" Width="18" Height="18"><PathIcon Data="{StaticResource Geo.laptop}" Foreground="{ThemeResource AccentStrongBrush}"/></Viewbox>
    </Border>
    <StackPanel Grid.Column="1" Spacing="4" VerticalAlignment="Center">
      <StackPanel Orientation="Horizontal" Spacing="8">
        <TextBlock x:Name="RowName" FontSize="14" FontWeight="SemiBold" Foreground="{ThemeResource TextPrimaryBrush}" MaxWidth="220" TextTrimming="CharacterEllipsis"/>
        <Border x:Name="RowLocal" Background="{ThemeResource AccentSoftBrush}" CornerRadius="5" Padding="6,1" Visibility="Collapsed">
          <TextBlock Text="本机" FontSize="11" Foreground="{ThemeResource AccentStrongBrush}"/>
        </Border>
        <Border x:Name="RowDisabled" Background="#FFF4E5" CornerRadius="5" Padding="6,1" Visibility="Collapsed">
          <TextBlock Text="未开启远控" FontSize="11" Foreground="#B25E09"/>
        </Border>
        <Border x:Name="RowLan" Background="#E7F8F0" CornerRadius="5" Padding="6,1" Visibility="Collapsed">
          <TextBlock Text="局域网" FontSize="11" Foreground="{ThemeResource SuccessBrush}"/>
        </Border>
        <Border x:Name="RowControlled" Background="#DCE8FF" CornerRadius="5" Padding="6,1" Visibility="Collapsed">
          <TextBlock Text="被控中" FontSize="11" Foreground="{ThemeResource AccentStrongBrush}"/>
        </Border>
      </StackPanel>
      <StackPanel Orientation="Horizontal" Spacing="6">
        <Ellipse x:Name="RowDot" Width="7" Height="7" Fill="{ThemeResource OfflineBrush}" VerticalAlignment="Center"/>
        <TextBlock x:Name="RowCode" FontFamily="Consolas" FontSize="12" Foreground="{ThemeResource TextTertiaryBrush}" VerticalAlignment="Center"/>
        <TextBlock x:Name="RowState" FontSize="12" Foreground="{ThemeResource TextTertiaryBrush}" VerticalAlignment="Center"/>
      </StackPanel>
    </StackPanel>
    <StackPanel Grid.Column="2" Orientation="Horizontal" Spacing="4" VerticalAlignment="Center">
      <Button x:Name="RowInfoBtn" Style="{StaticResource LightGhostIconButton}" AutomationProperties.Name="查看设备信息" ToolTipService.ToolTip="设备信息" Visibility="Collapsed">
        <Viewbox HorizontalAlignment="Center" VerticalAlignment="Center" Width="14" Height="14"><PathIcon Data="{StaticResource Geo.info}"/></Viewbox>
      </Button>
      <Button x:Name="RowConnect" Content="连接" Style="{StaticResource AccentSoftButton}"/>
      <Button x:Name="RowMore" Style="{StaticResource LightGhostIconButton}" AutomationProperties.Name="更多操作" ToolTipService.ToolTip="更多">
        <Viewbox HorizontalAlignment="Center" VerticalAlignment="Center" Width="14" Height="14"><PathIcon Data="{StaticResource Geo.ellipsis}"/></Viewbox>
        <Button.Flyout>
          <MenuFlyout Placement="BottomEdgeAlignedRight" MenuFlyoutPresenterStyle="{StaticResource AppMenuPresenter}">
            <MenuFlyoutItem x:Name="RowFilesItem" Text="文件传输" Visibility="Collapsed">
              <MenuFlyoutItem.Icon><PathIcon Style="{StaticResource IcMenu.folder-symlink}"/></MenuFlyoutItem.Icon>
            </MenuFlyoutItem>
            <MenuFlyoutItem x:Name="RowTerminalItem" Text="远程终端" Visibility="Collapsed">
              <MenuFlyoutItem.Icon><PathIcon Style="{StaticResource IcMenu.square-terminal}"/></MenuFlyoutItem.Icon>
            </MenuFlyoutItem>
            <MenuFlyoutItem x:Name="RowPortmapItem" Text="端口映射" Visibility="Collapsed">
              <MenuFlyoutItem.Icon><PathIcon Style="{StaticResource IcMenu.unplug}"/></MenuFlyoutItem.Icon>
            </MenuFlyoutItem>
            <MenuFlyoutItem x:Name="RowInfoItem" Text="设备信息">
              <MenuFlyoutItem.Icon><PathIcon Style="{StaticResource IcMenu.info}"/></MenuFlyoutItem.Icon>
            </MenuFlyoutItem>
            <MenuFlyoutItem x:Name="RowFavItem" Text="收藏">
              <MenuFlyoutItem.Icon><PathIcon Style="{StaticResource IcMenu.bookmark}"/></MenuFlyoutItem.Icon>
            </MenuFlyoutItem>
            <MenuFlyoutItem x:Name="RowRenameItem" Text="重命名">
              <MenuFlyoutItem.Icon><PathIcon Style="{StaticResource IcMenu.pencil}"/></MenuFlyoutItem.Icon>
            </MenuFlyoutItem>
            <MenuFlyoutItem x:Name="RowWolItem" Text="远程唤醒 (WOL)" Visibility="Collapsed">
              <MenuFlyoutItem.Icon><PathIcon Style="{StaticResource IcMenu.power}"/></MenuFlyoutItem.Icon>
            </MenuFlyoutItem>
            <MenuFlyoutItem x:Name="RowDisconnectItem" Text="断开远程连接" Visibility="Collapsed">
              <MenuFlyoutItem.Icon><PathIcon Style="{StaticResource IcMenu.unlink}"/></MenuFlyoutItem.Icon>
            </MenuFlyoutItem>
            <MenuFlyoutSeparator/>
            <MenuFlyoutItem x:Name="RowUnbindItem" Text="解除绑定">
              <MenuFlyoutItem.Icon><PathIcon Style="{StaticResource IcMenu.unlink}"/></MenuFlyoutItem.Icon>
            </MenuFlyoutItem>
          </MenuFlyout>
        </Button.Flyout>
      </Button>
      <Button x:Name="RowEnter" Style="{StaticResource LightGhostIconButton}" AutomationProperties.Name="进入设备控制页" ToolTipService.ToolTip="进入控制页" Visibility="Collapsed">
        <Viewbox HorizontalAlignment="Center" VerticalAlignment="Center" Width="13" Height="13"><PathIcon Data="{StaticResource Geo.chevron-right}"/></Viewbox>
      </Button>
    </StackPanel>
    </Grid>
  </Grid>
</Border>"##
);

/// 最近/收藏连接行模板（比设备行紧凑一档，放在卡片里面）。内部命名控件：
/// `RowName`/`RowCode`/`RowWhen`/`RowConnect`/`RowDelete`。
pub const RECENT_ROW_XAML_STR: &str = concat!(
    r##"<Border
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    Background="{ThemeResource CardBackgroundBrush}" BorderThickness="1"
    CornerRadius="10">"##,
    row_hover_storyboards!(9),
    r##"
    <Grid ColumnSpacing="12" Padding="14,10">
    <Grid.ColumnDefinitions>
      <ColumnDefinition Width="Auto"/>
      <ColumnDefinition Width="*"/>
      <ColumnDefinition Width="Auto"/>
    </Grid.ColumnDefinitions>
    <Border Width="32" Height="32" CornerRadius="9" Background="{ThemeResource AccentSoftBrush}">
      <Viewbox HorizontalAlignment="Center" VerticalAlignment="Center" Width="14" Height="14"><PathIcon Data="{StaticResource Geo.monitor}" Foreground="{ThemeResource AccentStrongBrush}"/></Viewbox>
    </Border>
    <StackPanel Grid.Column="1" Spacing="2" VerticalAlignment="Center">
      <!-- 名字与下面的设备码必须同一条左对齐轴（对齐 UU）：显式声明，别依赖默认值；
           360 的 MaxWidth 在这台 Insider 上渲染出过「名字右移一截」的怪布局，去掉它
           让名字随列宽走，超长仍然由 TextTrimming 截断。 -->
      <TextBlock x:Name="RowName" FontSize="13" FontWeight="SemiBold" Foreground="{ThemeResource TextPrimaryBrush}" HorizontalAlignment="Left" TextAlignment="Left" TextTrimming="CharacterEllipsis"/>
      <StackPanel Orientation="Horizontal" Spacing="10">
        <TextBlock x:Name="RowCode" FontFamily="Consolas" FontSize="12" Foreground="{ThemeResource TextTertiaryBrush}"/>
        <TextBlock x:Name="RowWhen" FontSize="12" Foreground="{ThemeResource TextTertiaryBrush}"/>
      </StackPanel>
    </StackPanel>
    <StackPanel Grid.Column="2" Orientation="Horizontal" Spacing="4" VerticalAlignment="Center">
      <Button x:Name="RowConnect" Content="连接" Style="{StaticResource AccentSoftButton}"/>
      <Button x:Name="RowDelete" Style="{StaticResource LightGhostIconButton}" AutomationProperties.Name="删除记录" ToolTipService.ToolTip="删除记录">
        <Viewbox HorizontalAlignment="Center" VerticalAlignment="Center" Width="14" Height="14"><PathIcon Data="{StaticResource Geo.trash-2}"/></Viewbox>
      </Button>
    </StackPanel>
    </Grid>
  </Grid>
</Border>"##
);

/// 设置设备行的在线态呈现。
pub fn set_device_online(
    root: &FrameworkElement,
    online: bool,
    lan: bool,
    is_local: bool,
) -> Result<()> {
    let dot: Ellipse = root.FindName("RowDot")?.cast()?;
    let color = if online {
        windows::UI::Color {
            A: 255,
            R: 0x22,
            G: 0xB5,
            B: 0x73,
        }
    } else {
        windows::UI::Color {
            A: 255,
            R: 0xB9,
            G: 0xC4,
            B: 0xD4,
        }
    };
    let brush = windows::UI::Xaml::Media::SolidColorBrush::new()?;
    brush.SetColor(color)?;
    let shape: windows::UI::Xaml::Shapes::Shape = dot.cast()?;
    shape.SetFill(&brush)?;
    let state: TextBlock = root.FindName("RowState")?.cast()?;
    state.SetText(windows::core::HSTRING::from(if online {
        "在线"
    } else {
        "离线"
    }))?;
    let local: windows::UI::Xaml::Controls::Border = root.FindName("RowLocal")?.cast()?;
    let local: UIElement = local.cast()?;
    local.SetVisibility(if is_local {
        Visibility::Visible
    } else {
        Visibility::Collapsed
    })?;
    let lan_badge: windows::UI::Xaml::Controls::Border = root.FindName("RowLan")?.cast()?;
    let lan_badge: UIElement = lan_badge.cast()?;
    lan_badge.SetVisibility(if lan {
        Visibility::Visible
    } else {
        Visibility::Collapsed
    })?;
    Ok(())
}

// ===== 会话窗口（深色）的列表行 =====

/// 文件传输行模板。内部命名控件：
/// `RowBadge`/`RowIcon`/`RowName`/`RowBar`/`RowStatus`/`RowCancel`。
const TRANSFER_ROW_XAML: &str = r##"<Border
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    Background="{ThemeResource DarkCardBrush}"
    BorderBrush="{ThemeResource DarkStrokeBrush}" BorderThickness="1"
    CornerRadius="8" Padding="12,9">
  <Grid ColumnSpacing="12">
    <Grid.ColumnDefinitions>
      <ColumnDefinition Width="Auto"/>
      <ColumnDefinition Width="*"/>
      <ColumnDefinition Width="Auto"/>
    </Grid.ColumnDefinitions>
    <Border x:Name="RowBadge" Width="30" Height="30" CornerRadius="8" Background="{ThemeResource DarkAccentTintBrush}" VerticalAlignment="Center">
      <Viewbox x:Name="RowIcon" HorizontalAlignment="Center" VerticalAlignment="Center" Width="14" Height="14"><PathIcon Data="{StaticResource Geo.file}" Foreground="{ThemeResource DarkAccentBrush}"/></Viewbox>
    </Border>
    <StackPanel Grid.Column="1" Spacing="4" VerticalAlignment="Center">
      <TextBlock x:Name="RowName" FontSize="13" Foreground="{ThemeResource DarkTextBrush}" TextTrimming="CharacterEllipsis"/>
      <ProgressBar x:Name="RowBar" Height="3" Minimum="0" Maximum="100" Visibility="Collapsed"
                   Style="{StaticResource DarkTransferBar}"/>
      <TextBlock x:Name="RowStatus" FontSize="12" Foreground="{ThemeResource DarkText3Brush}" TextTrimming="CharacterEllipsis"/>
    </StackPanel>
    <Button x:Name="RowCancel" Grid.Column="2" Style="{StaticResource GhostSmallButton}" Visibility="Collapsed" VerticalAlignment="Center"
            AutomationProperties.Name="取消传输" ToolTipService.ToolTip="取消传输">
      <Viewbox HorizontalAlignment="Center" VerticalAlignment="Center" Width="14" Height="14"><PathIcon Data="{StaticResource Geo.x}"/></Viewbox>
    </Button>
  </Grid>
</Border>"##;

/// 端口映射行模板。内部命名控件：
/// `RowIcon`/`RowName`/`RowState`/`RowStateBadge`/`RowStatus`/`RowToggle`/`RowToggleIcon`/`RowDelete`。
const PORTMAP_ROW_XAML: &str = r##"<Border
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    Background="{ThemeResource DarkCardBrush}"
    BorderBrush="{ThemeResource DarkStrokeBrush}" BorderThickness="1"
    CornerRadius="8" Padding="12,9">
  <Grid ColumnSpacing="12">
    <Grid.ColumnDefinitions>
      <ColumnDefinition Width="Auto"/>
      <ColumnDefinition Width="*"/>
      <ColumnDefinition Width="Auto"/>
    </Grid.ColumnDefinitions>
    <Border Width="30" Height="30" CornerRadius="8" Background="{ThemeResource DarkRaisedBrush}" VerticalAlignment="Center">
      <Viewbox x:Name="RowIcon" HorizontalAlignment="Center" VerticalAlignment="Center" Width="14" Height="14"><PathIcon Data="{StaticResource Geo.file}" Foreground="{ThemeResource DarkText2Brush}"/></Viewbox>
    </Border>
    <StackPanel Grid.Column="1" Spacing="3" VerticalAlignment="Center">
      <TextBlock x:Name="RowName" FontSize="13" Foreground="{ThemeResource DarkTextBrush}" TextTrimming="CharacterEllipsis"/>
      <StackPanel Orientation="Horizontal" Spacing="8">
        <Border x:Name="RowStateBadge" CornerRadius="4" Padding="6,1" Background="#223FB950" VerticalAlignment="Center">
          <TextBlock x:Name="RowState" FontSize="11" Foreground="{ThemeResource DarkOnlineBrush}"/>
        </Border>
        <TextBlock x:Name="RowStatus" FontSize="12" Foreground="{ThemeResource DarkText3Brush}" TextTrimming="CharacterEllipsis" MaxWidth="300"/>
      </StackPanel>
    </StackPanel>
    <StackPanel Grid.Column="2" Orientation="Horizontal" Spacing="2" VerticalAlignment="Center">
      <Button x:Name="RowToggle" Style="{StaticResource GhostSmallButton}" AutomationProperties.Name="暂停或启用">
        <Viewbox x:Name="RowToggleIcon" HorizontalAlignment="Center" VerticalAlignment="Center" Width="14" Height="14"><PathIcon Data="{StaticResource Geo.pause}"/></Viewbox>
      </Button>
      <Button x:Name="RowDelete" Style="{StaticResource GhostSmallButton}" AutomationProperties.Name="删除映射" ToolTipService.ToolTip="删除">
        <Viewbox HorizontalAlignment="Center" VerticalAlignment="Center" Width="14" Height="14"><PathIcon Data="{StaticResource Geo.trash-2}"/></Viewbox>
      </Button>
    </StackPanel>
  </Grid>
</Border>"##;

/// 空列表的引导：一行标题 + 一行说明。内部命名控件：`RowTitle`/`RowCaption`。
const EMPTY_HINT_XAML: &str = r##"<StackPanel
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    HorizontalAlignment="Center" Margin="0,28,0,0" Spacing="4">
  <TextBlock x:Name="RowTitle" FontSize="13" Foreground="{ThemeResource DarkText2Brush}" HorizontalAlignment="Center"/>
  <TextBlock x:Name="RowCaption" FontSize="12" Foreground="{ThemeResource DarkText3Brush}" HorizontalAlignment="Center" TextAlignment="Center" TextWrapping="Wrap" MaxWidth="280"/>
</StackPanel>"##;

/// 传输行的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferRowState {
    /// 传输中（显示进度条，可以取消）。
    Active,
    /// 已完成。
    Done,
    /// 失败（徽章与说明变红）。
    Failed,
    /// 已取消。
    Cancelled,
}

/// 装配一条文件传输：返回行根元素，以及取消按钮（只在传输中才有）。
pub fn transfer_row(
    upload: bool,
    name: &str,
    status: &str,
    percent: f64,
    state: TransferRowState,
) -> Result<(FrameworkElement, Option<ButtonBase>)> {
    let root: FrameworkElement = XamlReader::Load(TRANSFER_ROW_XAML)?.cast()?;
    crate::ui::icon::set_icon(
        &root,
        "RowIcon",
        if upload { "arrow-up" } else { "arrow-down" },
    )?;
    fill_transfer_row(&root, name, status, percent, state)?;
    let cancel = if state == TransferRowState::Active {
        Some(named::<ButtonBase>(&root, "RowCancel")?)
    } else {
        None
    };
    Ok((root, cancel))
}

/// 就地更新一条传输行：文件名（含 `AutoRename` 改名后的最终名）、状态与进度。
///
/// 增量渲染专用——同名任务的高频进度更新不重建行元素，取消按钮的事件接线保持有效。
/// 行元素必须仍是首次装配时的那棵树（摘除过名字会注销，见根 AGENTS.md 的 namescope 规则）。
pub fn fill_transfer_row(
    root: &FrameworkElement,
    name: &str,
    status: &str,
    percent: f64,
    state: TransferRowState,
) -> Result<()> {
    named::<TextBlock>(root, "RowName")?.SetText(HSTRING::from(name))?;
    let status_text: TextBlock = named(root, "RowStatus")?;
    status_text.SetText(HSTRING::from(status))?;
    // 状态是单调的（Active → 终态）：只按当前态上色，与首次装配路径保持一致
    match state {
        TransferRowState::Failed => {
            paint_background(root, "RowBadge", "#2EFF5D5D")?;
            paint_foreground(root, "RowIcon", "#FF6B6B")?;
            status_text.SetForeground(&solid_brush("#FF6B6B")?)?;
        }
        TransferRowState::Done => status_text.SetForeground(&solid_brush("#3FB950")?)?,
        TransferRowState::Active | TransferRowState::Cancelled => {}
    }
    let bar: ProgressBar = named(root, "RowBar")?;
    bar.cast::<RangeBase>()?.SetValue(percent)?;
    show(root, "RowBar", state == TransferRowState::Active)?;
    show(root, "RowCancel", state == TransferRowState::Active)?;
    Ok(())
}

/// 端口映射规则的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortRowState {
    /// 运行中。
    Running,
    /// 出错（状态标变红）。
    Failed,
    /// 已暂停。
    Paused,
}

/// 装配一条端口映射规则：返回行根元素、暂停 / 启用按钮、删除按钮。
pub fn portmap_row(
    name: &str,
    detail: &str,
    state: PortRowState,
) -> Result<(FrameworkElement, ButtonBase, ButtonBase)> {
    let root: FrameworkElement = XamlReader::Load(PORTMAP_ROW_XAML)?.cast()?;
    named::<TextBlock>(&root, "RowName")?.SetText(HSTRING::from(name))?;
    named::<TextBlock>(&root, "RowStatus")?.SetText(HSTRING::from(detail))?;
    let (label, color, background) = match state {
        PortRowState::Running => ("运行中", "#3FB950", "#223FB950"),
        PortRowState::Failed => ("错误", "#FF6B6B", "#2EFF5D5D"),
        PortRowState::Paused => ("已暂停", "#A3AFC2", "#16FFFFFF"),
    };
    let state_text: TextBlock = named(&root, "RowState")?;
    state_text.SetText(HSTRING::from(label))?;
    state_text.SetForeground(&solid_brush(color)?)?;
    paint_background(&root, "RowStateBadge", background)?;
    // 暂停 / 启用是同一个按钮：图标和提示随状态换
    let paused = state == PortRowState::Paused;
    crate::ui::icon::set_icon(
        &root,
        "RowToggleIcon",
        if paused { "play" } else { "pause" },
    )?;
    let toggle: ButtonBase = named(&root, "RowToggle")?;
    ToolTipService::SetToolTip(
        &toggle.clone().cast::<UIElement>()?,
        windows::Foundation::PropertyValue::CreateString(HSTRING::from(if paused {
            "启用"
        } else {
            "暂停"
        }))?,
    )?;
    let delete: ButtonBase = named(&root, "RowDelete")?;
    Ok((root, toggle, delete))
}

/// 空列表的引导。
pub fn empty_hint(title: &str, caption: &str) -> Result<FrameworkElement> {
    let root: FrameworkElement = XamlReader::Load(EMPTY_HINT_XAML)?.cast()?;
    named::<TextBlock>(&root, "RowTitle")?.SetText(HSTRING::from(title))?;
    named::<TextBlock>(&root, "RowCaption")?.SetText(HSTRING::from(caption))?;
    Ok(root)
}

/// 远端目录浏览单行模板（左：进入/下载点击区；右：重命名、删除按钮）。
pub const REMOTE_FILE_ROW_XAML: &str = r##"<Border
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    Background="#181F29" BorderBrush="#263040" BorderThickness="1" CornerRadius="7" Padding="4,3">
  <Grid ColumnSpacing="2">
    <Grid.ColumnDefinitions>
      <ColumnDefinition Width="*"/>
      <ColumnDefinition Width="Auto"/>
      <ColumnDefinition Width="Auto"/>
    </Grid.ColumnDefinitions>
    <Button x:Name="RowOpenBtn" Style="{StaticResource DarkTextGhostButton}" HorizontalAlignment="Stretch" HorizontalContentAlignment="Left" Padding="6,4" Background="Transparent">
      <Grid ColumnSpacing="8">
        <Grid.ColumnDefinitions>
          <ColumnDefinition Width="Auto"/>
          <ColumnDefinition Width="*"/>
        </Grid.ColumnDefinitions>
        <Viewbox x:Name="RowEntryIcon" Width="14" Height="14" VerticalAlignment="Center"><PathIcon Data="{StaticResource Geo.file}" Foreground="#9FB0C8"/></Viewbox>
        <StackPanel Grid.Column="1" Spacing="1">
          <TextBlock x:Name="RowEntryName" Text="" FontSize="12.5" Foreground="#E7ECF4" TextTrimming="CharacterEllipsis"/>
          <TextBlock x:Name="RowEntrySub" Text="" FontSize="10.5" Foreground="#8D9AB0" TextTrimming="CharacterEllipsis"/>
        </StackPanel>
      </Grid>
    </Button>
    <Button x:Name="RowRenameBtn" Grid.Column="1" Style="{StaticResource GhostSmallButton}" Width="26" Height="26" ToolTipService.ToolTip="重命名">
      <Viewbox HorizontalAlignment="Center" VerticalAlignment="Center" Width="12" Height="12"><PathIcon Data="{StaticResource Geo.pencil}" Foreground="#A3AFC2"/></Viewbox>
    </Button>
    <Button x:Name="RowDeleteBtn" Grid.Column="2" Style="{StaticResource GhostSmallButton}" Width="26" Height="26" ToolTipService.ToolTip="删除">
      <Viewbox HorizontalAlignment="Center" VerticalAlignment="Center" Width="12" Height="12"><PathIcon Data="{StaticResource Geo.trash}" Foreground="#E87A7A"/></Viewbox>
    </Button>
  </Grid>
</Border>"##;

/// 构建一条远端目录浏览行，返回 `(根元素, 进入/下载按钮, 重命名按钮, 删除按钮)`。
pub fn remote_file_row(
    is_dir: bool,
    name: &str,
    subtitle: &str,
    can_operate: bool,
) -> Result<(FrameworkElement, ButtonBase, ButtonBase, ButtonBase)> {
    let root: FrameworkElement = XamlReader::Load(REMOTE_FILE_ROW_XAML)?.cast()?;
    crate::ui::icon::set_icon(
        &root,
        "RowEntryIcon",
        if is_dir { "folder" } else { "file" },
    )?;
    paint_foreground(
        &root,
        "RowEntryIcon",
        if is_dir { "#5EA0FF" } else { "#9FB0C8" },
    )?;
    named::<TextBlock>(&root, "RowEntryName")?.SetText(HSTRING::from(name))?;
    named::<TextBlock>(&root, "RowEntrySub")?.SetText(HSTRING::from(subtitle))?;
    let open_btn: ButtonBase = named(&root, "RowOpenBtn")?;
    ToolTipService::SetToolTip(
        &open_btn.clone().cast::<UIElement>()?,
        windows::Foundation::PropertyValue::CreateString(HSTRING::from(if is_dir {
            "进入目录"
        } else {
            "点击下载此文件"
        }))?,
    )?;
    let rename_btn: ButtonBase = named(&root, "RowRenameBtn")?;
    let delete_btn: ButtonBase = named(&root, "RowDeleteBtn")?;
    for btn in [&open_btn, &rename_btn, &delete_btn] {
        btn.clone()
            .cast::<windows::UI::Xaml::Controls::Control>()?
            .SetIsEnabled(can_operate)?;
    }
    Ok((root, open_btn, rename_btn, delete_btn))
}

/// 侧栏我的设备行模板：状态圆点 + 24×24 图标方块 + 自适应设备名 + 被控数徽标（对齐 macOS）。
pub const SIDEBAR_DEVICE_ROW_XAML: &str = r##"<ToggleButton
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    x:Name="RowToggle" Style="{StaticResource NavItem}">
  <Grid ColumnSpacing="8">
    <Grid.ColumnDefinitions>
      <ColumnDefinition Width="6"/>
      <ColumnDefinition Width="Auto"/>
      <ColumnDefinition Width="*"/>
      <ColumnDefinition Width="Auto"/>
    </Grid.ColumnDefinitions>
    <Ellipse x:Name="RowDot" Grid.Column="0" Width="6" Height="6" Fill="#C2CBD9" VerticalAlignment="Center" HorizontalAlignment="Center"/>
    <Border x:Name="RowIconBox" Grid.Column="1" Width="30" Height="30" CornerRadius="7" Background="#FFFFFF" BorderBrush="#E5E7EB" BorderThickness="1" VerticalAlignment="Center">
      <Viewbox x:Name="RowOsIcon" HorizontalAlignment="Center" VerticalAlignment="Center" Width="15" Height="15"><PathIcon Data="{StaticResource Geo.laptop}" Foreground="#6E7685"/></Viewbox>
    </Border>
    <TextBlock x:Name="RowName" Grid.Column="2" Text="" FontSize="15" Foreground="#1D2129" VerticalAlignment="Center" TextTrimming="CharacterEllipsis"/>
    <Border x:Name="RowCtrlBadge" Grid.Column="3" Background="#E6EFFE" BorderBrush="#BFD4FF" BorderThickness="1" CornerRadius="9" Padding="6,1" Visibility="Collapsed" VerticalAlignment="Center">
      <StackPanel Orientation="Horizontal" Spacing="3">
        <Viewbox VerticalAlignment="Center" HorizontalAlignment="Center" Width="10" Height="10"><PathIcon Data="{StaticResource Geo.monitor}" Foreground="#3370FF"/></Viewbox>
        <TextBlock x:Name="RowCtrlCount" Text="1" FontSize="10.5" FontWeight="SemiBold" Foreground="#3370FF" VerticalAlignment="Center"/>
      </StackPanel>
    </Border>
  </Grid>
</ToggleButton>"##;

/// 创建侧栏「我的设备」动态行，返回根元素与可点选按钮。
pub fn sidebar_device_row(
    name: &str,
    tooltip_text: &str,
    os_icon: &str,
    online: bool,
    controller_count: usize,
    selected: bool,
) -> Result<(
    FrameworkElement,
    windows::UI::Xaml::Controls::Primitives::ToggleButton,
)> {
    let root: FrameworkElement = XamlReader::Load(SIDEBAR_DEVICE_ROW_XAML)?.cast()?;
    let toggle: windows::UI::Xaml::Controls::Primitives::ToggleButton = root.clone().cast()?;
    let checked_ref: windows::Foundation::IReference<bool> =
        windows::Foundation::PropertyValue::CreateBoolean(selected)?.cast()?;
    toggle.SetIsChecked(&checked_ref)?;
    let name_block: TextBlock = named(&root, "RowName")?;
    name_block.SetText(HSTRING::from(name))?;
    name_block.SetForeground(&solid_brush(if selected { "#3370FF" } else { "#1D2129" })?)?;
    name_block.SetFontWeight(if selected {
        FontWeights::SemiBold()?
    } else {
        FontWeights::Normal()?
    })?;
    crate::ui::icon::set_icon(&root, "RowOsIcon", os_icon)?;
    let dot_hex = if online { "#23C343" } else { "#C2CBD9" };
    named::<Ellipse>(&root, "RowDot")?
        .cast::<windows::UI::Xaml::Shapes::Shape>()?
        .SetFill(&solid_brush(dot_hex)?)?;
    paint_background(
        &root,
        "RowIconBox",
        if selected { "#3370FF" } else { "#FFFFFF" },
    )?;
    named::<windows::UI::Xaml::Controls::Border>(&root, "RowIconBox")?.SetBorderBrush(
        &solid_brush(if selected { "#00000000" } else { "#E5E7EB" })?,
    )?;
    paint_foreground(
        &root,
        "RowOsIcon",
        if selected { "#FFFFFF" } else { "#6E7685" },
    )?;
    if controller_count > 0 {
        show(&root, "RowCtrlBadge", true)?;
        named::<TextBlock>(&root, "RowCtrlCount")?
            .SetText(HSTRING::from(controller_count.to_string()))?;
    }
    ToolTipService::SetToolTip(
        &root.clone().cast::<UIElement>()?,
        windows::Foundation::PropertyValue::CreateString(HSTRING::from(tooltip_text))?,
    )?;
    Ok((root, toggle))
}

/// 被控详情抽屉中的单个控制端卡片模板。
pub const CONTROLLER_CARD_XAML: &str = r##"<Border
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    Background="#2BFFFFFF" BorderBrush="#44FFFFFF" BorderThickness="1"
    CornerRadius="8" Padding="12,8">
  <Grid ColumnSpacing="10">
    <Grid.ColumnDefinitions>
      <ColumnDefinition Width="Auto"/>
      <ColumnDefinition Width="*"/>
      <ColumnDefinition Width="Auto"/>
    </Grid.ColumnDefinitions>
    <Border Width="28" Height="28" CornerRadius="7" Background="#28FFFFFF" VerticalAlignment="Center">
      <Viewbox x:Name="CardOsIcon" HorizontalAlignment="Center" VerticalAlignment="Center" Width="14" Height="14"><PathIcon Data="{StaticResource Geo.laptop}" Foreground="White"/></Viewbox>
    </Border>
    <StackPanel Grid.Column="1" Spacing="2" VerticalAlignment="Center">
      <TextBlock x:Name="CardName" Text="" FontSize="13" FontWeight="SemiBold" Foreground="White" TextTrimming="CharacterEllipsis"/>
      <TextBlock x:Name="CardMeta" Text="" FontSize="12" Foreground="#DCE7FF" FontFamily="Consolas"/>
    </StackPanel>
    <Button x:Name="CardDisconnect" Grid.Column="2" Content="断开远控" Height="28" Padding="12,0" FontSize="12"
            Style="{StaticResource SecondaryButton}" Background="#33FFFFFF" BorderBrush="#55FFFFFF" Foreground="White" VerticalAlignment="Center"/>
  </Grid>
</Border>"##;

/// 创建被控详情抽屉内的分组容器（含分组标题与卡片列表）。
pub fn controller_group(
    title: &str,
) -> Result<(FrameworkElement, windows::UI::Xaml::Controls::StackPanel)> {
    let xaml = r##"<StackPanel xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation" xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml" Spacing="6">
  <TextBlock x:Name="GroupTitle" Text="" FontSize="12" FontWeight="SemiBold" Foreground="#DCE7FF"/>
  <StackPanel x:Name="GroupItems" Spacing="6"/>
</StackPanel>"##;
    let root: FrameworkElement = XamlReader::Load(xaml)?.cast()?;
    named::<TextBlock>(&root, "GroupTitle")?.SetText(HSTRING::from(title))?;
    let items: windows::UI::Xaml::Controls::StackPanel = named(&root, "GroupItems")?;
    Ok((root, items))
}

/// 创建被控详情抽屉中的单条控制端卡片，返回卡片根元素、时长文本控件与断开按钮。
pub fn controller_card(
    os_icon: &str,
    name: &str,
    meta: &str,
    busy: bool,
) -> Result<(FrameworkElement, TextBlock, ButtonBase)> {
    let root: FrameworkElement = XamlReader::Load(CONTROLLER_CARD_XAML)?.cast()?;
    crate::ui::icon::set_icon(&root, "CardOsIcon", os_icon)?;
    named::<TextBlock>(&root, "CardName")?.SetText(HSTRING::from(name))?;
    let meta_block: TextBlock = named(&root, "CardMeta")?;
    meta_block.SetText(HSTRING::from(meta))?;
    let disconnect: ButtonBase = named(&root, "CardDisconnect")?;
    let ctrl: windows::UI::Xaml::Controls::Control = disconnect.clone().cast()?;
    ctrl.SetIsEnabled(!busy)?;
    if busy {
        disconnect
            .clone()
            .cast::<windows::UI::Xaml::Controls::ContentControl>()?
            .SetContent(&windows::Foundation::PropertyValue::CreateString(
                HSTRING::from("断开中…"),
            )?)?;
    }
    Ok((root, meta_block, disconnect))
}

/// P1 单设备详情页被控端横幅的控制者行模板（浅色主题 + 角色徽标 + 单个断开按钮）。
pub const P1_CONTROLLER_ROW_XAML: &str = r##"<Border
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    Background="#F8FAFC" BorderBrush="#E2E8F0" BorderThickness="1"
    CornerRadius="8" Padding="12,8">
  <Grid ColumnSpacing="10">
    <Grid.ColumnDefinitions>
      <ColumnDefinition Width="Auto"/>
      <ColumnDefinition Width="*"/>
      <ColumnDefinition Width="Auto"/>
    </Grid.ColumnDefinitions>
    <Viewbox x:Name="RowOsIcon" VerticalAlignment="Center" HorizontalAlignment="Center" Width="14" Height="14"><PathIcon Data="{StaticResource Geo.laptop}" Foreground="#475569"/></Viewbox>
    <StackPanel Grid.Column="1" Orientation="Horizontal" Spacing="8" VerticalAlignment="Center">
      <TextBlock x:Name="RowName" Text="" FontSize="13" FontWeight="SemiBold" Foreground="#0F172A" TextTrimming="CharacterEllipsis" MaxWidth="200"/>
      <Border x:Name="RowRolePill" Background="#EDF2FF" CornerRadius="5" Padding="6,1" VerticalAlignment="Center">
        <TextBlock x:Name="RowRoleText" Text="本账号" FontSize="11" Foreground="#2A5BE6"/>
      </Border>
      <TextBlock x:Name="RowModeText" Text="" FontSize="12" Foreground="#64748B" VerticalAlignment="Center"/>
    </StackPanel>
    <Button x:Name="RowDisconnectBtn" Grid.Column="2" Content="断开" Style="{StaticResource SecondaryButton}" Height="28" Padding="10,0" FontSize="12" VerticalAlignment="Center"/>
  </Grid>
</Border>"##;

/// 构建 P1 被控详情折叠面板内的控制端条目。
pub fn p1_controller_row(
    os_icon: &str,
    name: &str,
    is_owner: bool,
    mode_label: &str,
    busy: bool,
) -> Result<(FrameworkElement, ButtonBase)> {
    let root: FrameworkElement = XamlReader::Load(P1_CONTROLLER_ROW_XAML)?.cast()?;
    crate::ui::icon::set_icon(&root, "RowOsIcon", os_icon)?;
    named::<TextBlock>(&root, "RowName")?.SetText(HSTRING::from(name))?;
    let role_text: TextBlock = named(&root, "RowRoleText")?;
    if is_owner {
        role_text.SetText(HSTRING::from("本账号"))?;
        role_text.SetForeground(&solid_brush("#2A5BE6")?)?;
        paint_background(&root, "RowRolePill", "#EDF2FF")?;
    } else {
        role_text.SetText(HSTRING::from("访客"))?;
        role_text.SetForeground(&solid_brush("#B25E09")?)?;
        paint_background(&root, "RowRolePill", "#FFF4E5")?;
    }
    named::<TextBlock>(&root, "RowModeText")?.SetText(HSTRING::from(mode_label))?;
    let btn: ButtonBase = named(&root, "RowDisconnectBtn")?;
    btn.clone()
        .cast::<windows::UI::Xaml::Controls::Control>()?
        .SetIsEnabled(!busy)?;
    Ok((root, btn))
}

/// 更新设备行图标、禁控标记与进入按钮可见性（不破坏仅有在线态调用的页面）。
pub fn set_device_row_p3_meta(
    root: &FrameworkElement,
    os_icon: &str,
    show_disabled_badge: bool,
    can_enter_control: bool,
    show_connect_btn: bool,
) -> Result<()> {
    crate::ui::icon::set_icon(root, "RowOsIcon", os_icon)?;
    show(root, "RowDisabled", show_disabled_badge)?;
    show(root, "RowInfoBtn", true)?;
    show(root, "RowEnter", can_enter_control)?;
    show(root, "RowConnect", show_connect_btn)?;
    Ok(())
}

/// 按名字取行内的控件。
fn named<T: Interface>(root: &FrameworkElement, name: &str) -> Result<T> {
    root.FindName(name)?.cast()
}

/// 显 / 隐行内控件。
fn show(root: &FrameworkElement, name: &str, visible: bool) -> Result<()> {
    let element: UIElement = named(root, name)?;
    element.SetVisibility(if visible {
        Visibility::Visible
    } else {
        Visibility::Collapsed
    })
}

/// `#RRGGBB`（可带两位透明度前缀）→ 纯色画刷。
pub(crate) fn solid_brush(hex: &str) -> Result<Brush> {
    let argb = u32::from_str_radix(hex.trim_start_matches('#'), 16).map_err(|_| {
        windows::core::Error::new(
            windows::Win32::Foundation::E_INVALIDARG,
            HSTRING::from(format!("颜色格式不对：{hex}")),
        )
    })?;
    let brush = SolidColorBrush::new()?;
    brush.SetColor(windows::UI::Color {
        A: if hex.trim_start_matches('#').len() == 8 {
            (argb >> 24) as u8
        } else {
            255
        },
        R: (argb >> 16) as u8,
        G: (argb >> 8) as u8,
        B: argb as u8,
    })?;
    brush.cast()
}

/// 构造 135° 线性渐变画刷（左上 `start_hex` → 右下 `end_hex`，对齐 macOS `--privacy-preset-*`）。
pub(crate) fn linear_gradient_brush(start_hex: &str, end_hex: &str) -> Result<Brush> {
    let xaml = format!(
        r##"<LinearGradientBrush xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation" StartPoint="0,0" EndPoint="1,1"><GradientStop Color="{start_hex}" Offset="0.0"/><GradientStop Color="{end_hex}" Offset="1.0"/></LinearGradientBrush>"##
    );
    XamlReader::Load(HSTRING::from(xaml))?.cast()
}

fn paint_background(root: &FrameworkElement, name: &str, hex: &str) -> Result<()> {
    named::<windows::UI::Xaml::Controls::Border>(root, name)?.SetBackground(&solid_brush(hex)?)
}

fn paint_foreground(root: &FrameworkElement, name: &str, hex: &str) -> Result<()> {
    crate::ui::icon::set_foreground(root, name, hex)
}

/// S1 顶部显示器选项卡模板（支持物理多屏切换与虚拟屏关闭按钮）。
pub const SESSION_DISPLAY_TAB_XAML: &str = r##"<Border
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    x:Name="TabPill" Background="#1E2530" BorderBrush="#2E3848" BorderThickness="1"
    CornerRadius="6" Height="26" VerticalAlignment="Center">
  <StackPanel Orientation="Horizontal" VerticalAlignment="Center">
    <Button x:Name="TabSelectBtn" Style="{StaticResource DarkTextGhostButton}" Height="24" Padding="8,0" CornerRadius="6" Background="Transparent">
      <StackPanel Orientation="Horizontal" Spacing="5" VerticalAlignment="Center">
        <Viewbox x:Name="TabIcon" VerticalAlignment="Center" HorizontalAlignment="Center" Width="12" Height="12"><PathIcon Data="{StaticResource Geo.monitor}" Foreground="#D4DCE8"/></Viewbox>
        <TextBlock x:Name="TabName" Text="" FontSize="11.5" FontWeight="SemiBold" Foreground="#E7ECF4" MaxWidth="148" TextTrimming="CharacterEllipsis" VerticalAlignment="Center"/>
      </StackPanel>
    </Button>
    <Button x:Name="TabCloseBtn" Style="{StaticResource GhostSmallButton}" Width="20" Height="24" Padding="0" Margin="0,0,2,0" Visibility="Collapsed" ToolTipService.ToolTip="移除此虚拟屏">
      <Viewbox HorizontalAlignment="Center" VerticalAlignment="Center" Width="9" Height="9"><PathIcon Data="{StaticResource Geo.x}" Foreground="#94A3B8"/></Viewbox>
    </Button>
  </StackPanel>
</Border>"##;

/// 创建 S1 顶栏显示器选项卡。
pub fn session_display_tab(
    name: &str,
    active: bool,
    is_virtual: bool,
    tooltip: &str,
) -> Result<(FrameworkElement, ButtonBase, Option<ButtonBase>)> {
    let root: FrameworkElement = XamlReader::Load(SESSION_DISPLAY_TAB_XAML)?.cast()?;
    paint_background(&root, "TabPill", if active { "#2B3648" } else { "#181E27" })?;
    named::<windows::UI::Xaml::Controls::Border>(&root, "TabPill")?
        .SetBorderBrush(&solid_brush(if active { "#4B7BFF" } else { "#2A3240" })?)?;
    paint_foreground(&root, "TabIcon", if active { "#FFFFFF" } else { "#8D9AB0" })?;
    let name_block: TextBlock = named(&root, "TabName")?;
    name_block.SetText(HSTRING::from(name))?;
    name_block.SetForeground(&solid_brush(if active { "#FFFFFF" } else { "#AEB8C8" })?)?;
    let select_btn: ButtonBase = named(&root, "TabSelectBtn")?;
    ToolTipService::SetToolTip(
        &select_btn.clone().cast::<UIElement>()?,
        windows::Foundation::PropertyValue::CreateString(HSTRING::from(tooltip))?,
    )?;
    let close_btn = if is_virtual {
        show(&root, "TabCloseBtn", true)?;
        Some(named::<ButtonBase>(&root, "TabCloseBtn")?)
    } else {
        None
    };
    Ok((root, select_btn, close_btn))
}

/// 快捷键配置弹窗中的单条例外快捷键勾选行模板。
pub const SESSION_SHORTCUT_ROW_XAML: &str = r##"<Border
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    Background="#1A212B" BorderBrush="#293342" BorderThickness="1" CornerRadius="8" Padding="12,8">
  <Grid ColumnSpacing="10">
    <Grid.ColumnDefinitions>
      <ColumnDefinition Width="*"/>
      <ColumnDefinition Width="Auto"/>
      <ColumnDefinition Width="Auto"/>
    </Grid.ColumnDefinitions>
    <TextBlock x:Name="ShortcutLabel" Text="" FontSize="12.5" Foreground="#E7ECF4" VerticalAlignment="Center" TextTrimming="CharacterEllipsis"/>
    <Border Grid.Column="1" Background="#252E3D" CornerRadius="5" Padding="8,2" VerticalAlignment="Center">
      <TextBlock x:Name="ShortcutKeyText" Text="" FontFamily="Consolas" FontSize="11.5" Foreground="#A9B7CC"/>
    </Border>
    <CheckBox x:Name="ShortcutCheck" Grid.Column="2" MinWidth="24" Padding="0" VerticalAlignment="Center"
              Style="{StaticResource DarkCheckBox}"/>
  </Grid>
</Border>"##;

/// 构建一条系统快捷键保留选项行，返回根元素与复选框控件。
pub fn session_shortcut_row(
    label: &str,
    key_text: &str,
    checked: bool,
) -> Result<(FrameworkElement, windows::UI::Xaml::Controls::CheckBox)> {
    let root: FrameworkElement = XamlReader::Load(SESSION_SHORTCUT_ROW_XAML)?.cast()?;
    named::<TextBlock>(&root, "ShortcutLabel")?.SetText(HSTRING::from(label))?;
    named::<TextBlock>(&root, "ShortcutKeyText")?.SetText(HSTRING::from(key_text))?;
    let cb: windows::UI::Xaml::Controls::CheckBox = named(&root, "ShortcutCheck")?;
    let checked_ref: windows::Foundation::IReference<bool> =
        windows::Foundation::PropertyValue::CreateBoolean(checked)?.cast()?;
    cb.clone()
        .cast::<windows::UI::Xaml::Controls::Primitives::ToggleButton>()?
        .SetIsChecked(&checked_ref)?;
    Ok((root, cb))
}

/// 隐私屏保弹窗中的单个主题预设卡片模板。
pub const SESSION_PRIVACY_PRESET_XAML: &str = r##"<Button
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    Width="136" Height="78" Padding="6" CornerRadius="8" Background="#1A212B" BorderBrush="#2B3442" BorderThickness="1">
  <Grid RowSpacing="5">
    <Grid.RowDefinitions>
      <RowDefinition Height="*"/>
      <RowDefinition Height="Auto"/>
    </Grid.RowDefinitions>
    <Border x:Name="PresetArt" CornerRadius="5" Background="#1D3557">
      <Viewbox x:Name="PresetCheck" Margin="5" Visibility="Collapsed" HorizontalAlignment="Right" VerticalAlignment="Top" Width="14" Height="14"><PathIcon Data="{StaticResource Geo.check}" Foreground="White"/></Viewbox>
    </Border>
    <TextBlock x:Name="PresetTitle" Grid.Row="1" Text="" FontSize="11.5" Foreground="#D4DCE8" HorizontalAlignment="Center"/>
  </Grid>
</Button>"##;

/// 构建隐私屏保弹窗内置预设按钮（支持 135° 线性渐变色块，对齐 macOS 6 组预设）。
pub fn session_privacy_preset(
    title: &str,
    start_hex: &str,
    end_hex: &str,
    selected: bool,
) -> Result<(FrameworkElement, ButtonBase)> {
    let root: FrameworkElement = XamlReader::Load(SESSION_PRIVACY_PRESET_XAML)?.cast()?;
    let brush = linear_gradient_brush(start_hex, end_hex)?;
    named::<windows::UI::Xaml::Controls::Border>(&root, "PresetArt")?.SetBackground(&brush)?;
    named::<TextBlock>(&root, "PresetTitle")?.SetText(HSTRING::from(title))?;
    show(&root, "PresetCheck", selected)?;
    let btn: windows::UI::Xaml::Controls::Control = root.clone().cast()?;
    btn.SetBorderBrush(&solid_brush(if selected { "#4B7BFF" } else { "#2B3442" })?)?;
    Ok((root.clone(), root.cast()?))
}

/// 构建控制中心右侧小节标题。
pub fn ctrl_section_label(title: &str) -> Result<FrameworkElement> {
    let xaml = r##"<TextBlock xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation" Text="" FontSize="11.5" FontWeight="SemiBold" Foreground="#6C7A90" Margin="2,4,2,0"/>"##;
    let root: FrameworkElement = XamlReader::Load(xaml)?.cast()?;
    let block: TextBlock = root.clone().cast()?;
    block.SetText(HSTRING::from(title))?;
    Ok(root)
}

/// 构建控制中心说明文字（灰字提示 / 当前模式说明）。
pub fn ctrl_hint_text(text: &str) -> Result<FrameworkElement> {
    let xaml = r##"<TextBlock xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation" Text="" FontSize="11.5" Foreground="#6C7A90" TextWrapping="Wrap" Margin="2,0,2,2"/>"##;
    let root: FrameworkElement = XamlReader::Load(xaml)?.cast()?;
    let block: TextBlock = root.clone().cast()?;
    block.SetText(HSTRING::from(text))?;
    Ok(root)
}

/// 控制中心单选 / 动作行模板。
pub const CTRL_OPTION_ROW_XAML: &str = r##"<Button
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    Style="{StaticResource DarkRowButton}" Height="32" Padding="10,0" CornerRadius="7">
  <Grid ColumnSpacing="8">
    <Grid.ColumnDefinitions>
      <ColumnDefinition Width="Auto"/>
      <ColumnDefinition Width="*"/>
      <ColumnDefinition Width="Auto"/>
      <ColumnDefinition Width="Auto"/>
    </Grid.ColumnDefinitions>
    <Viewbox x:Name="OptIcon" Width="14" Height="14" VerticalAlignment="Center" Visibility="Collapsed"><PathIcon Data="{StaticResource Geo.monitor}" Foreground="#A3AFC2"/></Viewbox>
    <TextBlock x:Name="OptLabel" Grid.Column="1" Text="" FontSize="12.5" Foreground="#E7ECF4" VerticalAlignment="Center" TextTrimming="CharacterEllipsis"/>
    <TextBlock x:Name="OptTrailing" Grid.Column="2" Text="" FontFamily="Consolas" FontSize="11.5" Foreground="#6C7A90" VerticalAlignment="Center" Visibility="Collapsed"/>
    <Viewbox x:Name="OptCheck" Grid.Column="3" Width="13" Height="13" VerticalAlignment="Center" Visibility="Collapsed"><PathIcon Data="{StaticResource Geo.check}" Foreground="#7FA6FF"/></Viewbox>
  </Grid>
</Button>"##;

/// 构建控制中心导航、单选或动作行，`show_check` 控制选中态是否展示右侧勾选图标。
pub fn ctrl_option_row(
    label: &str,
    trailing: Option<&str>,
    icon_key: Option<&str>,
    checked: bool,
    show_check: bool,
    enabled: bool,
) -> Result<(FrameworkElement, ButtonBase)> {
    let root: FrameworkElement = XamlReader::Load(CTRL_OPTION_ROW_XAML)?.cast()?;
    if let Some(key) = icon_key {
        show(&root, "OptIcon", true)?;
        crate::ui::icon::set_icon(&root, "OptIcon", key)?;
        paint_foreground(
            &root,
            "OptIcon",
            if checked { "#7FA6FF" } else { "#A3AFC2" },
        )?;
    }
    let lbl: TextBlock = named(&root, "OptLabel")?;
    lbl.SetText(HSTRING::from(label))?;
    lbl.SetForeground(&solid_brush(if checked { "#FFFFFF" } else { "#E7ECF4" })?)?;
    if checked {
        lbl.SetFontWeight(FontWeights::SemiBold()?)?;
    }
    if let Some(text) = trailing.filter(|s| !s.is_empty()) {
        show(&root, "OptTrailing", true)?;
        named::<TextBlock>(&root, "OptTrailing")?.SetText(HSTRING::from(text))?;
    }
    show(&root, "OptCheck", checked && show_check)?;
    let ctrl: windows::UI::Xaml::Controls::Control = root.clone().cast()?;
    ctrl.SetBorderBrush(&solid_brush(if checked {
        "#2E346CFF"
    } else {
        "#00000000"
    })?)?;
    ctrl.SetIsEnabled(enabled)?;
    Ok((root.clone(), root.cast()?))
}

/// 控制中心开关行模板（整行点击切换，右侧模拟胶囊避免动态重建 ToggleSwitch 误触发事件）。
pub const CTRL_TOGGLE_ROW_XAML: &str = r##"<Button
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    Style="{StaticResource DarkRowButton}" Height="Auto" MinHeight="36" Padding="10,7" CornerRadius="8">
  <Grid ColumnSpacing="10">
    <Grid.ColumnDefinitions>
      <ColumnDefinition Width="*"/>
      <ColumnDefinition Width="Auto"/>
    </Grid.ColumnDefinitions>
    <StackPanel Spacing="1" VerticalAlignment="Center">
      <TextBlock x:Name="TogLabel" Text="" FontSize="12.5" Foreground="#E7ECF4" TextWrapping="Wrap"/>
      <TextBlock x:Name="TogSub" Text="" FontSize="11" Foreground="#6C7A90" TextWrapping="Wrap" Visibility="Collapsed"/>
    </StackPanel>
    <Border x:Name="TogTrack" Grid.Column="1" Width="34" Height="18" CornerRadius="9" Background="#2B3442" VerticalAlignment="Center" Padding="2">
      <Ellipse x:Name="TogKnob" Width="14" Height="14" Fill="#FFFFFF" HorizontalAlignment="Left" VerticalAlignment="Center"/>
    </Border>
  </Grid>
</Button>"##;

/// 构建控制中心开关行，返回根元素与可点击按钮。
pub fn ctrl_toggle_row(
    label: &str,
    subtitle: Option<&str>,
    checked: bool,
    enabled: bool,
) -> Result<(FrameworkElement, ButtonBase)> {
    let root: FrameworkElement = XamlReader::Load(CTRL_TOGGLE_ROW_XAML)?.cast()?;
    named::<TextBlock>(&root, "TogLabel")?.SetText(HSTRING::from(label))?;
    if let Some(sub) = subtitle.filter(|s| !s.is_empty()) {
        show(&root, "TogSub", true)?;
        named::<TextBlock>(&root, "TogSub")?.SetText(HSTRING::from(sub))?;
    }
    paint_background(
        &root,
        "TogTrack",
        if checked { "#3370FF" } else { "#2B3442" },
    )?;
    named::<FrameworkElement>(&root, "TogKnob")?.SetHorizontalAlignment(if checked {
        windows::UI::Xaml::HorizontalAlignment::Right
    } else {
        windows::UI::Xaml::HorizontalAlignment::Left
    })?;
    let ctrl: windows::UI::Xaml::Controls::Control = root.clone().cast()?;
    ctrl.SetIsEnabled(enabled)?;
    Ok((root.clone(), root.cast()?))
}

/// 构建控制中心等宽分段选择器（items 为 `(文案, 是否选中, 是否可用)`）。
pub fn ctrl_segmented_group(
    items: &[(&str, bool, bool)],
) -> Result<(FrameworkElement, Vec<ButtonBase>)> {
    let container_xaml = r##"<Border
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    Background="#0B0E13" BorderBrush="#1E2530" BorderThickness="1" CornerRadius="8" Padding="3">
  <Grid x:Name="SegGrid" ColumnSpacing="3"/>
</Border>"##;
    let item_xaml = r##"<Button
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    Style="{StaticResource DarkRowButton}" Height="28" Padding="6,0" CornerRadius="6">
  <TextBlock x:Name="SegText" Text="" FontSize="12" HorizontalAlignment="Center" VerticalAlignment="Center" TextTrimming="CharacterEllipsis"/>
</Button>"##;
    let root: FrameworkElement = XamlReader::Load(container_xaml)?.cast()?;
    let grid: windows::UI::Xaml::Controls::Grid = named(&root, "SegGrid")?;
    let cols = grid.ColumnDefinitions()?;
    let children = grid
        .clone()
        .cast::<windows::UI::Xaml::Controls::Panel>()?
        .Children()?;
    let mut buttons = Vec::with_capacity(items.len());
    for (idx, &(label, selected, enabled)) in items.iter().enumerate() {
        let col = windows::UI::Xaml::Controls::ColumnDefinition::new()?;
        col.SetWidth(windows::UI::Xaml::GridLength {
            Value: 1.0,
            GridUnitType: windows::UI::Xaml::GridUnitType::Star,
        })?;
        cols.Append(&col)?;

        let btn_el: FrameworkElement = XamlReader::Load(item_xaml)?.cast()?;
        windows::UI::Xaml::Controls::Grid::SetColumn(&btn_el, idx as i32)?;
        let txt: TextBlock = named(&btn_el, "SegText")?;
        txt.SetText(HSTRING::from(label))?;
        txt.SetForeground(&solid_brush(if selected { "#FFFFFF" } else { "#A3AFC2" })?)?;
        if selected {
            txt.SetFontWeight(FontWeights::SemiBold()?)?;
        }
        let ctrl: windows::UI::Xaml::Controls::Control = btn_el.clone().cast()?;
        ctrl.SetBorderBrush(&solid_brush(if selected {
            "#3370FF"
        } else {
            "#00000000"
        })?)?;
        ctrl.SetBackground(&solid_brush(if selected {
            "#2962E8"
        } else {
            "#16FFFFFF"
        })?)?;
        ctrl.SetIsEnabled(enabled)?;
        children.Append(&btn_el.clone().cast::<UIElement>()?)?;
        buttons.push(btn_el.cast()?);
    }
    Ok((root, buttons))
}

/// 构建控制中心次要动作按钮（如「设置隐私屏保…」「配置快捷键…」）。
pub fn ctrl_action_button(
    label: &str,
    icon_key: Option<&str>,
    enabled: bool,
) -> Result<(FrameworkElement, ButtonBase)> {
    let xaml = r##"<Button
    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"
    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml"
    Style="{StaticResource DarkSoftButton}" Height="30" Padding="12,0" HorizontalAlignment="Left">
  <StackPanel Orientation="Horizontal" Spacing="6" VerticalAlignment="Center">
    <Viewbox x:Name="ActIcon" Width="13" Height="13" Visibility="Collapsed" VerticalAlignment="Center"><PathIcon Data="{StaticResource Geo.monitor}" Foreground="#A3AFC2"/></Viewbox>
    <TextBlock x:Name="ActLabel" Text="" FontSize="12" VerticalAlignment="Center"/>
  </StackPanel>
</Button>"##;
    let root: FrameworkElement = XamlReader::Load(xaml)?.cast()?;
    if let Some(key) = icon_key {
        show(&root, "ActIcon", true)?;
        crate::ui::icon::set_icon(&root, "ActIcon", key)?;
    }
    named::<TextBlock>(&root, "ActLabel")?.SetText(HSTRING::from(label))?;
    let ctrl: windows::UI::Xaml::Controls::Control = root.clone().cast()?;
    ctrl.SetIsEnabled(enabled)?;
    Ok((root.clone(), root.cast()?))
}
