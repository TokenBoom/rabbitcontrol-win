//! 远程终端多会话状态机（GUI-free，100% 对齐 macOS W3 `terminal-sessions.js` + `terminal-events.js`）。
//!
//! 纯单线程状态机：零锁、零阻塞、零 WinRT 依赖。所有外部副作用以 [`TerminalAction`] 列表返回，
//! 由 UI 线程统一调度执行，避免重入与回调乱序。

use std::collections::{HashMap, HashSet, VecDeque};

use rc_tools::terminal::{
    validate_terminal_name, TerminalEvent, TerminalSessionInfo, MAX_CONCURRENT_TERMINALS,
};

/// 创建后台/附着终端请求的超时窗口（50ms/tick × 120 = 6 秒，对齐 macOS `6000ms`）。
pub const CREATE_TIMEOUT_TICKS: u64 = 120;

/// 单次时钟递进所需 tick 数（50ms/tick × 20 = 1 秒）。
pub const TICKS_PER_SECOND: u64 = 20;

/// 终端窗口双视图模式（与 macOS `data-view="list" | "terminal"` 对齐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TerminalViewMode {
    /// 视图 1：会话管理列表（亮色默认首屏）。
    #[default]
    List,
    /// 视图 2：交互式 PTY 终端（暗色多标签视图）。
    Live,
}

/// 单个远程终端标签页的客户端运行时状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalTabState {
    pub term_id: u32,
    pub name: String,
    pub title: String,
    pub cwd: String,
    pub opening: bool,
    pub connected: bool,
    pub disconnect_noticed: bool,
}

/// 在途 `terminal_open` 请求类别（与 macOS `pendingOpenKinds` FIFO 对齐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingOpenKind {
    Background,
    Attach,
}

/// 状态机对外产出的副作用指令（由 UI 线程顺序执行）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalAction {
    List,
    Open {
        cols: u16,
        rows: u16,
        name: Option<String>,
        attach: bool,
    },
    Attach {
        term_id: u32,
        cols: u16,
        rows: u16,
    },
    Detach(u32),
    Rename {
        term_id: u32,
        name: String,
    },
    Resize {
        term_id: u32,
        cols: u16,
        rows: u16,
    },
    Close(u32),
    ResetScreen,
    FocusTerminal,
    ClearInputQueue(Option<u32>),
    FeedOutput(Vec<u8>),
    WriteSystemNotice(String),
    Toast(String),
    ShowNotice {
        message: String,
        allow_reconnect: bool,
    },
    HideNotice,
    CloseRenameModal,
    SetRenameError(String),
    CloseMoreMenu,
}

/// W3 远程终端多会话管理器（最多托管 [`MAX_CONCURRENT_TERMINALS`] = 8 个远端后台 PTY）。
#[derive(Debug, Default)]
pub struct TerminalManager {
    pub view_mode: TerminalViewMode,
    pub sessions: Vec<TerminalSessionInfo>,
    pub tabs: HashMap<u32, TerminalTabState>,
    pub active_term_id: Option<u32>,
    pub bg_creating: bool,
    bg_create_deadline_tick: Option<u64>,
    pub attach_creating: bool,
    attach_create_deadline_tick: Option<u64>,
    pub pending_attach_view_target: bool,
    pending_open_kinds: VecDeque<PendingOpenKind>,
    pub attach_seq: u64,
    pub rename_target_term_id: Option<u32>,
    pub rename_in_flight: bool,
    pub elapsed_secs: u64,
    timer_accum_ticks: u64,
    pub last_ended_reason: String,
    pub notice_message: Option<String>,
    pub notice_allow_reconnect: bool,
}

