//! M4 工具面板：终端（真终端）/ 文件传输 / 端口映射。
//!
//! 事件驱动：on_tick 排空 `try_recv_terminal_event` / `try_recv_file_event`，
//! 经 dirty 标志在本 tick 末统一渲染（终端输出密集时只重画一次）。
//! 面板宽度随 tab 变化，也可以拖右侧分隔条；停在终端 tab 时，画面尺寸决定终端的行列数。

use std::sync::{Arc, Mutex};

use super::super::actions::*;
use super::super::App;
use rc_client_core::session_bridge::ToolClientError;
use rc_tools::file_transfer::TransferStatus;
use rc_tools::file_transfer::{ConflictPolicy, TransferDirection};
use rc_tools::portmap::PortMapStatus;
use windows::core::{Interface, Result, HSTRING};
use windows::UI::Core::{CoreCursor, CoreCursorType, CoreWindow};
use windows::UI::Xaml::Controls::StackPanel;
use windows::UI::Xaml::Controls::TextBox;
use windows::UI::Xaml::FrameworkElement;
use windows::UI::Xaml::Input::PointerEventHandler;
use windows::UI::Xaml::Media::Animation::Storyboard;
use windows::UI::Xaml::RoutedEventHandler;
use windows::UI::Xaml::UIElement;

use crate::app::{as_ui_element, panel_children};
use crate::ui::session_window::SessionWindow;
use crate::ui::widgets;

/// 面板还没排过版（刚打开会话窗口）时，开终端用的行列数：与 macOS 端一致。
pub(crate) const FALLBACK_COLS: usize = 80;
pub(crate) const FALLBACK_ROWS: usize = 24;
/// 工具面板各 tab 的默认宽度（逻辑像素）：终端要放得下一屏命令，另两个窄一些。
pub(crate) const DEFAULT_TOOL_WIDTHS: [f64; 3] = [600.0, 340.0, 340.0];
const MIN_TOOL_WIDTH: f64 = 280.0;
/// 无论面板拖多宽，都给远程画面留这么多。
const MIN_STAGE_WIDTH: f64 = 360.0;
/// 换掉窗口里的鼠标指针形状。
fn set_cursor(kind: CoreCursorType) -> Result<()> {
    CoreWindow::GetForCurrentThread()?.SetPointerCursor(CoreCursor::CreateCursor(kind, 1)?)
}

impl App {
    /// 工具面板显隐切换。
    pub(crate) fn on_tool_toggle(&mut self) -> Result<()> {
        self.tool_panel_visible = !self.tool_panel_visible;
        self.set_visible("ToolPanel", self.tool_panel_visible)?;
        self.set_visible("ToolSplitter", self.tool_panel_visible)?;
        // 面板开关是切换按钮：选中态 = 面板开着
        self.set_checked_named("ToolToggle", self.tool_panel_visible)?;
        if self.tool_panel_visible {
            self.apply_tool_width()?;
            self.sync_tool_actions()?;
            self.play_storyboard("PanelIn")?;
            self.terminal_dirty = true;
        }
        Ok(())
    }

    /// 工具 tab 切换（0 终端 / 1 文件 / 2 端口）。
    pub(crate) fn on_tool_tab(&mut self, tab: u8) -> Result<()> {
        let previous = self.tool_tab;
        self.tool_tab = tab;
        self.set_visible("TerminalPane", tab == 0)?;
        self.set_visible("FilesPane", tab == 1)?;
        self.set_visible("PortmapPane", tab == 2)?;
        self.set_checked_named("ToolTabTerminal", tab == 0)?;
        self.set_checked_named("ToolTabFiles", tab == 1)?;
        self.set_checked_named("ToolTabPortmap", tab == 2)?;
        self.apply_tool_width()?;
        self.sync_tool_actions()?;
        if previous != tab {
            // 换了一屏内容：轻微淡入，视线跟得上
            self.play_storyboard("PaneIn")?;
        }
        match tab {
            0 => self.terminal_dirty = true,
            1 => self.render_transfers()?,
            _ => self.render_portmaps()?,
        }
        Ok(())
    }

    /// 面板头部右侧的操作只留当前 tab 用得上的那几个（终端：＋ / ×；文件：↑ ↓）。
    fn sync_tool_actions(&self) -> Result<()> {
        self.set_visible("TerminalActions", self.tool_tab == 0)?;
        self.set_visible("FileActions", self.tool_tab == 1)?;
        // 对端给的权限：不允许的通道把入口收起来，面板里说明原因（#6 文件互传门控的控制端）
        let watch_only = self
            .session
            .as_ref()
            .is_some_and(|active| active.watch_only);
        let (file, portmap) = (
            tool_denied_reason(&self.tool_perms, watch_only, ToolChannel::File),
            tool_denied_reason(&self.tool_perms, watch_only, ToolChannel::Portmap),
        );
        for name in ["FileUploadPick", "FileDownloadPick"] {
            self.set_enabled(name, file.is_none())?;
        }
        for name in [
            "PortmapAdd",
            "PortmapName",
            "PortmapLocalPort",
            "PortmapTargetAddr",
            "PortmapTargetPort",
        ] {
            self.set_enabled(name, portmap.is_none())?;
        }
        self.show_denied_hint("FilesDeniedHint", 0, file)?;
        self.show_denied_hint("PortmapDeniedHint", 1, portmap)
    }

