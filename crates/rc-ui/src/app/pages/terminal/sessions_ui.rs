//! W3 终端双视图 UI 渲染：列表卡片、实况顶栏、重命名弹窗、「…」菜单、断线浮层与 Toast。

use rc_client_core::session_bridge::ToolClientError;
use rc_tools::terminal::MAX_CONCURRENT_TERMINALS;
use windows::core::{Interface, Result, HSTRING};
use windows::UI::Text::FontWeights;
use windows::UI::Xaml::Controls::Primitives::ButtonBase;
use windows::UI::Xaml::Controls::{
    Border, Button, ColumnDefinition, ContentControl, Control, Grid, Orientation, Panel,
    StackPanel, TextBlock, TextBox,
};
use windows::UI::Xaml::Shapes::Shape;
use windows::UI::Xaml::{
    CornerRadius, FocusState, FrameworkElement, GridLength, GridUnitType, HorizontalAlignment,
    RoutedEventHandler, TextTrimming, Thickness, VerticalAlignment,
};

use crate::app::actions::{Action, Event};
use crate::app::{as_ui_element, panel_children, App};
use crate::biz::terminal_manager::{TerminalAction, TerminalViewMode};
use crate::ui::widgets;

const TERM_TOAST_TICKS: u64 = 80;

impl App {
    /// 执行 `TerminalManager` 产出的全部副作用指令（带失败回滚防止卡死）。
    pub(crate) fn apply_terminal_actions(&mut self, actions: Vec<TerminalAction>) -> Result<()> {
        for action in actions {
            match action {
                TerminalAction::List => {
                    if let Some(active) = self.session.as_ref() {
                        if active.handle.is_running() {
                            let _ = active.handle.tools().terminal_list();
                        }
                    }
                }
                TerminalAction::Open {
                    cols,
                    rows,
                    name,
                    attach,
                } => {
                    let res = self
                        .session
                        .as_ref()
                        .ok_or_else(|| "当前无活跃连接".to_string())
                        .and_then(|active| {
                            active
                                .handle
                                .tools()
                                .terminal_open_with_options(cols, rows, name, attach)
                                .map(|_| ())
                        });
                    if let Err(err) = res {
                        let rollback = if attach {
                            self.term.manager.on_create_and_attach_send_err(&err)
                        } else {
                            self.term.manager.on_create_background_send_err(&err)
                        };
                        self.apply_terminal_actions(rollback)?;
                    }
                }
                TerminalAction::Attach {
                    term_id,
                    cols,
                    rows,
                } => {
                    let attach_seq = self.term.manager.attach_seq;
                    let res = self
                        .session
                        .as_ref()
                        .ok_or_else(|| "当前无活跃连接".to_string())
                        .and_then(|active| {
                            active
                                .handle
                                .tools()
                                .terminal_attach_typed(term_id, cols, rows)
                                .map_err(|e| match e {
                                    ToolClientError::QueueFull { .. } => {
                                        "发送队列繁忙，请稍后重试".to_string()
                                    }
                                    other => other.to_string(),
                                })
                        });
                    if let Err(err) = res {
                        let ready = self.is_terminal_session_ready();
                        let rollback = self
                            .term
                            .manager
                            .on_attach_send_err(attach_seq, term_id, &err, ready);
                        self.apply_terminal_actions(rollback)?;
                    }
                }
                TerminalAction::Detach(term_id) => {
                    if let Some(active) = self.session.as_ref() {
                        if active.handle.is_running() {
                            let _ = active.handle.tools().terminal_detach(term_id);
                        }
                    }
                }
                TerminalAction::Rename { term_id, name } => {
                    let res = self
                        .session
                        .as_ref()
                        .ok_or_else(|| "当前无活跃连接".to_string())
                        .and_then(|active| active.handle.tools().terminal_rename(term_id, &name));
                    if let Err(err) = res {
                        let rollback = self.term.manager.on_rename_send_err(&err);
                        self.apply_terminal_actions(rollback)?;
                    }
                }
                TerminalAction::Close(term_id) => {
                    if let Some(active) = self.session.as_ref() {
                        if let Err(err) = active.handle.tools().terminal_close(term_id) {
                            let _ = self.show_terminal_toast(&format!("终止终端失败：{err}"));
                        }
                    }
                }
                TerminalAction::Resize {
                    term_id,
                    cols,
                    rows,
                } => {
                    if let Some(active) = self.session.as_ref() {
                        if active.handle.is_running() {
                            let _ = active.handle.tools().terminal_resize(term_id, cols, rows);
                        }
                    }
                }
                TerminalAction::ResetScreen => {
                    self.terminal.reset();
                    self.terminal_view.invalidate();
                    self.terminal_dirty = true;
                }
                TerminalAction::FocusTerminal => {
                    let _ = self.focus_terminal();
                }
                TerminalAction::ClearInputQueue(target) => {
                    self.term.input_queue.clear(target);
                }
                TerminalAction::FeedOutput(bytes) => {
                    self.terminal.feed_output(&bytes);
                    self.terminal_blink.touch(self.tick);
                    self.terminal_dirty = true;
                }
                TerminalAction::WriteSystemNotice(line) => {
                    let styled = format!("\r\n\x1b[90m{line}\x1b[0m\r\n");
                    self.terminal.feed_output(styled.as_bytes());
                    self.terminal_dirty = true;
                }
                TerminalAction::Toast(msg) => {
                    let _ = self.show_terminal_toast(&msg);
                }
                TerminalAction::ShowNotice {
                    message,
                    allow_reconnect,
                } => {
                    let _ = self.term_label("TermWinNoticeText", &message);
                    let _ = self.term_set_visible("TermWinNoticeReconnectBtn", allow_reconnect);
                    let _ = self.term_set_visible("TermWinNoticeOverlay", true);
                }
                TerminalAction::HideNotice => {
                    let _ = self.term_set_visible("TermWinNoticeOverlay", false);
                }
                TerminalAction::CloseRenameModal => {
                    let _ = self.close_terminal_rename_modal();
                }
                TerminalAction::SetRenameError(err) => {
                    let _ = self.term_label("TermWinRenameError", &err);
                    let _ = self.term_set_visible("TermWinRenameError", !err.is_empty());
                }
                TerminalAction::CloseMoreMenu => {
                    let _ = self.dismiss_terminal_more_menu();
                }
            }
        }
        Ok(())
    }