impl TerminalManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// 查找指定会话元数据。
    pub fn find_session(&self, term_id: u32) -> Option<&TerminalSessionInfo> {
        self.sessions.iter().find(|s| s.term_id == term_id)
    }

    /// 当前激活标签状态。
    pub fn active_tab(&self) -> Option<&TerminalTabState> {
        self.active_term_id.and_then(|id| self.tabs.get(&id))
    }

    /// 当前激活终端是否处于可输入连接态。
    pub fn is_active_connected(&self) -> bool {
        self.view_mode == TerminalViewMode::Live
            && self.active_tab().is_some_and(|tab| tab.connected)
    }

    /// 格式化计时器文本 `HH:MM:SS`。
    pub fn formatted_elapsed(&self) -> String {
        let h = self.elapsed_secs / 3600;
        let m = (self.elapsed_secs % 3600) / 60;
        let s = self.elapsed_secs % 60;
        format!("{h:02}:{m:02}:{s:02}")
    }

    /// 彻底重置为新会话初始态（切换目标设备或显式断开后重开用）。
    pub fn reset_for_new_target(&mut self) {
        self.view_mode = TerminalViewMode::List;
        self.sessions.clear();
        self.tabs.clear();
        self.active_term_id = None;
        self.finish_bg_create();
        self.finish_attach_create();
        self.pending_attach_view_target = false;
        self.pending_open_kinds.clear();
        self.attach_seq = self.attach_seq.wrapping_add(1);
        self.rename_target_term_id = None;
        self.rename_in_flight = false;
        self.reset_timer();
        self.last_ended_reason.clear();
        self.notice_message = None;
        self.notice_allow_reconnect = false;
    }

    /// 归零计时器。
    pub fn reset_timer(&mut self) {
        self.elapsed_secs = 0;
        self.timer_accum_ticks = 0;
    }

    /// 周期性驱动（每 50ms tick 调一次）：处理创建超时与独立计时器。
    /// 返回是否产生了需要重绘顶栏/列表的状态变化。
    pub fn on_tick(&mut self, now_tick: u64) -> bool {
        let mut dirty = false;
        if self
            .bg_create_deadline_tick
            .is_some_and(|deadline| now_tick >= deadline)
        {
            self.remove_pending_open_kind(PendingOpenKind::Background);
            self.finish_bg_create();
            dirty = true;
        }
        if self
            .attach_create_deadline_tick
            .is_some_and(|deadline| now_tick >= deadline)
        {
            self.remove_pending_open_kind(PendingOpenKind::Attach);
            self.finish_attach_create();
            self.pending_attach_view_target = false;
            if self.view_mode == TerminalViewMode::Live && self.active_term_id.is_none() {
                self.view_mode = TerminalViewMode::List;
            }
            dirty = true;
        }
        if self.is_active_connected() {
            self.timer_accum_ticks += 1;
            if self.timer_accum_ticks >= TICKS_PER_SECOND {
                self.timer_accum_ticks -= TICKS_PER_SECOND;
                self.elapsed_secs = self.elapsed_secs.saturating_add(1);
                dirty = true;
            }
        } else {
            self.timer_accum_ticks = 0;
        }
        dirty
    }

    /// 底层会话进入就绪态（建连/重连完成且未锁屏/未只读）：刷新列表并按需自动重附着。
    pub fn on_session_ready(&mut self, cols: u16, rows: u16) -> Vec<TerminalAction> {
        let mut actions = Vec::new();
        self.last_ended_reason.clear();
        self.notice_message = None;
        self.notice_allow_reconnect = false;
        actions.push(TerminalAction::HideNotice);
        self.reset_timer();
        actions.push(TerminalAction::List);
        if self.view_mode == TerminalViewMode::Live {
            if let Some(term_id) = self.active_term_id {
                let already_live = self
                    .tabs
                    .get(&term_id)
                    .is_some_and(|t| t.connected || t.opening);
                if !already_live {
                    let attach_actions = self.begin_attach(term_id, cols, rows, false);
                    actions.extend(attach_actions);
                }
            } else if !self.pending_attach_view_target {
                self.view_mode = TerminalViewMode::List;
            }
        }
        actions
    }

    /// 底层会话断开 / 重连中 / 切只读 / 权限被拒。
    pub fn on_disconnected(
        &mut self,
        reason: &str,
        show_notice: bool,
        allow_reconnect: bool,
        clear_sessions: bool,
    ) -> Vec<TerminalAction> {
        let mut actions = Vec::new();
        self.last_ended_reason = reason.to_string();
        self.pending_open_kinds.clear();
        self.finish_bg_create();
        self.finish_attach_create();
        self.pending_attach_view_target = false;
        self.attach_seq = self.attach_seq.wrapping_add(1);
        self.rename_in_flight = false;
        actions.push(TerminalAction::CloseMoreMenu);
        actions.push(TerminalAction::ClearInputQueue(None));

        for tab in self.tabs.values_mut() {
            tab.opening = false;
            tab.connected = false;
        }
        // 先向当前实况终端写入断线系统提示，再按需清空会话表（避免 clear_sessions 先清 active_term_id 导致提示丢失）
        if self.view_mode == TerminalViewMode::Live {
            if let Some(id) = self.active_term_id {
                if let Some(tab) = self.tabs.get_mut(&id) {
                    if !tab.disconnect_noticed {
                        tab.disconnect_noticed = true;
                        let text = if reason.is_empty() {
                            "远控会话已断开"
                        } else {
                            reason
                        };
                        actions.push(TerminalAction::WriteSystemNotice(format!("[{text}]")));
                    }
                }
            }
        }
        if clear_sessions {
            self.sessions.clear();
            self.tabs.clear();
            self.active_term_id = None;
            if self.rename_target_term_id.take().is_some() {
                actions.push(TerminalAction::CloseRenameModal);
            }
        }
        if show_notice {
            let msg = if reason.is_empty() {
                "远控会话已断开".to_string()
            } else {
                reason.to_string()
            };
            self.notice_message = Some(msg.clone());
            self.notice_allow_reconnect = allow_reconnect;
            actions.push(TerminalAction::ShowNotice {
                message: msg,
                allow_reconnect,
            });
        }
        actions
    }

    /// 视图 1 点击「创建会话」：在远端后台创建不附着的新 PTY（对齐 macOS `createBackgroundSession`）。
    pub fn request_create_background(&mut self, now_tick: u64) -> Vec<TerminalAction> {
        if self.sessions.len() >= MAX_CONCURRENT_TERMINALS {
            return vec![TerminalAction::Toast(format!(
                "最多支持同时运行 {MAX_CONCURRENT_TERMINALS} 个后台终端会话"
            ))];
        }
        if self.bg_creating {
            return Vec::new();
        }
        self.bg_creating = true;
        self.bg_create_deadline_tick = Some(now_tick.saturating_add(CREATE_TIMEOUT_TICKS));
        self.pending_open_kinds
            .push_back(PendingOpenKind::Background);
        vec![
            TerminalAction::CloseMoreMenu,
            TerminalAction::Open {
                cols: 80,
                rows: 24,
                name: None,
                attach: false,
            },
        ]
    }

    /// 后台创建下发同步失败时回滚。
    pub fn on_create_background_send_err(&mut self, err: &str) -> Vec<TerminalAction> {
        self.remove_pending_open_kind(PendingOpenKind::Background);
        self.finish_bg_create();
        vec![TerminalAction::Toast(format!("创建终端会话失败：{err}"))]
    }

    /// 视图 2 点击「+」新建并立即附着（对齐 macOS `openAndAttachNewSession`）。
    pub fn request_create_and_attach(
        &mut self,
        now_tick: u64,
        cols: u16,
        rows: u16,
    ) -> Vec<TerminalAction> {
        if self.sessions.len() >= MAX_CONCURRENT_TERMINALS {
            return vec![TerminalAction::Toast(format!(
                "最多支持同时运行 {MAX_CONCURRENT_TERMINALS} 个后台终端会话"
            ))];
        }
        if self.attach_creating {
            return Vec::new();
        }
        let mut actions = vec![TerminalAction::CloseMoreMenu];
        if let Some(prev_id) = self.active_term_id.take() {
            if let Some(prev_tab) = self.tabs.get_mut(&prev_id) {
                prev_tab.opening = false;
                prev_tab.connected = false;
            }
            actions.push(TerminalAction::ClearInputQueue(Some(prev_id)));
            actions.push(TerminalAction::Detach(prev_id));
        }

        self.attach_creating = true;
        self.attach_create_deadline_tick = Some(now_tick.saturating_add(CREATE_TIMEOUT_TICKS));
        self.pending_attach_view_target = true;
        self.pending_open_kinds.push_back(PendingOpenKind::Attach);
        self.attach_seq = self.attach_seq.wrapping_add(1);
        self.view_mode = TerminalViewMode::Live;
        self.notice_message = None;
        self.notice_allow_reconnect = false;
        self.reset_timer();

        actions.push(TerminalAction::HideNotice);
        actions.push(TerminalAction::ResetScreen);
        actions.push(TerminalAction::Open {
            cols: cols.clamp(1, 512),
            rows: rows.clamp(1, 512),
            name: None,
            attach: true,
        });
        actions
    }

    /// 新建并附着下发同步失败时回滚。
    pub fn on_create_and_attach_send_err(&mut self, err: &str) -> Vec<TerminalAction> {
        self.remove_pending_open_kind(PendingOpenKind::Attach);
        self.finish_attach_create();
        self.pending_attach_view_target = false;
        if self.view_mode == TerminalViewMode::Live && self.active_term_id.is_none() {
            self.view_mode = TerminalViewMode::List;
        }
        vec![TerminalAction::Toast(format!("新建终端失败：{err}"))]
    }

    /// 点击卡片「打开终端」或顶部 Tab 切换到指定会话（对齐 macOS `openSessionTerminal`）。
    pub fn request_open_session(
        &mut self,
        term_id: u32,
        cols: u16,
        rows: u16,
    ) -> Vec<TerminalAction> {
        if self.active_term_id == Some(term_id)
            && self.view_mode == TerminalViewMode::Live
            && self
                .tabs
                .get(&term_id)
                .is_some_and(|t| t.connected || t.opening)
        {
            return vec![TerminalAction::CloseMoreMenu, TerminalAction::FocusTerminal];
        }
        self.begin_attach(term_id, cols, rows, true)
    }

    fn begin_attach(
        &mut self,
        term_id: u32,
        cols: u16,
        rows: u16,
        reset_timer: bool,
    ) -> Vec<TerminalAction> {
        let mut actions = vec![TerminalAction::CloseMoreMenu];
        self.pending_attach_view_target = false;

        if let Some(prev_id) = self.active_term_id {
            if prev_id != term_id {
                if let Some(prev_tab) = self.tabs.get_mut(&prev_id) {
                    prev_tab.opening = false;
                    prev_tab.connected = false;
                }
                actions.push(TerminalAction::ClearInputQueue(Some(prev_id)));
                actions.push(TerminalAction::Detach(prev_id));
            }
        }

        self.active_term_id = Some(term_id);
        let tab = self.ensure_tab_mut(term_id);
        tab.opening = true;
        tab.connected = false;
        tab.disconnect_noticed = false;

        self.attach_seq = self.attach_seq.wrapping_add(1);
        self.view_mode = TerminalViewMode::Live;
        self.notice_message = None;
        self.notice_allow_reconnect = false;
        if reset_timer {
            self.reset_timer();
        }

        actions.push(TerminalAction::HideNotice);
        actions.push(TerminalAction::ResetScreen);
        actions.push(TerminalAction::Attach {
            term_id,
            cols: cols.clamp(1, 512),
            rows: rows.clamp(1, 512),
        });
        actions
    }

    /// 附着请求同步下发失败时回滚。
    pub fn on_attach_send_err(
        &mut self,
        expected_seq: u64,
        term_id: u32,
        err: &str,
        session_ready: bool,
    ) -> Vec<TerminalAction> {
        if self.attach_seq != expected_seq || self.active_term_id != Some(term_id) {
            return Vec::new();
        }
        if let Some(tab) = self.tabs.get_mut(&term_id) {
            tab.opening = false;
            tab.connected = false;
        }
        let msg = format!("附着远程终端失败：{err}");
        self.notice_message = Some(msg.clone());
        self.notice_allow_reconnect = session_ready;
        vec![TerminalAction::ShowNotice {
            message: msg,
            allow_reconnect: session_ready,
        }]
    }

    /// 点击「← 会话列表」：仅脱离当前终端，保留远端 PTY 后台运行并刷新列表。
    pub fn request_return_to_list(&mut self, session_ready: bool) -> Vec<TerminalAction> {
        let mut actions = vec![TerminalAction::CloseMoreMenu];
        self.pending_attach_view_target = false;
        self.attach_seq = self.attach_seq.wrapping_add(1);
        if let Some(detach_id) = self.active_term_id.take() {
            if let Some(tab) = self.tabs.get_mut(&detach_id) {
                tab.opening = false;
                tab.connected = false;
            }
            actions.push(TerminalAction::ClearInputQueue(Some(detach_id)));
            if session_ready {
                actions.push(TerminalAction::Detach(detach_id));
            }
        }
        self.view_mode = TerminalViewMode::List;
        self.reset_timer();
        if session_ready {
            self.notice_message = None;
            self.notice_allow_reconnect = false;
            actions.push(TerminalAction::List);
        }
        actions
    }

    /// 关闭 `TerminalWindow`：仅脱离当前附着终端，**绝不发送 `Close`**，保持远端后台 PTY 存活。
    pub fn on_window_closing(&mut self, session_ready: bool) -> Vec<TerminalAction> {
        let mut actions = vec![TerminalAction::CloseMoreMenu];
        self.pending_attach_view_target = false;
        self.attach_seq = self.attach_seq.wrapping_add(1);
        if let Some(detach_id) = self.active_term_id.take() {
            if let Some(tab) = self.tabs.get_mut(&detach_id) {
                tab.opening = false;
                tab.connected = false;
            }
            actions.push(TerminalAction::ClearInputQueue(Some(detach_id)));
            if session_ready {
                actions.push(TerminalAction::Detach(detach_id));
            }
        }
        self.view_mode = TerminalViewMode::List;
        self.notice_message = None;
        self.notice_allow_reconnect = false;
        self.rename_target_term_id = None;
        self.rename_in_flight = false;
        self.reset_timer();
        actions
    }

    /// 打开重命名弹窗，返回当前名称供预填。
    pub fn begin_rename(&mut self, term_id: u32) -> Option<String> {
        let name = self.find_session(term_id)?.name.clone();
        self.rename_target_term_id = Some(term_id);
        self.rename_in_flight = false;
        Some(name)
    }

    /// 取消/关闭重命名弹窗。
    pub fn cancel_rename(&mut self) {
        self.rename_target_term_id = None;
        self.rename_in_flight = false;
    }

    /// 提交重命名。
    pub fn submit_rename(&mut self, raw_name: &str) -> Vec<TerminalAction> {
        let Some(term_id) = self.rename_target_term_id else {
            return Vec::new();
        };
        if self.rename_in_flight {
            return Vec::new();
        }
        match validate_terminal_name(raw_name) {
            Ok(valid) => {
                self.rename_in_flight = true;
                vec![TerminalAction::Rename {
                    term_id,
                    name: valid,
                }]
            }
            Err(err) => vec![TerminalAction::SetRenameError(err)],
        }
    }

    /// 重命名同步下发失败时回滚。
    pub fn on_rename_send_err(&mut self, err: &str) -> Vec<TerminalAction> {
        self.rename_in_flight = false;
        vec![TerminalAction::SetRenameError(format!("重命名失败：{err}"))]
    }

    /// 点击「终止会话」：显式关闭并终止远端指定 PTY（唯一销毁入口）。
    pub fn request_terminate(&mut self, term_id: u32) -> Vec<TerminalAction> {
        vec![
            TerminalAction::CloseMoreMenu,
            TerminalAction::Close(term_id),
        ]
    }

    /// 更新当前激活终端的 OSC 窗口标题与工作目录（不覆盖自定义会话名）。
    pub fn update_active_osc(&mut self, title: Option<&str>, cwd: Option<&str>) -> bool {
        let Some(id) = self.active_term_id else {
            return false;
        };
        let mut changed = false;
        if let Some(tab) = self.tabs.get_mut(&id) {
            if let Some(t) = title.filter(|s| !s.is_empty()) {
                if tab.title != t {
                    tab.title = t.to_string();
                    changed = true;
                }
            }
            if let Some(c) = cwd.filter(|s| !s.is_empty()) {
                if tab.cwd != c {
                    tab.cwd = c.to_string();
                    changed = true;
                }
            }
        }
        if let Some(sess) = self.sessions.iter_mut().find(|s| s.term_id == id) {
            if let Some(t) = title.filter(|s| !s.is_empty()) {
                sess.title = t.to_string();
            }
            if let Some(c) = cwd.filter(|s| !s.is_empty()) {
                sess.cwd = c.to_string();
            }
        }
        changed
    }

    /// 消费一条来自远端的 [`TerminalEvent`] 并产出待执行的 [`TerminalAction`]。
    pub fn handle_event(
        &mut self,
        event: TerminalEvent,
        cols: u16,
        rows: u16,
    ) -> Vec<TerminalAction> {
        let mut actions = Vec::new();
        match event {
            TerminalEvent::SessionList { sessions } => {
                self.sessions.clear();
                let mut live_ids = HashSet::with_capacity(sessions.len());
                for item in sessions {
                    let id = item.term_id;
                    let name = item.name.clone();
                    self.upsert_session(item);
                    live_ids.insert(id);
                    if let Some(tab) = self.tabs.get_mut(&id) {
                        tab.name = name;
                    }
                }
                self.tabs.retain(|id, _| live_ids.contains(id));
                if let Some(ren_id) = self.rename_target_term_id {
                    if !live_ids.contains(&ren_id) {
                        self.rename_target_term_id = None;
                        self.rename_in_flight = false;
                        actions.push(TerminalAction::CloseRenameModal);
                    }
                }
                if let Some(active_id) = self.active_term_id {
                    if !live_ids.contains(&active_id) {
                        self.active_term_id = None;
                        actions.push(TerminalAction::ClearInputQueue(Some(active_id)));
                        if self.view_mode == TerminalViewMode::Live {
                            self.view_mode = TerminalViewMode::List;
                            self.notice_message = None;
                            self.notice_allow_reconnect = false;
                            self.reset_timer();
                            actions.push(TerminalAction::HideNotice);
                            actions.push(TerminalAction::Toast("该终端会话已结束".to_string()));
                        }
                    }
                }
                if self.view_mode == TerminalViewMode::List && self.notice_message.take().is_some()
                {
                    self.notice_allow_reconnect = false;
                    actions.push(TerminalAction::HideNotice);
                }
            }
            TerminalEvent::Opened {
                term_id,
                name,
                created_at_unix_sec,
                title,
                cwd,
                attached,
                ok,
                error,
            } => {
                // ok == true 时远端 `attached` 字段为权威事实，精准消项防超时迟到回包劫持在途附着流
                let open_kind = if ok {
                    let kind = if attached {
                        PendingOpenKind::Attach
                    } else {
                        PendingOpenKind::Background
                    };
                    self.remove_pending_open_kind(kind);
                    kind
                } else {
                    self.pending_open_kinds.pop_front().unwrap_or(if attached {
                        PendingOpenKind::Attach
                    } else {
                        PendingOpenKind::Background
                    })
                };
                let is_attach_flow = open_kind == PendingOpenKind::Attach;
                if is_attach_flow {
                    self.finish_attach_create();
                } else {
                    self.finish_bg_create();
                }

                if !ok {
                    if is_attach_flow {
                        self.pending_attach_view_target = false;
                        if self.view_mode == TerminalViewMode::Live && self.active_term_id.is_none()
                        {
                            self.view_mode = TerminalViewMode::List;
                            actions.push(TerminalAction::List);
                        }
                    }
                    actions.push(TerminalAction::Toast(
                        error.unwrap_or_else(|| "创建终端会话失败".to_string()),
                    ));
                    return actions;
                }

                let wants_switch = attached
                    && is_attach_flow
                    && self.pending_attach_view_target
                    && self.view_mode == TerminalViewMode::Live
                    && self.active_term_id.is_none();
                if is_attach_flow {
                    self.pending_attach_view_target = false;
                }

                let assigned_name = if name.is_empty() {
                    format!("session{term_id}")
                } else {
                    name
                };
                self.upsert_session(TerminalSessionInfo {
                    term_id,
                    name: assigned_name.clone(),
                    created_at_unix_sec,
                    title: title.clone(),
                    cwd: cwd.clone(),
                    cols: cols.clamp(1, 512),
                    rows: rows.clamp(1, 512),
                    attached: wants_switch,
                });
                let tab = self.ensure_tab_mut(term_id);
                tab.name = assigned_name;
                tab.title = title;
                tab.cwd = cwd;
                tab.disconnect_noticed = false;

                if wants_switch {
                    tab.opening = false;
                    tab.connected = true;
                    self.active_term_id = Some(term_id);
                    self.view_mode = TerminalViewMode::Live;
                    self.notice_message = None;
                    self.notice_allow_reconnect = false;
                    actions.push(TerminalAction::HideNotice);
                    actions.push(TerminalAction::ResetScreen);
                    actions.push(TerminalAction::Resize {
                        term_id,
                        cols: cols.clamp(1, 512),
                        rows: rows.clamp(1, 512),
                    });
                    actions.push(TerminalAction::FocusTerminal);
                } else if attached {
                    // 等待期间用户已退回列表或切走：立即补发 Detach 避免后台流空耗
                    actions.push(TerminalAction::Detach(term_id));
                }
            }
            TerminalEvent::Attached {
                term_id,
                session,
                ok,
                error,
            } => {
                if !ok {
                    if let Some(tab) = self.tabs.get_mut(&term_id) {
                        tab.opening = false;
                        tab.connected = false;
                    }
                    let err_msg = error.unwrap_or_else(|| "无法附着到终端会话".to_string());
                    if self.active_term_id == Some(term_id)
                        && self.view_mode == TerminalViewMode::Live
                    {
                        self.notice_message = Some(err_msg.clone());
                        self.notice_allow_reconnect = false;
                        actions.push(TerminalAction::ShowNotice {
                            message: err_msg,
                            allow_reconnect: false,
                        });
                    } else if self.find_session(term_id).is_some() {
                        actions.push(TerminalAction::Toast(err_msg));
                    }
                    actions.push(TerminalAction::List);
                    return actions;
                }

                // 过时回包：用户已切换或退回列表，立即补发 Detach
                if self.active_term_id != Some(term_id) || self.view_mode != TerminalViewMode::Live
                {
                    if let Some(tab) = self.tabs.get_mut(&term_id) {
                        tab.opening = false;
                        tab.connected = false;
                    }
                    actions.push(TerminalAction::Detach(term_id));
                    return actions;
                }

                if let Some(info) = session {
                    let name = info.name.clone();
                    let title = info.title.clone();
                    let cwd = info.cwd.clone();
                    self.upsert_session(info);
                    let tab = self.ensure_tab_mut(term_id);
                    tab.name = name;
                    tab.title = title;
                    tab.cwd = cwd;
                }
                let tab = self.ensure_tab_mut(term_id);
                tab.opening = false;
                tab.connected = true;
                tab.disconnect_noticed = false;
                self.notice_message = None;
                self.notice_allow_reconnect = false;
                actions.push(TerminalAction::ResetScreen);
                actions.push(TerminalAction::HideNotice);
                actions.push(TerminalAction::Resize {
                    term_id,
                    cols: cols.clamp(1, 512),
                    rows: rows.clamp(1, 512),
                });
                actions.push(TerminalAction::FocusTerminal);
            }
            TerminalEvent::Renamed {
                term_id,
                name,
                ok,
                error,
            } => {
                if !ok {
                    let msg = error.unwrap_or_else(|| "重命名失败".to_string());
                    if self.rename_target_term_id == Some(term_id) {
                        self.rename_in_flight = false;
                        actions.push(TerminalAction::SetRenameError(msg));
                    } else {
                        actions.push(TerminalAction::Toast(msg));
                    }
                    return actions;
                }
                if let Some(sess) = self.sessions.iter_mut().find(|s| s.term_id == term_id) {
                    if !name.is_empty() {
                        sess.name = name.clone();
                    }
                }
                if let Some(tab) = self.tabs.get_mut(&term_id) {
                    if !name.is_empty() {
                        tab.name = name.clone();
                    }
                }
                if self.rename_target_term_id == Some(term_id) {
                    self.rename_target_term_id = None;
                    self.rename_in_flight = false;
                    actions.push(TerminalAction::CloseRenameModal);
                }
                actions.push(TerminalAction::Toast(format!("已重命名为 {name}")));
            }
            TerminalEvent::Output {
                term_id,
                text_utf8_lossy,
                bytes,
            } => {
                if self.view_mode == TerminalViewMode::Live
                    && self.active_term_id == Some(term_id)
                    && self.tabs.get(&term_id).is_some_and(|t| t.connected)
                {
                    if !bytes.is_empty() {
                        actions.push(TerminalAction::FeedOutput(bytes));
                    } else if !text_utf8_lossy.is_empty() {
                        actions.push(TerminalAction::FeedOutput(text_utf8_lossy.into_bytes()));
                    }
                }
            }
            TerminalEvent::Exited { term_id, .. } => {
                actions.push(TerminalAction::ClearInputQueue(Some(term_id)));
                let was_active = self.active_term_id == Some(term_id);
                if was_active {
                    self.active_term_id = None;
                }
                self.tabs.remove(&term_id);
                self.sessions.retain(|s| s.term_id != term_id);
                if self.rename_target_term_id == Some(term_id) {
                    self.rename_target_term_id = None;
                    self.rename_in_flight = false;
                    actions.push(TerminalAction::CloseRenameModal);
                }
                if was_active && self.view_mode == TerminalViewMode::Live {
                    self.view_mode = TerminalViewMode::List;
                    self.notice_message = None;
                    self.notice_allow_reconnect = false;
                    self.reset_timer();
                    actions.push(TerminalAction::HideNotice);
                    actions.push(TerminalAction::Toast("会话已终止".to_string()));
                }
            }
            TerminalEvent::FontList { .. } | TerminalEvent::FontReady { .. } => {}
        }
        actions
    }

    fn upsert_session(&mut self, rec: TerminalSessionInfo) {
        if let Some(existing) = self.sessions.iter_mut().find(|s| s.term_id == rec.term_id) {
            if !rec.name.is_empty() {
                existing.name = rec.name;
            }
            if !rec.title.is_empty() {
                existing.title = rec.title;
            }
            if !rec.cwd.is_empty() {
                existing.cwd = rec.cwd;
            }
            if rec.created_at_unix_sec > 0 {
                existing.created_at_unix_sec = rec.created_at_unix_sec;
            }
            if rec.cols > 0 {
                existing.cols = rec.cols;
            }
            if rec.rows > 0 {
                existing.rows = rec.rows;
            }
            existing.attached = rec.attached;
            return;
        }
        self.sessions.push(rec);
        self.sessions
            .sort_by_key(|s| (s.created_at_unix_sec, s.term_id));
    }

    fn ensure_tab_mut(&mut self, term_id: u32) -> &mut TerminalTabState {
        let sess_snap = self
            .find_session(term_id)
            .map(|s| (s.name.clone(), s.title.clone(), s.cwd.clone()));
        self.tabs.entry(term_id).or_insert_with(|| {
            let (name, title, cwd) = sess_snap
                .unwrap_or_else(|| (format!("session{term_id}"), String::new(), String::new()));
            TerminalTabState {
                term_id,
                name,
                title,
                cwd,
                opening: false,
                connected: false,
                disconnect_noticed: false,
            }
        })
    }

    fn remove_pending_open_kind(&mut self, kind: PendingOpenKind) {
        if let Some(pos) = self.pending_open_kinds.iter().position(|&k| k == kind) {
            self.pending_open_kinds.remove(pos);
        }
    }

    fn finish_bg_create(&mut self) {
        self.bg_creating = false;
        self.bg_create_deadline_tick = None;
    }

    fn finish_attach_create(&mut self) {
        self.attach_creating = false;
        self.attach_create_deadline_tick = None;
    }
}

#[cfg(test)]
#[path = "terminal_manager_tests.rs"]
mod tests;