    /// 面板里「这个通道用不了」的说明行：有原因就显示（对端给过说法就用它的），没有就收起。
    fn show_denied_hint(&self, name: &str, slot: usize, reason: Option<String>) -> Result<()> {
        let text = reason.map(|generic| self.tool_denied_notes[slot].clone().unwrap_or(generic));
        self.label(name, text.as_deref().unwrap_or(""))?;
        self.set_visible(name, text.is_some())
    }

    /// 对端（或本地前置拦截）拒绝了文件 / 端口映射通道：入口收起来，并把原因记下来给面板显示。
    pub(crate) fn on_tool_denied(
        &mut self,
        channel: u8,
        ui_error: &rc_client_core::ui_error::UiError,
    ) -> Result<()> {
        let slot = match channel {
            rc_session::proto::TOOL_CHANNEL_FILE => {
                self.tool_perms.allow_file_transfer = false;
                0
            }
            rc_session::proto::TOOL_CHANNEL_PORTMAP => {
                self.tool_perms.allow_port_map = false;
                1
            }
            _ => return Ok(()),
        };
        self.tool_denied_notes[slot] = Some(ui_error.message.clone());
        self.sync_tool_actions()?;
        self.sync_quality_menu()
    }

    /// 对端重新通告了工具权限：以它为准；重新放开的通道把之前的拒绝说法清掉。
    pub(crate) fn on_tool_permissions(
        &mut self,
        perms: rc_session::proto::ToolPermissions,
    ) -> Result<()> {
        self.tool_perms = perms;
        if perms.allow_file_transfer {
            self.tool_denied_notes[0] = None;
        }
        if perms.allow_port_map {
            self.tool_denied_notes[1] = None;
        }
        self.sync_tool_actions()?;
        self.sync_quality_menu()
    }

    /// 放一段写在会话窗口 XAML 里的动画（按名字取）。
    pub(crate) fn play_storyboard(&self, name: &str) -> Result<()> {
        match self.find_opt::<Storyboard>(name) {
            Some(storyboard) => storyboard.Begin(),
            None => Ok(()),
        }
    }

    /// 点了已经选中的 tab：ToggleButton 会把它取消选中，可面板其实还停在这个 tab 上——把选中态补回来。
    pub(crate) fn on_tool_tab_unchecked(&mut self, tab: u8) -> Result<()> {
        if self.tool_tab == tab {
            self.set_checked_named(
                match tab {
                    0 => "ToolTabTerminal",
                    1 => "ToolTabFiles",
                    _ => "ToolTabPortmap",
                },
                true,
            )?;
        }
        Ok(())
    }

    /// 按当前 tab 设定工具面板宽度（夹在可用范围里）；窗口拉大 / 缩小后可用范围变了，再调一次就会跟上。
    pub(crate) fn apply_tool_width(&self) -> Result<()> {
        let (min, max) = self.tool_width_range();
        let width = self.tool_widths[usize::from(self.tool_tab)].clamp(min, max);
        let panel: FrameworkElement = self.find("ToolPanel")?;
        if (panel.ActualWidth()? - width).abs() < 0.5 {
            return Ok(());
        }
        panel.SetWidth(width)
    }

    /// 面板宽度的可用范围：上限保证远程画面还有 [`MIN_STAGE_WIDTH`] 宽。
    fn tool_width_range(&self) -> (f64, f64) {
        let window = self
            .session_host
            .as_ref()
            .map_or(1024.0, SessionWindow::client_width);
        (
            MIN_TOOL_WIDTH,
            (window - MIN_STAGE_WIDTH).max(MIN_TOOL_WIDTH),
        )
    }

    /// 工具面板右缘分隔条：按下时抓住指针，拖动按相对按下点的横向位移改面板宽度。
    pub(crate) fn wire_tool_splitter(&self) -> Result<()> {
        let splitter: UIElement = self.find("ToolSplitter")?;
        let sender = self.sender();
        // 按下点的横坐标；拖动期间指针发来的位移都相对它
        let origin: Arc<Mutex<Option<f64>>> = Arc::new(Mutex::new(None));
        splitter.PointerPressed(PointerEventHandler::new({
            let (origin, sender, splitter) = (origin.clone(), sender.clone(), splitter.clone());
            move |_, args| {
                if let Some(args) = args {
                    let x = f64::from(args.GetCurrentPoint(None)?.Position()?.X);
                    *origin.lock().unwrap_or_else(|e| e.into_inner()) = Some(x);
                    if let Ok(pointer) = args.Pointer() {
                        let _ = splitter.CapturePointer(&pointer);
                    }
                    args.SetHandled(true)?;
                    sender.send(Event::ToolSplitter(Some(0.0)));
                }
                Ok(())
            }
        }))?;
        splitter.PointerMoved(PointerEventHandler::new({
            let (origin, sender) = (origin.clone(), sender.clone());
            move |_, args| {
                if let Some(args) = args {
                    let pressed = *origin.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(pressed) = pressed {
                        let x = f64::from(args.GetCurrentPoint(None)?.Position()?.X);
                        sender.send(Event::ToolSplitter(Some(x - pressed)));
                    }
                }
                Ok(())
            }
        }))?;
        splitter.PointerReleased(PointerEventHandler::new({
            let (origin, sender) = (origin, sender);
            move |_, args| {
                if let Some(args) = args {
                    args.SetHandled(true)?;
                    *origin.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    sender.send(Event::ToolSplitter(None));
                }
                Ok(())
            }
        }))?;
        // 鼠标移到分隔条上换成左右箭头并亮起蓝线，离开再换回来
        let glow: UIElement = self.find("ToolSplitterGlow")?;
        let glow_in = glow.clone();
        splitter.PointerEntered(PointerEventHandler::new(move |_, _| {
            let _ = glow_in.SetOpacity(1.0);
            set_cursor(CoreCursorType::SizeWestEast)
        }))?;
        splitter.PointerExited(PointerEventHandler::new(move |_, _| {
            let _ = glow.SetOpacity(0.0);
            set_cursor(CoreCursorType::Arrow)
        }))?;
        Ok(())
    }