    /// 同步整个独立终端窗口的双视图、顶栏、列表卡片与非锁定控件禁用态。
    pub(crate) fn sync_terminal_window_ui(&mut self) -> Result<()> {
        if self.term.host.is_none() {
            return Ok(());
        }
        let is_live = self.term.manager.view_mode == TerminalViewMode::Live;
        let running = self.session.as_ref().is_some_and(|s| s.handle.is_running());
        let locked = running && self.term.lock.is_blocking();
        let headless = self.session_host.is_none() && running;

        self.term_set_visible("TermWinListView", !is_live)?;
        self.term_set_visible("TermWinLiveView", is_live)?;
        self.term_set_visible("TermWinBackBtn", is_live && !locked)?;
        self.term_set_visible(
            "TermWinMoreBtn",
            is_live && !locked && self.term.manager.active_term_id.is_some(),
        )?;
        self.term_set_visible("TermWinTimer", is_live && !locked)?;
        self.term_set_visible("TermWinNewLiveBtn", is_live && !locked)?;
        self.term_set_visible("TermWinFontBtn", !locked)?;
        self.term_set_visible("TermWinOpenDesktopBtn", headless && !locked)?;

        if locked && self.term.more_menu_open {
            self.dismiss_terminal_more_menu()?;
        }

        // 顶栏状态点与标题/副标题
        let dot_color = if !running {
            "#EF4444"
        } else if locked {
            "#F59E0B"
        } else if !is_live || self.term.manager.is_active_connected() {
            "#22C55E"
        } else {
            "#F59E0B"
        };
        if let Some(dot) =
            self.term_find_opt::<windows::UI::Xaml::Shapes::Ellipse>("TermWinStatusDot")
        {
            let _ = dot
                .cast::<Shape>()?
                .SetFill(&widgets::solid_brush(dot_color)?);
        }

        let target_name = self
            .session
            .as_ref()
            .map(|s| s.target_name.clone())
            .or_else(|| {
                self.last_connect_target
                    .as_ref()
                    .map(|(id, _)| self.device_name_by_id(id))
            })
            .unwrap_or_else(|| "远程终端".to_string());

        if is_live {
            let active_name = self
                .term
                .manager
                .active_tab()
                .map(|t| t.name.clone())
                .or_else(|| {
                    self.term
                        .manager
                        .active_term_id
                        .and_then(|id| self.term.manager.find_session(id))
                        .map(|s| s.name.clone())
                })
                .unwrap_or_else(|| "正在打开…".to_string());
            self.term_label("TermWinTitle", &active_name)?;
            let sub = self
                .term
                .manager
                .active_term_id
                .and_then(|id| self.term.manager.find_session(id))
                .map(|s| {
                    if !s.cwd.is_empty() {
                        s.cwd.clone()
                    } else if !s.title.is_empty() {
                        s.title.clone()
                    } else {
                        target_name.clone()
                    }
                })
                .unwrap_or_else(|| target_name.clone());
            self.term_label("TermWinSubtitle", &sub)?;
        } else {
            self.term_label("TermWinTitle", &target_name)?;
            let count = self.term.manager.sessions.len();
            self.term_label(
                "TermWinSubtitle",
                if running {
                    if count == 0 {
                        "已连接"
                    } else {
                        "后台会话托管中"
                    }
                } else if self.connect_cancel_flag.is_some()
                    || self.pending_reconnect_tick.is_some()
                {
                    "连接中…"
                } else {
                    "已断开"
                },
            )?;
        }

        // 断线/禁权提示层同步（运行中若终端被禁权或处于仅观看模式，优先展示禁权且隐藏重连按钮）
        if !self.terminal_allowed && running {
            self.term_label("TermWinNoticeText", "对端未开启远程终端权限，无法使用终端")?;
            self.term_set_visible("TermWinNoticeReconnectBtn", false)?;
            self.term_set_visible("TermWinNoticeOverlay", true)?;
        } else if let Some(msg) = self.term.manager.notice_message.clone() {
            self.term_label("TermWinNoticeText", &msg)?;
            self.term_set_visible(
                "TermWinNoticeReconnectBtn",
                self.term.manager.notice_allow_reconnect,
            )?;
            self.term_set_visible("TermWinNoticeOverlay", true)?;
        } else {
            self.term_set_visible("TermWinNoticeOverlay", false)?;
        }

        // 远程字体回退非阻塞提示条
        if let Some(notice) = self.term.fonts.fallback_notice.clone() {
            self.term_label("TermWinFontFallbackText", &notice)?;
            self.term_set_visible("TermWinFontFallbackBar", true)?;
        } else {
            self.term_set_visible("TermWinFontFallbackBar", false)?;
        }

        self.sync_terminal_topbar_and_list_busy()?;
        self.sync_terminal_maximize_glyph();
        self.render_terminal_session_list()?;
        if is_live {
            self.terminal_dirty = true;
        }
        Ok(())
    }

