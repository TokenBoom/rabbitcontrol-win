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
    /// 工具面板显隐切换（仅包含文件传输 / 端口映射；终端位于独立窗口）。
    pub(crate) fn on_tool_toggle(&mut self) -> Result<()> {
        if self.session_host.is_none() {
            return Ok(());
        }
        self.tool_panel_visible = !self.tool_panel_visible;
        self.set_visible("ToolPanel", self.tool_panel_visible)?;
        self.set_visible("ToolSplitter", self.tool_panel_visible)?;
        self.set_checked_named("ToolToggle", self.tool_panel_visible)?;
        if self.tool_panel_visible {
            if self.tool_tab == 0 {
                self.tool_tab = 1;
            }
            self.apply_tool_width()?;
            self.sync_tool_actions()?;
            self.play_storyboard("PanelIn")?;
            if self.tool_tab == 1 {
                self.maybe_fetch_initial_remote_dir();
                self.render_remote_dir()?;
                self.render_transfers()?;
            } else {
                self.render_portmaps()?;
            }
        }
        Ok(())
    }

    /// 工具 tab 切换（0 路由至独立终端窗口；1 文件 / 2 端口映射）。
    pub(crate) fn on_tool_tab(&mut self, tab: u8) -> Result<()> {
        if tab == 0 {
            return self.open_terminal_for_current_session();
        }
        if self.session_host.is_none() {
            return Ok(());
        }
        let previous = self.tool_tab;
        self.tool_tab = tab;
        self.set_visible("FilesPane", tab == 1)?;
        self.set_visible("PortmapPane", tab == 2)?;
        self.set_checked_named("ToolTabFiles", tab == 1)?;
        self.set_checked_named("ToolTabPortmap", tab == 2)?;
        self.apply_tool_width()?;
        self.sync_tool_actions()?;
        if previous != tab {
            self.play_storyboard("PaneIn")?;
        }
        match tab {
            1 => {
                self.maybe_fetch_initial_remote_dir();
                self.render_remote_dir()?;
                self.render_transfers()?;
            }
            _ => self.render_portmaps()?,
        }
        Ok(())
    }

    /// 面板头部右侧的操作只留当前 tab 用得上的那几个（文件：新建/↑/↓）。
    pub(crate) fn sync_tool_actions(&mut self) -> Result<()> {
        if self.session_host.is_none() {
            return Ok(());
        }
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
        let can_files = self.can_operate_remote_files();
        let can_portmaps = self.can_operate_portmaps();
        for name in [
            "FileUploadPick",
            "FileDownloadPick",
            "FileMkdirBtn",
            "FileDirRefreshBtn",
        ] {
            self.set_enabled(name, can_files)?;
        }
        self.set_enabled("FileClearFinishedBtn", file.is_none())?;
        let has_parent =
            super::tools_files::parent_remote_path(&self.file_browser.current_path).is_some();
        self.set_enabled("FileDirUpBtn", can_files && has_parent)?;
        for name in [
            "PortmapAdd",
            "PortmapName",
            "PortmapLocalPort",
            "PortmapTargetAddr",
            "PortmapTargetPort",
        ] {
            self.set_enabled(name, can_portmaps)?;
        }
        self.file_browser.dirty = true;
        if self.tool_tab == 2 {
            let _ = self.render_portmaps();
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
                self.file_browser.clear_transient_interactions();
                if self.session_host.is_some() {
                    let _ = self.set_visible("PromptOverlay", false);
                    let _ = self.set_visible("FileDeleteConfirmBar", false);
                }
                0
            }
            rc_session::proto::TOOL_CHANNEL_PORTMAP => {
                self.tool_perms.allow_port_map = false;
                self.portmaps.clear();
                self.portmaps_restored_session_gen = None;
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
            if self.tool_panel_visible && self.tool_tab == 1 {
                self.maybe_fetch_initial_remote_dir();
            }
        } else {
            self.file_browser.clear_transient_interactions();
            if self.session_host.is_some() {
                let _ = self.set_visible("PromptOverlay", false);
                let _ = self.set_visible("FileDeleteConfirmBar", false);
            }
        }
        if perms.allow_port_map {
            self.tool_denied_notes[1] = None;
            self.try_restore_saved_portmaps();
        } else {
            self.portmaps.clear();
            self.portmaps_restored_session_gen = None;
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
        if self.session_host.is_none() {
            return Ok(());
        }
        if self.tool_tab == tab {
            self.set_checked_named(
                match tab {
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
        if self.session_host.is_none() {
            return Ok(());
        }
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
            let mut need_dir_refresh = false;
            for ev in crate::biz::file_transfer::coalesce_file_events(events) {
                use rc_tools::file_transfer::FileEvent;
                let FileEvent::TransferUpdated(item) = ev else {
                    if self.handle_remote_file_browser_event(ev)? {
                        need_dir_refresh = true;
                    }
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
            if need_dir_refresh {
                let _ = self.refresh_remote_dir_silent();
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

    /// 上传：文件选择对话框 → 当前浏览远端目录（未浏览时回落 `"~"`）。
    ///
    /// 默认冲突策略 `Fail`（严禁静默覆盖）：同名冲突弹确认框（同步拒收或
    /// 传输中的异步终态都会走到，见 `drain_file_events` 的乱序对账）。
    pub(crate) fn on_file_upload_pick(&mut self) -> Result<()> {
        if !self.can_operate_remote_files() {
            return Ok(());
        }
        let Some(path) = crate::ui::dialogs::pick_file() else {
            return Ok(());
        };
        let Some(active) = self.session.as_ref() else {
            return Ok(());
        };
        let remote_dir =
            super::tools_files::effective_upload_remote_dir(&self.file_browser.current_path);
        let file_name = path
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("file")
            .to_string();
        let args = crate::biz::file_transfer::FileRequestArgs {
            upload: true,
            src: path.clone(),
            dst_dir: remote_dir.clone(),
        };
        match active.handle.tools().file_upload_with_policy_typed(
            &path,
            &remote_dir,
            ConflictPolicy::Fail,
        ) {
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

    /// 按远端路径发起下载（供目录点击下载与手动输入路径下载共用）。
    pub(crate) fn start_remote_file_download(&mut self, remote_path: String) -> Result<()> {
        if !self.can_operate_remote_files() || remote_path.trim().is_empty() {
            return Ok(());
        }
        let Some(active) = self.session.as_ref() else {
            return Ok(());
        };
        let configured_dir = self
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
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
            src: remote_path.trim().to_string(),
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

    /// 手动按路径下载：弹出输入浮层（作为目录点击下载之外的兼容兜底）。
    pub(crate) fn on_file_download_pick(&mut self) -> Result<()> {
        if !self.can_operate_remote_files() {
            return Ok(());
        }
        self.release_pressed_input();
        self.file_browser.prompt_mode = super::tools_files::FilePromptMode::DownloadPath;
        self.label("PromptTitle", "输入远端文件完整路径")?;
        if let Some(box_) = self.find_opt::<TextBox>("PromptInput") {
            let _ = box_.SetText(HSTRING::new());
        }
        self.set_visible("PromptOverlay", true)
    }

    /// 提示浮层确认（按 `FilePromptMode` 分派下载 / 新建目录 / 重命名）。
    pub(crate) fn on_prompt_ok(&mut self) -> Result<()> {
        let value = self
            .find_opt::<TextBox>("PromptInput")
            .and_then(|b| b.Text().ok())
            .map(|t| t.to_string())
            .unwrap_or_default();
        self.set_visible("PromptOverlay", false)?;
        let mode = std::mem::take(&mut self.file_browser.prompt_mode);
        if !self.can_operate_remote_files() {
            return Ok(());
        }
        match mode {
            super::tools_files::FilePromptMode::None => Ok(()),
            super::tools_files::FilePromptMode::DownloadPath => {
                if value.trim().is_empty() {
                    return Ok(());
                }
                self.start_remote_file_download(value.trim().to_string())
            }
            super::tools_files::FilePromptMode::Mkdir { parent_dir } => {
                let name = match super::tools_files::validate_remote_entry_name(&value) {
                    Ok(n) => n,
                    Err(msg) => {
                        self.label("FileHint", &format!("新建目录失败：{msg}"))?;
                        return Ok(());
                    }
                };
                let Some(active) = self.session.as_ref() else {
                    return Ok(());
                };
                match active.handle.tools().file_mkdir_remote(parent_dir, name) {
                    Ok(()) => self.label("FileHint", "正在创建远端目录…"),
                    Err(err) => self.label("FileHint", &format!("新建目录失败：{err}")),
                }
            }
            super::tools_files::FilePromptMode::Rename { path } => {
                let new_name = match super::tools_files::validate_remote_entry_name(&value) {
                    Ok(n) => n,
                    Err(msg) => {
                        self.label("FileHint", &format!("重命名失败：{msg}"))?;
                        return Ok(());
                    }
                };
                let Some(active) = self.session.as_ref() else {
                    return Ok(());
                };
                match active.handle.tools().file_rename_remote(path, new_name) {
                    Ok(()) => self.label("FileHint", "正在重命名…"),
                    Err(err) => self.label("FileHint", &format!("重命名失败：{err}")),
                }
            }
        }
    }

    pub(crate) fn on_prompt_cancel(&mut self) -> Result<()> {
        self.file_browser.prompt_mode = super::tools_files::FilePromptMode::None;
        self.set_visible("PromptOverlay", false)
    }

    pub(crate) fn on_transfer_cancel(&mut self, id: u64) -> Result<()> {
        if let Some(active) = self.session.as_ref() {
            let _ = active.handle.tools().file_cancel(id);
        }
        Ok(())
    }

    /// 传输队列：每条一张卡片（方向 / 文件名 / 进度 / 状态），传输中的可以取消。
    ///
    /// 行元素按任务 ID 缓存：id 序列没变时只原地更新进度 / 状态 / 终态文件名
    /// （`AutoRename` 完成后 core 会把 `name` 回写成实际落盘名），不整表重建
    /// ——高频进度下重建会让取消按钮的点击丢失。
    pub(crate) fn render_transfers(&mut self) -> Result<()> {
        self.transfers_dirty = false;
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

        let same_rows = !items.is_empty()
            && items.len() == self.transfer_row_cache.len()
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

    /// 本 tick 末统一渲染工具面板（远端目录 + 文件传输；独立终端由 `terminal_tick` 单独驱动）。
    pub(crate) fn finish_tools_render(&mut self) -> Result<()> {
        if self.file_browser.dirty {
            self.file_browser.dirty = false;
            if self.session_host.is_some() && self.tool_tab == 1 {
                self.render_remote_dir()?;
            }
        }
        if self.transfers_dirty {
            self.transfers_dirty = false;
            if self.session_host.is_some() && self.tool_tab == 1 {
                self.render_transfers()?;
            }
        }
        Ok(())
    }

    /// 切换目标 / 新建拨号 / 取消连接时清理工具面板（文件浏览、提示浮层、删除确认、传输队列、端口映射与权限），
    /// 严防上一会话的待确认路径或权限串入下一会话（独立终端由 `reset_terminal_for_new_connect` 单独管理）。
    pub(crate) fn reset_tool_panels_for_session_change(&mut self) {
        self.tool_perms = rc_session::proto::ToolPermissions::default();
        self.tool_denied_notes = [None, None];
        self.transfers.clear();
        self.transfers_dirty = true;
        self.file_browser.reset();
        self.portmaps.clear();
        self.portmaps_restored_session_gen = None;
        self.reset_transfer_conflict_state();
        if self.session_host.is_some() {
            let _ = self.set_visible("PromptOverlay", false);
            let _ = self.set_visible("FileDeleteConfirmBar", false);
            let _ = self.label("FileHint", "");
            let _ = self.label("PortmapError", "");
            let _ = self.sync_tool_actions();
            let _ = self.render_remote_dir();
            let _ = self.render_transfers();
            if self.tool_tab != 2 {
                let _ = self.render_portmaps();
            }
        }
    }

    /// 内部断线自动重连开始时清理在途目录请求与待确认浮层（防 `loading` 卡死与断线期误确认），
    /// 并允许重连协商完成后重新校验端口映射恢复。
    pub(crate) fn on_tools_reconnecting(&mut self) {
        self.file_browser.clear_transient_interactions();
        self.portmaps_restored_session_gen = None;
        if self.session_host.is_some() {
            let _ = self.set_visible("PromptOverlay", false);
            let _ = self.set_visible("FileDeleteConfirmBar", false);
        }
    }

    /// 会话结束清理（清空传输、远端目录与端口映射状态；若独立终端窗口仍开着则保留其输出与断线提示）。
    pub(crate) fn reset_tools_state(&mut self) {
        self.terminal_allowed = true;
        self.term.input_queue.clear(None);
        if self.term.host.is_none() {
            self.terminal.reset();
            self.terminal_view.invalidate();
            self.term.manager.reset_for_new_target();
            self.term.lock.reset_for_session(String::new());
            self.term.fonts.reset_remote_for_session();
            self.terminal_dirty = true;
        }
        self.reset_tool_panels_for_session_change();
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

pub(crate) fn fmt_bytes(bytes: u64) -> String {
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