    /// 分隔条事件：`Some(位移)` 是按下 / 拖动，`None` 是松开。
    pub(crate) fn on_tool_splitter(&mut self, drag: Option<f64>) -> Result<()> {
        let tab = usize::from(self.tool_tab);
        match drag {
            Some(delta) => {
                let panel: FrameworkElement = self.find("ToolPanel")?;
                let start = *self
                    .tool_splitter_drag
                    .get_or_insert_with(|| panel.ActualWidth().unwrap_or(DEFAULT_TOOL_WIDTHS[tab]));
                let (min, max) = self.tool_width_range();
                self.tool_widths[tab] = (start + delta).clamp(min, max);
                self.apply_tool_width()
            }
            None => {
                self.tool_splitter_drag = None;
                Ok(())
            }
        }
    }

    /// 设置复选类按钮（`ToggleButton`：工具 tab 等）的选中状态。
    pub(crate) fn set_checked_named(&self, name: &str, on: bool) -> Result<()> {
        let toggle: windows::UI::Xaml::Controls::Primitives::ToggleButton = self.find(name)?;
        set_checked(&toggle, on)
    }

    /// 设置拨动开关（`ToggleSwitch`：被控开关、自启开关等）的开 / 关。
    ///
    /// `ToggleSwitch` 不是 `ToggleButton`：对它用 [`Self::set_checked_named`] 会因为
    /// 类型不符而落空——开关显示的状态就和实际对不上了。
    pub(crate) fn set_switch_on(&self, name: &str, on: bool) -> Result<()> {
        let switch: windows::UI::Xaml::Controls::ToggleSwitch = self.find(name)?;
        switch.SetIsOn(on)
    }

    /// 打开新终端：按画面实际放得下的行列数开（面板还没排过版就用默认值）。
    pub(crate) fn on_terminal_new(&mut self) -> Result<()> {
        let Some(active) = self.session.as_ref() else {
            #[cfg(debug_assertions)]
            if self.in_terminal_demo() {
                return self.terminal_demo_toggle(true);
            }
            return self.set_terminal_hint("未连接会话。");
        };
        // 把要用的值先取出来：后面要可变借用 self（提示、重置画面）
        let (watch_only, tools) = (active.watch_only, active.handle.tools());
        if watch_only {
            return self.set_terminal_hint("只读观看模式下不能使用终端。");
        }
        if !self.terminal_allowed {
            return self.set_terminal_hint("对方不允许本会话使用终端。");
        }
        let (cols, rows) = if self.terminal_view.measured() {
            self.terminal.size()
        } else {
            (FALLBACK_COLS, FALLBACK_ROWS)
        };
        // 新终端从干净的画面开始；随后远端送来的第一条就是它的提示符
        self.terminal.reset();
        self.terminal_dirty = true;
        self.set_terminal_hint("正在打开终端…")?;
        let dimension = |value: usize| u16::try_from(value).unwrap_or(u16::MAX);
        match tools.terminal_open_with_options(dimension(cols), dimension(rows), None, true) {
            Ok(_) => Ok(()),
            Err(err) => self.set_terminal_hint(&format!("打开失败：{err}")),
        }
    }

    /// 结束当前终端（远端的进程随之退出，画面留到远端报告结束）。
    pub(crate) fn on_terminal_close(&mut self) -> Result<()> {
        let Some(term_id) = self.terminal_id else {
            return Ok(());
        };
        let Some(active) = self.session.as_ref() else {
            #[cfg(debug_assertions)]
            if self.in_terminal_demo() {
                return self.terminal_demo_toggle(false);
            }
            return Ok(());
        };
        if let Err(err) = active.handle.tools().terminal_close(term_id) {
            return self.set_terminal_hint(&format!("结束失败：{err}"));
        }
        Ok(())
    }

    /// 把终端当前的行列数告诉远端（画面尺寸变了 / 刚开好或附着上终端时）。
    fn notify_terminal_resize(&mut self) -> Result<()> {
        let (Some(term_id), Some(active)) = (self.terminal_id, self.session.as_ref()) else {
            return Ok(());
        };
        let (cols, rows) = self.terminal.size();
        let dimension = |value: usize| u16::try_from(value).unwrap_or(u16::MAX);
        match active
            .handle
            .tools()
            .terminal_resize(term_id, dimension(cols), dimension(rows))
        {
            Ok(()) => Ok(()),
            Err(err) => self.set_terminal_hint(&format!("调整终端尺寸失败：{err}")),
        }
    }