    /// 轻量刷新顶栏计时器、列表计数与创建按钮可用态（每 tick 脏时调用，不重建整页列表）。
    pub(crate) fn sync_terminal_topbar_and_list_busy(&self) -> Result<()> {
        if self.term.host.is_none() {
            return Ok(());
        }
        self.term_label("TermWinTimer", &self.term.manager.formatted_elapsed())?;
        let count = self.term.manager.sessions.len();
        self.term_label(
            "TermWinListCount",
            &format!("{count} / {MAX_CONCURRENT_TERMINALS}"),
        )?;
        let can_create = self.is_terminal_session_ready()
            && count < MAX_CONCURRENT_TERMINALS
            && !self.term.manager.bg_creating;
        self.term_set_enabled("TermWinListCreateBtn", can_create)?;
        self.term_set_enabled("TermWinEmptyCreateBtn", can_create)?;
        let can_new_live = self.is_terminal_session_ready()
            && count < MAX_CONCURRENT_TERMINALS
            && !self.term.manager.attach_creating;
        self.term_set_enabled("TermWinNewLiveBtn", can_new_live)?;
        self.term_set_enabled("TermWinListRefreshBtn", self.is_terminal_session_ready())?;
        Ok(())
    }

    /// 同步终端窗口最大化/还原按钮图标。
    pub(crate) fn sync_terminal_maximize_glyph(&self) {
        let Some(host) = self.term.host.as_ref() else {
            return;
        };
        let icon = if host.is_maximized() {
            "window-restore"
        } else {
            "window-maximize"
        };
        let _ = crate::ui::icon::set_icon(&host.root, "TermWinMaximizeGlyph", icon);
    }