    /// 终端事件排空（on_tick 调用；终端输出交给屏幕模型，由 dirty 标志在本 tick 末统一重画）。
    pub(crate) fn drain_terminal_events(&mut self) {
        let mut events = Vec::new();
        if let Some(active) = self.session.as_ref() {
            while let Some(ev) = active.handle.try_recv_terminal_event() {
                events.push(ev);
            }
        }
        for ev in events {
            use rc_tools::terminal::TerminalEvent;
            match ev {
                // 刚被结束的那个终端迟到的输出不再上屏
                TerminalEvent::Output { term_id, bytes, .. }
                    if Some(term_id) == self.terminal_id =>
                {
                    self.terminal.feed_output(&bytes);
                    self.terminal_blink.touch(self.tick);
                    self.terminal_dirty = true;
                }
                TerminalEvent::Opened {
                    term_id, ok, error, ..
                } => {
                    if ok {
                        self.open_terminal(term_id);
                    } else {
                        let _ = self
                            .set_terminal_hint(&format!("打开失败：{}", error.unwrap_or_default()));
                    }
                }
                TerminalEvent::Attached {
                    term_id, ok, error, ..
                } => {
                    if ok {
                        self.open_terminal(term_id);
                    } else {
                        let _ = self
                            .set_terminal_hint(&format!("附着失败：{}", error.unwrap_or_default()));
                    }
                }
                TerminalEvent::Exited { term_id, .. } if self.terminal_id == Some(term_id) => {
                    self.terminal_id = None;
                    self.terminal.feed_output(
                        format!("\r\n\x1b[90m[终端 #{term_id} 已结束]\x1b[0m\r\n").as_bytes(),
                    );
                    self.terminal_dirty = true;
                    let _ = self.set_terminal_hint("终端已结束，可点击「新终端」重开");
                }
                _ => {}
            }
        }
        // 屏幕模型对远端查询（DA / DSR）的应答写回去：依赖应答的全屏程序不必干等
        let replies = self.terminal.take_responses();
        if !replies.is_empty() {
            let _ = self.send_terminal_input(&replies);
        }
    }

    /// 远端确认终端开好 / 附着上了：对齐它与本地的行列数。
    fn open_terminal(&mut self, term_id: u32) {
        self.terminal_id = Some(term_id);
        self.terminal_dirty = true;
        let _ = self.notify_terminal_resize();
    }

    /// 文件事件排空（on_tick 调用）：同 tick 同任务的冗余 `Active` 进度合并成
    /// 最新一条（终态与目录事件严格保序，见 `biz::file_transfer::coalesce_file_events`），
    /// 失败终态里的同名冲突按锚定前缀识别并入队弹确认框。
    pub(crate) fn drain_file_events(&mut self) -> Result<()> {
        let mut events = Vec::new();
        if let Some(active) = self.session.as_ref() {
            while let Some(ev) = active.handle.try_recv_file_event() {
                events.push(ev);
            }
        }
        if !events.is_empty() {
            for ev in crate::biz::file_transfer::coalesce_file_events(events) {
                use rc_tools::file_transfer::FileEvent;
                let FileEvent::TransferUpdated(item) = ev else {
                    continue;
                };
                // 失败终态：冲突入队（乱序时寄存，等启动调用返回补齐）
                if item.status == TransferStatus::Failed {
                    // 乱序寄存 / 耗尽（普通失败呈现）/ 非冲突：只更新队列槽位
                    if let Some(crate::biz::file_transfer::FailedOutcome::Ready(conflict)) =
                        self.conflict_intake.on_failed(&item)
                    {
                        self.enqueue_file_conflict(conflict);
                    }
                }
                if let Some(slot) = self.transfers.iter_mut().find(|t| t.id == item.id) {
                    *slot = item;
                } else {
                    self.transfers.push(item);
                }
                self.transfers_dirty = true;
            }
        }
        self.show_next_file_conflict()
    }

    /// 冲突入队（去重：同一传输记录只入队一次；已处理过的占位不再弹）。
    fn enqueue_file_conflict(&mut self, conflict: crate::biz::file_transfer::FileConflict) {
        if let Some(tid) = conflict.transfer_id {
            if self
                .conflict_queue
                .iter()
                .any(|c| c.transfer_id == Some(tid))
                || self.transfer_suppressed.contains(&tid)
            {
                return;
            }
        }
        self.conflict_queue.push(conflict);
    }

    /// 队列头填进冲突弹窗；队列空了就关掉（当前弹的就是它时）。
    pub(crate) fn show_next_file_conflict(&mut self) -> Result<()> {
        use windows::UI::Xaml::Controls::CheckBox;
        use windows::UI::Xaml::Controls::Primitives::ToggleButton;
        use windows::UI::Xaml::Visibility;
        let Some(conflict) = self.conflict_queue.first().cloned() else {
            if self.chrome.modal == Some(super::super::pages::chrome::Modal::TransferConflict) {
                self.close_modal()?;
            }
            return Ok(());
        };
        self.label("TransferConflictFile", &conflict.name)?;
        let detail = if conflict.detail.is_empty() {
            "目标位置已存在同名文件".to_string()
        } else {
            conflict.detail.clone()
        };
        let direction = if conflict.args.upload {
            "上传"
        } else {
            "下载"
        };
        self.label(
            "TransferConflictDetail",
            &format!("{direction}时目标位置已存在同名文件：{detail}"),
        )?;
        // 「对其余应用相同操作」只在还有排队冲突时才有意义
        if let Some(cb) = self.find_opt::<CheckBox>("TransferConflictApplyAll") {
            let unchecked: windows::Foundation::IReference<bool> =
                windows::Foundation::PropertyValue::CreateBoolean(false)?.cast()?;
            cb.cast::<ToggleButton>()?.SetIsChecked(&unchecked)?;
            cb.cast::<UIElement>()?
                .SetVisibility(if self.conflict_queue.len() > 1 {
                    Visibility::Visible
                } else {
                    Visibility::Collapsed
                })?;
        }
        if self.chrome.modal != Some(super::super::pages::chrome::Modal::TransferConflict) {
            self.open_modal(
                super::super::pages::chrome::Modal::TransferConflict,
                "文件传输冲突",
            )?;
        }
        Ok(())
    }

    /// 冲突弹窗的决策（`0` 跳过 / `1` 自动重命名 / `2` 覆盖）。
    ///
    /// 勾选「对其余冲突文件应用相同操作」时整批应用；覆盖 / 自动重命名重试前
    /// 校验会话仍就绪、隐藏原失败占位记录，再携带对应 `ConflictPolicy` 重发。
    pub(crate) fn on_transfer_conflict_decide(&mut self, kind: u8) -> Result<()> {
        use windows::UI::Xaml::Controls::CheckBox;
        use windows::UI::Xaml::Controls::Primitives::ToggleButton;
        let apply_all = self
            .find_opt::<CheckBox>("TransferConflictApplyAll")
            .and_then(|c| c.cast::<ToggleButton>().ok())
            .and_then(|t| t.IsChecked().ok())
            .and_then(|v| v.Value().ok())
            .unwrap_or(false);
        let batch: Vec<crate::biz::file_transfer::FileConflict> = if apply_all {
            std::mem::take(&mut self.conflict_queue)
        } else {
            std::mem::take(&mut self.conflict_queue)
                .into_iter()
                .take(1)
                .collect()
        };
        for conflict in batch {
            match kind {
                // 跳过：失败记录保留（队列里看得到原因），不重发
                0 => {}
                policy_kind @ (1 | 2) => {
                    self.retry_file_conflict(&conflict, policy_kind == 1)?;
                }
                _ => {}
            }
        }
        self.show_next_file_conflict()
    }

    /// 携带指定策略重发一次传输；原失败占位记录从队列显示里移除。
    fn retry_file_conflict(
        &mut self,
        conflict: &crate::biz::file_transfer::FileConflict,
        auto_rename: bool,
    ) -> Result<()> {
        let Some(active) = self.session.as_ref() else {
            self.show_toast("会话已断开，无法重试传输")?;
            return Ok(());
        };
        if let Some(tid) = conflict.transfer_id {
            // 清理原失败占位记录（UI 层隐藏；新的任务用新 ID）
            self.transfer_suppressed.insert(tid);
        }
        let policy = if auto_rename {
            ConflictPolicy::AutoRename
        } else {
            ConflictPolicy::Overwrite
        };
        let args = &conflict.args;
        let result = if args.upload {
            active
                .handle
                .tools()
                .file_upload_with_policy_typed(&args.src, &args.dst_dir, policy)
        } else {
            active
                .handle
                .tools()
                .file_download_with_policy_typed(&args.src, &args.dst_dir, policy)
        };
        match result {
            Ok(id) => {
                let resolved = self.conflict_intake.on_started(id, args.clone());
                for c in resolved {
                    self.enqueue_file_conflict(c);
                }
                let how = if auto_rename {
                    "自动重命名"
                } else {
                    "覆盖"
                };
                self.label("FileHint", &format!("已按「{how}」重新开始传输"))?;
            }
            Err(err) => {
                let file_name = args.src.rsplit(['/', '\\']).next().unwrap_or("file");
                self.on_file_start_err(err, args.clone(), file_name, "重试");
            }
        }
        self.transfers_dirty = true;
        Ok(())
    }

    /// 会话切换 / 断开：冲突队列、乱序对账与占位隐藏全部作废（#38）。
    pub(crate) fn reset_transfer_conflict_state(&mut self) {
        self.conflict_intake.reset();
        self.conflict_queue.clear();
        self.transfer_suppressed.clear();
        self.transfer_row_cache.clear();
    }

    /// 上传：文件选择对话框 → 远端 home。
    ///
    /// 默认冲突策略 `Fail`（严禁静默覆盖）：同名冲突弹确认框（同步拒收或
    /// 传输中的异步终态都会走到，见 `drain_file_events` 的乱序对账）。
    pub(crate) fn on_file_upload_pick(&mut self) -> Result<()> {
        let Some(path) = crate::ui::dialogs::pick_file() else {
            return Ok(());
        };
        let Some(active) = self.session.as_ref() else {
            return Ok(());
        };
        let file_name = path
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("file")
            .to_string();
        let args = crate::biz::file_transfer::FileRequestArgs {
            upload: true,
            src: path.clone(),
            dst_dir: "~".to_string(),
        };
        match active
            .handle
            .tools()
            .file_upload_with_policy_typed(&path, "~", ConflictPolicy::Fail)
        {
            Ok(id) => self.on_file_start_ok(id, args, &file_name, "已开始上传"),
            Err(err) => self.on_file_start_err(err, args, &file_name, "上传"),
        }
        Ok(())
    }

    /// 启动成功：登记请求参数（冲突重试要用），乱序到达的冲突终态此时补齐入队。
    fn on_file_start_ok(
        &mut self,
        id: u64,
        args: crate::biz::file_transfer::FileRequestArgs,
        file_name: &str,
        started_text: &str,
    ) {
        let resolved = self.conflict_intake.on_started(id, args);
        let conflicted = !resolved.is_empty();
        for conflict in resolved {
            self.enqueue_file_conflict(conflict);
        }
        // 乱序对账：终态早于启动返回时这里已经入队，不再报「已开始」
        if conflicted {
            let _ = self.label(
                "FileHint",
                &format!("{started_text}遇到同名文件冲突，请确认处理方式"),
            );
        } else {
            let _ = self.label("FileHint", &format!("{started_text}：{file_name}"));
        }
        self.transfers_dirty = true;
    }