    /// 渲染终端会话列表视图卡片（最多 8 张卡片，支持点击进入、重命名、终止）。
    fn render_terminal_session_list(&self) -> Result<()> {
        let Some(list_panel) = self.term_find_opt::<StackPanel>("TermWinSessionList") else {
            return Ok(());
        };
        let empty = self.term.manager.sessions.is_empty();
        self.term_set_visible("TermWinListEmpty", empty)?;
        self.term_set_visible("TermWinSessionScroll", !empty)?;

        let children = panel_children(&list_panel)?;
        children.Clear()?;
        if empty {
            return Ok(());
        }

        let events = self.sender();
        for info in &self.term.manager.sessions {
            let card = Border::new()?;
            card.SetBackground(&widgets::solid_brush("#161B22")?)?;
            card.SetBorderBrush(&widgets::solid_brush("#263040")?)?;
            card.SetBorderThickness(Thickness {
                Left: 1.0,
                Top: 1.0,
                Right: 1.0,
                Bottom: 1.0,
            })?;
            card.SetCornerRadius(CornerRadius {
                TopLeft: 10.0,
                TopRight: 10.0,
                BottomRight: 10.0,
                BottomLeft: 10.0,
            })?;
            card.SetPadding(Thickness {
                Left: 14.0,
                Top: 12.0,
                Right: 12.0,
                Bottom: 12.0,
            })?;

            let row = Grid::new()?;
            row.SetColumnSpacing(10.0)?;
            let col0 = ColumnDefinition::new()?;
            col0.SetWidth(GridLength {
                Value: 1.0,
                GridUnitType: GridUnitType::Star,
            })?;
            let col1 = ColumnDefinition::new()?;
            col1.SetWidth(GridLength {
                Value: 1.0,
                GridUnitType: GridUnitType::Auto,
            })?;
            row.ColumnDefinitions()?.Append(&col0)?;
            row.ColumnDefinitions()?.Append(&col1)?;

            // 左侧元信息区
            let meta = StackPanel::new()?;
            meta.SetSpacing(3.0)?;
            let title_row = StackPanel::new()?;
            title_row.SetOrientation(Orientation::Horizontal)?;
            title_row.SetSpacing(8.0)?;

            let name_tb = TextBlock::new()?;
            name_tb.SetText(HSTRING::from(info.name.as_str()))?;
            name_tb.SetFontSize(13.5)?;
            name_tb.SetFontWeight(FontWeights::SemiBold()?)?;
            name_tb.SetForeground(&widgets::solid_brush("#E6EDF3")?)?;
            name_tb.SetTextTrimming(TextTrimming::CharacterEllipsis)?;
            panel_children(&title_row)?.Append(&as_ui_element(&name_tb)?)?;

            let badge = Border::new()?;
            badge.SetCornerRadius(CornerRadius {
                TopLeft: 5.0,
                TopRight: 5.0,
                BottomRight: 5.0,
                BottomLeft: 5.0,
            })?;
            badge.SetPadding(Thickness {
                Left: 6.0,
                Top: 1.0,
                Right: 6.0,
                Bottom: 1.0,
            })?;
            badge.SetBackground(&widgets::solid_brush(if info.attached {
                "#22346CFF"
            } else {
                "#223FB950"
            })?)?;
            let badge_tb = TextBlock::new()?;
            badge_tb.SetText(HSTRING::from(if info.attached {
                "已附着"
            } else {
                "后台运行"
            }))?;
            badge_tb.SetFontSize(11.0)?;
            badge_tb.SetForeground(&widgets::solid_brush(if info.attached {
                "#79C0FF"
            } else {
                "#56D364"
            })?)?;
            badge.SetChild(&as_ui_element(&badge_tb)?)?;
            panel_children(&title_row)?.Append(&as_ui_element(&badge)?)?;

            panel_children(&meta)?.Append(&as_ui_element(&title_row)?)?;

            let sub_text = if !info.cwd.is_empty() && !info.title.is_empty() {
                format!("{} · {}", info.title, info.cwd)
            } else if !info.cwd.is_empty() {
                info.cwd.clone()
            } else if !info.title.is_empty() {
                info.title.clone()
            } else {
                format!("终端 #{} · {}×{}", info.term_id, info.cols, info.rows)
            };
            let sub_tb = TextBlock::new()?;
            sub_tb.SetText(HSTRING::from(sub_text.as_str()))?;
            sub_tb.SetFontSize(11.5)?;
            sub_tb.SetForeground(&widgets::solid_brush("#8B949E")?)?;
            sub_tb.SetTextTrimming(TextTrimming::CharacterEllipsis)?;
            panel_children(&meta)?.Append(&as_ui_element(&sub_tb)?)?;

            let meta_el: FrameworkElement = meta.cast()?;
            Grid::SetColumn(&meta_el, 0)?;
            let row_panel: Panel = row.clone().cast()?;
            row_panel.Children()?.Append(&as_ui_element(&meta_el)?)?;

            // 右侧操作按钮：打开 / 重命名 / 终止
            let btns = StackPanel::new()?;
            btns.SetOrientation(Orientation::Horizontal)?;
            btns.SetSpacing(6.0)?;
            let btns_fe: FrameworkElement = btns.clone().cast()?;
            btns_fe.SetVerticalAlignment(VerticalAlignment::Center)?;

            let tid = info.term_id;
            let open_btn = make_dark_card_button("打开", "#346CFF", "#FFFFFF")?;
            {
                let sender = events.clone();
                let base: ButtonBase = open_btn.clone().cast()?;
                base.Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::TermWinOpenSession(tid)));
                    Ok(())
                }))?;
            }
            panel_children(&btns)?.Append(&as_ui_element(&open_btn)?)?;

            let rename_btn = make_dark_card_button("重命名", "#212835", "#C9D1D9")?;
            {
                let sender = events.clone();
                let base: ButtonBase = rename_btn.clone().cast()?;
                base.Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::TermWinRenameStart(tid)));
                    Ok(())
                }))?;
            }
            panel_children(&btns)?.Append(&as_ui_element(&rename_btn)?)?;

            let kill_btn = make_dark_card_button("终止", "#2A1B1E", "#FF7B72")?;
            {
                let sender = events.clone();
                let base: ButtonBase = kill_btn.clone().cast()?;
                base.Click(RoutedEventHandler::new(move |_, _| {
                    sender.send(Event::Click(Action::TermWinTerminateSession(tid)));
                    Ok(())
                }))?;
            }
            panel_children(&btns)?.Append(&as_ui_element(&kill_btn)?)?;

            let btns_el: FrameworkElement = btns.cast()?;
            Grid::SetColumn(&btns_el, 1)?;
            row_panel.Children()?.Append(&as_ui_element(&btns_el)?)?;

            card.SetChild(&as_ui_element(&row)?)?;
            children.Append(&as_ui_element(&card)?)?;
        }
        Ok(())
    }

    /// 在终端窗口顶部显示轻量自动收起 Toast。
    pub(crate) fn show_terminal_toast(&mut self, text: &str) -> Result<()> {
        if self.term.host.is_none() {
            return Ok(());
        }
        self.term_label("TermWinToastText", text)?;
        let show = !text.is_empty();
        if show {
            self.term.toast_until = Some(self.tick + TERM_TOAST_TICKS);
            let _ = self.term_play_storyboard("TermWinToastIn");
        } else {
            self.term.toast_until = None;
        }
        self.term_set_visible("TermWinToast", show)
    }

    pub(crate) fn toggle_terminal_more_menu(&mut self) -> Result<()> {
        self.term.more_menu_open = !self.term.more_menu_open;
        self.term_set_visible("TermWinMoreMenuOverlay", self.term.more_menu_open)
    }

    pub(crate) fn dismiss_terminal_more_menu(&mut self) -> Result<()> {
        self.term.more_menu_open = false;
        self.term_set_visible("TermWinMoreMenuOverlay", false)
    }

    pub(crate) fn open_terminal_rename_modal(&mut self, term_id: u32) -> Result<()> {
        let Some(current) = self.term.manager.begin_rename(term_id) else {
            return Ok(());
        };
        if let Some(input) = self.term_find_opt::<TextBox>("TermWinRenameInput") {
            input.SetText(HSTRING::from(current.as_str()))?;
            let ctrl: windows::UI::Xaml::Controls::Control = input.cast()?;
            let _ = ctrl.Focus(FocusState::Programmatic);
        }
        self.term_label("TermWinRenameError", "")?;
        self.term_set_visible("TermWinRenameError", false)?;
        self.term_set_visible("TermWinRenameOverlay", true)
    }

    pub(crate) fn submit_terminal_rename_modal(&mut self) -> Result<()> {
        let new_name = self
            .term_find_opt::<TextBox>("TermWinRenameInput")
            .and_then(|b| b.Text().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let acts = self.term.manager.submit_rename(&new_name);
        self.apply_terminal_actions(acts)
    }

    pub(crate) fn close_terminal_rename_modal(&mut self) -> Result<()> {
        self.term.manager.cancel_rename();
        self.term_set_visible("TermWinRenameOverlay", false)?;
        self.term_label("TermWinRenameError", "")?;
        self.term_set_visible("TermWinRenameError", false)
    }
}