    /// 启动失败：权限拒绝严格优先，冲突入队弹确认框，其余按普通失败呈现。
    fn on_file_start_err(
        &mut self,
        err: ToolClientError,
        args: crate::biz::file_transfer::FileRequestArgs,
        file_name: &str,
        direction: &str,
    ) {
        match crate::biz::file_transfer::classify_start_error(&err, self.allow_file_transfer) {
            Ok(crate::biz::file_transfer::FileConflictKind::Conflict { detail }) => {
                let conflict = self
                    .conflict_intake
                    .build_sync_reject(args, file_name, detail);
                self.enqueue_file_conflict(conflict);
                let _ = self.show_next_file_conflict();
            }
            Ok(crate::biz::file_transfer::FileConflictKind::Exhausted) => {
                let _ = self.label(
                    "FileHint",
                    &format!("{direction}失败：自动重命名尝试次数已达上限（目标位置同名文件过多）"),
                );
            }
            Err(msg) => {
                let _ = self.label("FileHint", &format!("{direction}失败：{msg}"));
            }
        }
    }

    /// 下载第一步：弹出输入浮层（远端路径）。
    pub(crate) fn on_file_download_pick(&mut self) -> Result<()> {
        self.release_pressed_input();
        self.prompt_pending = 1;
        self.label("PromptTitle", "输入远端文件完整路径")?;
        if let Some(box_) = self.find_opt::<TextBox>("PromptInput") {
            let _ = box_.SetText(HSTRING::new());
        }
        self.set_visible("PromptOverlay", true)
    }

    /// 提示浮层确认（prompt_pending 决定后续动作）。
    pub(crate) fn on_prompt_ok(&mut self) -> Result<()> {
        let value = self
            .find_opt::<TextBox>("PromptInput")
            .and_then(|b| b.Text().ok())
            .map(|t| t.to_string())
            .unwrap_or_default();
        self.set_visible("PromptOverlay", false)?;
        let pending = std::mem::replace(&mut self.prompt_pending, 0);
        if pending != 1 || value.trim().is_empty() {
            return Ok(());
        }
        let remote = value.trim().to_string();
        let Some(active) = self.session.as_ref() else {
            return Ok(());
        };
        let configured_dir = self
            .prefs
            .lock()
            .unwrap()
            .resolved_file_transfer_dir()
            .to_string_lossy()
            .trim()
            .to_string();
        let local_dir = if configured_dir.is_empty() {
            std::env::var("USERPROFILE")
                .map(|home| format!("{home}\\Downloads"))
                .unwrap_or_else(|_| ".".to_string())
        } else {
            configured_dir
        };
        let args = crate::biz::file_transfer::FileRequestArgs {
            upload: false,
            src: remote,
            dst_dir: local_dir.clone(),
        };
        let file_name = args
            .src
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("file")
            .to_string();
        match active.handle.tools().file_download_with_policy_typed(
            &args.src,
            &local_dir,
            ConflictPolicy::Fail,
        ) {
            Ok(id) => self.on_file_start_ok(id, args, &file_name, "已开始下载，保存到指定目录"),
            Err(err) => self.on_file_start_err(err, args, &file_name, "下载"),
        }
        Ok(())
    }

    pub(crate) fn on_prompt_cancel(&mut self) -> Result<()> {
        self.prompt_pending = 0;
        self.set_visible("PromptOverlay", false)
    }

    pub(crate) fn on_transfer_cancel(&mut self, id: u64) -> Result<()> {
        if let Some(active) = self.session.as_ref() {
            let _ = active.handle.tools().file_cancel(id);
        }
        Ok(())
    }

    /// 端口映射添加（表单校验走 core）。
    pub(crate) fn on_portmap_add(&mut self) -> Result<()> {
        let text = |name: &str| -> String {
            self.find_opt::<TextBox>(name)
                .and_then(|b| b.Text().ok())
                .map(|t| t.to_string())
                .unwrap_or_default()
        };
        let name = text("PortmapName");
        let local = text("PortmapLocalPort");
        let addr = text("PortmapTargetAddr");
        let target = text("PortmapTargetPort");
        let parsed = (|| -> std::result::Result<(u16, String, u16), String> {
            let local: u16 = local
                .trim()
                .parse()
                .map_err(|_| "本地端口非法".to_string())?;
            let target: u16 = target
                .trim()
                .parse()
                .map_err(|_| "目标端口非法".to_string())?;
            let addr = if addr.trim().is_empty() {
                "127.0.0.1".to_string()
            } else {
                addr.trim().to_string()
            };
            Ok((local, addr, target))
        })();
        let Some(active) = self.session.as_ref() else {
            return Ok(());
        };
        match parsed.and_then(|(local, addr, target)| {
            let name = if name.trim().is_empty() {
                format!("rule-{local}")
            } else {
                name
            };
            active
                .handle
                .tools()
                .portmap_add_with_enabled(name, local, addr, target, true)
                .map(|(_, all)| all)
        }) {
            Ok(all) => {
                self.portmaps = all;
                self.label("PortmapError", "")?;
                self.render_portmaps()?;
            }
            Err(err) => {
                self.label("PortmapError", &err)?;
            }
        }
        Ok(())
    }

    pub(crate) fn on_portmap_rule(&mut self, id: u64, op: u8) -> Result<()> {
        let Some(active) = self.session.as_ref() else {
            return Ok(());
        };
        let tools = active.handle.tools();
        let outcome = match op {
            0 => tools.portmap_delete(id),
            1 => tools.portmap_toggle(id, true).map(|(_, all)| all),
            2 => tools.portmap_toggle(id, false).map(|(_, all)| all),
            _ => Ok(Vec::new()),
        };
        match outcome {
            Ok(all) => {
                self.portmaps = all;
                self.render_portmaps()?;
            }
            Err(err) => {
                self.label("PortmapError", &err)?;
            }
        }
        Ok(())
    }

    /// 传输队列：每条一张卡片（方向 / 文件名 / 进度 / 状态），传输中的可以取消。
    ///
    /// 行元素按任务 ID 缓存：id 序列没变时只原地更新进度 / 状态 / 终态文件名
    /// （`AutoRename` 完成后 core 会把 `name` 回写成实际落盘名），不整表重建
    /// ——高频进度下重建会让取消按钮的点击丢失。
    pub(crate) fn render_transfers(&mut self) -> Result<()> {
        let Some(panel) = self.find_opt::<StackPanel>("TransferList") else {
            return Ok(());
        };
        let children = panel_children(&panel)?;
        let mut items: Vec<rc_tools::file_transfer::TransferItem> =
            if let Some(active) = self.session.as_ref() {
                active.handle.tools().file_list_transfers()
            } else {
                self.transfers.clone()
            };
        items.retain(|i| !self.transfer_suppressed.contains(&i.id));
        items.reverse();
        items.truncate(30);

        let same_rows = items.len() == self.transfer_row_cache.len()
            && items
                .iter()
                .zip(&self.transfer_row_cache)
                .all(|(item, (id, _))| item.id == *id);
        if !same_rows {
            children.Clear()?;
            self.transfer_row_cache.clear();
            if items.is_empty() {
                children.Append(&as_ui_element(&widgets::empty_hint(
                    "还没有传输任务",
                    "用面板右上角的 ↑ 上传文件、↓ 下载远端文件",
                )?)?)?;
                return Ok(());
            }
            for item in &items {
                let (row, cancel) = Self::build_transfer_row(item)?;
                if let Some(cancel) = cancel {
                    let sender = self.sender();
                    let id = item.id;
                    cancel.Click(RoutedEventHandler::new(move |_, _| {
                        sender.send(Event::Click(Action::TransferCancel(id)));
                        Ok(())
                    }))?;
                }
                children.Append(&as_ui_element(&row)?)?;
                self.transfer_row_cache
                    .push((item.id, row.clone().cast::<FrameworkElement>()?));
            }
            return Ok(());
        }
        for (item, (_, row)) in items.iter().zip(&self.transfer_row_cache) {
            let (state, status, percent) = transfer_row_visual(item);
            widgets::fill_transfer_row(row, &item.name, &status, percent, state)?;
        }
        Ok(())
    }

    /// 装配一条传输行（增量渲染的重建路径；取消按钮由调用方接线）。
    fn build_transfer_row(
        item: &rc_tools::file_transfer::TransferItem,
    ) -> Result<(
        FrameworkElement,
        Option<windows::UI::Xaml::Controls::Primitives::ButtonBase>,
    )> {
        let upload = matches!(item.direction, TransferDirection::Upload);
        let (state, status, percent) = transfer_row_visual(item);
        widgets::transfer_row(upload, &item.name, &status, percent, state)
    }

    /// 端口映射列表：每条一张卡片（名称 / 目标 / 收发量 / 状态），可暂停 / 启用、删除。
    pub(crate) fn render_portmaps(&mut self) -> Result<()> {
        let Some(panel) = self.find_opt::<StackPanel>("PortmapList") else {
            return Ok(());
        };
        let children = panel_children(&panel)?;
        children.Clear()?;
        let rules = if let Some(active) = self.session.as_ref() {
            active.handle.tools().portmap_list()
        } else {
            Vec::new()
        };
        if rules.is_empty() {
            children.Append(&as_ui_element(&widgets::empty_hint(
                "还没有映射规则",
                "填好上面的表单，点「添加映射」",
            )?)?)?;
            return Ok(());
        }
        for rule in &rules {
            let name = if rule.name.trim().is_empty() {
                format!("本地端口 {}", rule.local_port)
            } else {
                rule.name.clone()
            };
            let endpoint = rc_client_core::server_config::format_host_port(
                &rule.target_addr,
                rule.target_port,
            );
            let detail = format!(
                "{} · 收 {} · 发 {}",
                endpoint,
                fmt_bytes(rule.bytes_rx),
                fmt_bytes(rule.bytes_tx)
            );
            let state = if !rule.enabled {
                widgets::PortRowState::Paused
            } else {
                match rule.status {
                    PortMapStatus::Fail => widgets::PortRowState::Failed,
                    PortMapStatus::Ok | PortMapStatus::Pending => widgets::PortRowState::Running,
                }
            };
            let (row, toggle, delete) = widgets::portmap_row(&name, &detail, state)?;
            {
                // 没启用就是「启用」，否则是「暂停」
                let sender = self.sender();
                let (id, enable) = (rule.id, !rule.enabled);
                toggle.Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::PortmapRule(
                        id,
                        if enable { 1 } else { 2 },
                    )));
                    Ok(())
                }))?;
            }
            {
                let sender = self.sender();
                let id = rule.id;
                delete.Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::PortmapRule(id, 0)));
                    Ok(())
                }))?;
            }
            children.Append(&as_ui_element(&row)?)?;
        }
        Ok(())
    }

    /// 本 tick 末统一渲染工具面板（脏标志驱动）。
    pub(crate) fn finish_tools_render(&mut self) -> Result<()> {
        if self.tool_tab == 0 {
            self.terminal_tick()?;
        }
        if self.transfers_dirty {
            self.transfers_dirty = false;
            if self.tool_tab == 1 {
                self.render_transfers()?;
            }
        }
        Ok(())
    }

    /// 会话结束清理（清空终端 / 传输状态）。
    pub(crate) fn reset_tools_state(&mut self) {
        self.terminal.reset();
        self.terminal_view.invalidate();
        self.terminal_id = None;
        self.terminal_allowed = true;
        self.tool_perms = rc_session::proto::ToolPermissions::default();
        self.tool_denied_notes = [None, None];
        self.terminal_lock = Default::default();
        self.terminal_lock_username = None;
        self.terminal_dirty = true;
        self.transfers.clear();
        self.transfers_dirty = true;
        self.reset_transfer_conflict_state();
        if self.session_host.is_some() {
            let _ = self.sync_terminal_lock();
            let _ = self.set_terminal_hint("");
        }
    }
}