fn make_dark_card_button(label: &str, bg_hex: &str, fg_hex: &str) -> Result<Button> {
    let btn = Button::new()?;
    let content_ctrl: ContentControl = btn.clone().cast()?;
    content_ctrl.SetContent(windows::Foundation::PropertyValue::CreateString(
        HSTRING::from(label),
    )?)?;
    let fe: FrameworkElement = btn.clone().cast()?;
    fe.SetHeight(28.0)?;
    fe.SetHorizontalAlignment(HorizontalAlignment::Center)?;
    let ctrl: Control = btn.clone().cast()?;
    ctrl.SetPadding(Thickness {
        Left: 10.0,
        Top: 0.0,
        Right: 10.0,
        Bottom: 0.0,
    })?;
    ctrl.SetFontSize(12.0)?;
    ctrl.SetCornerRadius(CornerRadius {
        TopLeft: 6.0,
        TopRight: 6.0,
        BottomRight: 6.0,
        BottomLeft: 6.0,
    })?;
    ctrl.SetBackground(&widgets::solid_brush(bg_hex)?)?;
    ctrl.SetForeground(&widgets::solid_brush(fg_hex)?)?;
    ctrl.SetBorderThickness(Thickness {
        Left: 0.0,
        Top: 0.0,
        Right: 0.0,
        Bottom: 0.0,
    })?;
    Ok(btn)
}