/// 字节数人类可读。
/// 一条传输行的状态徽章、说明文字与进度百分比。
fn transfer_row_visual(
    item: &rc_tools::file_transfer::TransferItem,
) -> (widgets::TransferRowState, String, f64) {
    let percent = if item.total_bytes > 0 {
        (item.done_bytes as f64 / item.total_bytes as f64 * 100.0)
            .round()
            .clamp(0.0, 100.0)
    } else if item.status == TransferStatus::Done {
        100.0
    } else {
        0.0
    };
    let (state, status) = match item.status {
        TransferStatus::Active => (
            widgets::TransferRowState::Active,
            format!(
                "传输中 · {} / {}",
                fmt_bytes(item.done_bytes),
                fmt_bytes(item.total_bytes)
            ),
        ),
        TransferStatus::Done => (
            widgets::TransferRowState::Done,
            format!(
                "已完成 · {}",
                fmt_bytes(item.done_bytes.max(item.total_bytes))
            ),
        ),
        TransferStatus::Failed => (
            widgets::TransferRowState::Failed,
            format!(
                "失败 · {}",
                item.error.clone().unwrap_or_else(|| "未知原因".to_string())
            ),
        ),
        TransferStatus::Cancelled => (
            widgets::TransferRowState::Cancelled,
            format!("已取消 · {}", fmt_bytes(item.done_bytes)),
        ),
    };
    (state, status, percent)
}

fn fmt_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = bytes as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < 3 {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

/// 工具面板里受对端权限约束的两个通道（终端另有一套状态：`terminal_allowed`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolChannel {
    File,
    Portmap,
}

/// 这个通道现在用不了的原因；能用返回 `None`。
///
/// 权限以对端通告为准；仅观看模式下即使对端允许也不给用（控制端自己的约束）。
fn tool_denied_reason(
    perms: &rc_session::proto::ToolPermissions,
    watch_only: bool,
    channel: ToolChannel,
) -> Option<String> {
    match channel {
        ToolChannel::File if !perms.allow_file_transfer => Some("对方不允许文件互传".to_string()),
        ToolChannel::Portmap if !perms.allow_port_map => Some("对方不允许使用端口映射".to_string()),
        ToolChannel::File if watch_only => Some("仅观看模式下不能传输文件".to_string()),
        ToolChannel::Portmap if watch_only => Some("仅观看模式下不能添加端口映射".to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tool_permission_tests {
    use super::{tool_denied_reason, ToolChannel};
    use rc_session::proto::ToolPermissions;

    #[test]
    fn everything_is_allowed_by_default() {
        let perms = ToolPermissions::default();
        assert_eq!(tool_denied_reason(&perms, false, ToolChannel::File), None);
        assert_eq!(
            tool_denied_reason(&perms, false, ToolChannel::Portmap),
            None
        );
    }

    #[test]
    fn peer_denials_win_over_watch_only_wording() {
        let perms = ToolPermissions {
            allow_file_transfer: false,
            allow_port_map: false,
            allow_terminal: true,
        };
        assert_eq!(
            tool_denied_reason(&perms, false, ToolChannel::File).as_deref(),
            Some("对方不允许文件互传")
        );
        assert_eq!(
            tool_denied_reason(&perms, true, ToolChannel::File).as_deref(),
            Some("对方不允许文件互传"),
            "对端明确拒绝时，说法以对端为准"
        );
        assert_eq!(
            tool_denied_reason(&perms, false, ToolChannel::Portmap).as_deref(),
            Some("对方不允许使用端口映射")
        );
    }

    #[test]
    fn watch_only_blocks_both_even_when_the_peer_allows() {
        let perms = ToolPermissions::default();
        assert_eq!(
            tool_denied_reason(&perms, true, ToolChannel::File).as_deref(),
            Some("仅观看模式下不能传输文件")
        );
        assert_eq!(
            tool_denied_reason(&perms, true, ToolChannel::Portmap).as_deref(),
            Some("仅观看模式下不能添加端口映射")
        );
    }
}
