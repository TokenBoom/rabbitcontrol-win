//! VT100/xterm 转义序列解析与屏幕模型（终端工具的渲染数据源）。
//!
//! 纯逻辑、无 GUI 依赖：输入远端终端的输出字节，输出「按列定位」的文本行供 XAML 渲染。
//!
//! # 支持范围
//!
//! - **列宽**：CJK 全角字符占 2 列（Unicode 宽度表，与 macOS 端 xterm.js 同一口径），
//!   组合字符（音标、变音符号、零宽 joiner）不占列、跟随前一个字符；
//! - SGR：粗体 / 暗淡 / 斜体 / 下划线 / 删除线 / 反显，前景背景 16 色 / 256 色 / 真彩色，
//!   冒号形式的子参数（`38:5:n`）；
//! - 光标：上下左右、绝对定位、保存 / 恢复、显隐（`?25`）；CR / LF / BS / Tab；
//! - 编辑：擦除显示 / 行 / 字符，插入 / 删除字符 / 行；
//! - 滚动区（DECSTBM）与区内滚动、正向 / 反向换行；
//! - **备用屏幕**（`?1049` / `?47`）：全屏程序（vim / less）在备用屏上画，退出后主屏按当前尺寸原样回来；
//! - **模式跟踪**：括号粘贴（`?2004`）、应用光标键（`?1`），供输入侧按远端的期望编码；
//! - **查询应答**：DA1 / DA2 / DSR（状态、光标位置）排进 [`VtScreen::take_responses`]，
//!   由输入侧发回远端（依赖应答的全屏程序不必干等）；
//! - **延迟换行**（`pending_wrap`）：写满末列后停留在末列并挂起换行，后续普通字符到来时才换行；
//! - **OSC 元数据**：解析 OSC 0/2（窗口标题）与 OSC 7（当前工作目录 `file://...`），有界缓冲防内存放大；
//!   DCS / SOS / PM / APC 串独立隔离丢弃，绝不污染标题或工作目录。
//!
//! # 渲染契约
//!
//! [`VtScreen::render_row`] 给出每一行的若干 [`Span`]：`col` 是该段起始列，`wide` 为真的段
//! 恰好一个全角字符（占 2 列），否则每个字符 1 列。相邻的段列号首尾相接，渲染端据此按列
//! 定位文本，并为连续同底色的段画背景矩形——文本与底色都落在精确的列格上，CJK 不会让后面的
//! 内容错位。
//!
//! # 已知限制
//!
//! - 不应答 OSC 查询（颜色 / 剪贴板），不处理鼠标上报、源模式（`?6`）；
//! - 尺寸变化不重排（截断 / 补空，不做 reflow）。

#![deny(missing_docs)]

mod osc;
mod style;

pub use style::{
    char_width, clip_cols, text_of, Line, Rgb, Row, Span, Style, CURSOR, DEFAULT_BG, DEFAULT_FG,
    SELECTION,
};
#[cfg(test)]
pub use style::{palette, Color};

use osc::{parse_osc, OscUpdate, OSC_CAP};
use style::{apply_sgr, DEFAULT_STYLE};

/// 滚动历史行数上限（与 macOS `xterm.js` `scrollback: 5000` 一致）。
pub const SCROLLBACK_CAP: usize = 5000;
/// CSI 缓冲上限（防失控序列撑爆内存）。
const CSI_CAP: usize = 128;

/// 单元格宽度类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CellWidth {
    /// 半角，占 1 列。
    Narrow,
    /// 全角，占 2 列（本格 + 下一格的 [`CellWidth::Continuation`]）。
    Wide,
    /// 全角字符的第二列：自身没有字符。
    Continuation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Cell {
    ch: char,
    style: Style,
    width: CellWidth,
    /// 跟随本字符的组合字符（零宽）。
    marks: String,
}

fn blank(style: Style) -> Cell {
    Cell {
        ch: ' ',
        style,
        width: CellWidth::Narrow,
        marks: String::new(),
    }
}

impl Default for Cell {
    fn default() -> Self {
        blank(DEFAULT_STYLE)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    Csi,
    Osc,
    OscEsc,
    /// DCS / SOS / PM / APC 字符串忽略态（独立于 OSC，防止误解析为标题或工作目录）。
    StringIgnore,
    StringIgnoreEsc,
    Charset,
}

/// 切到备用屏幕时存起来的主屏状态。
struct MainScreen {
    scrollback: Vec<Line>,
    screen: Vec<Vec<Cell>>,
    cols: usize,
    rows: usize,
    row: usize,
    col: usize,
    pending_wrap: bool,
    saved: (usize, usize, Style, bool),
    top: usize,
    bottom: usize,
}

/// 终端屏幕模型：`rows × cols` 主屏 + 滚动历史。
pub struct VtScreen {
    cols: usize,
    rows: usize,
    scrollback: Vec<Line>,
    /// 历史头部累计被裁掉的行数：缓冲区行号 + 它 = 不会因裁剪而复用的绝对行号。
    dropped: usize,
    screen: Vec<Vec<Cell>>,
    row: usize,
    col: usize,
    /// xterm 延迟换行标志：写满末列后挂起换行，下一个可打印字符到来时才真正换行。
    pending_wrap: bool,
    saved: (usize, usize, Style, bool),
    top: usize,
    bottom: usize,
    style: Style,
    state: State,
    csi: String,
    osc_buf: String,
    osc_overflow: bool,
    title: String,
    cwd: String,
    /// 跨块残留的不完整 UTF-8 尾部。
    pending: Vec<u8>,
    /// 待发回远端的应答（DA / DSR 等）。
    responses: Vec<u8>,
    cursor_visible: bool,
    bracketed_paste: bool,
    application_cursor_keys: bool,
    /// 备用屏幕（`?1049h`）：期间不记历史，退出后主屏按当前尺寸恢复。
    alt: Option<MainScreen>,
}

impl VtScreen {
    /// 创建全空屏幕（尺寸至少 1×1）。
    pub fn new(cols: usize, rows: usize) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        Self {
            cols,
            rows,
            scrollback: Vec::new(),
            dropped: 0,
            screen: vec![vec![Cell::default(); cols]; rows],
            row: 0,
            col: 0,
            pending_wrap: false,
            saved: (0, 0, Style::default(), false),
            top: 0,
            bottom: rows - 1,
            style: Style::default(),
            state: State::Ground,
            csi: String::new(),
            osc_buf: String::new(),
            osc_overflow: false,
            title: String::new(),
            cwd: String::new(),
            pending: Vec::new(),
            responses: Vec::new(),
            cursor_visible: true,
            bracketed_paste: false,
            application_cursor_keys: false,
            alt: None,
        }
    }

    /// 屏幕尺寸（列，行）。
    pub fn size(&self) -> (usize, usize) {
        (self.cols, self.rows)
    }

    /// 光标位置（行，列），0 起。
    pub fn cursor(&self) -> (usize, usize) {
        (self.row, self.col)
    }

    /// 最近一次由 OSC 0/2 通告的终端窗口标题（无通告为空串）。
    pub fn title(&self) -> &str {
        &self.title
    }

    /// 最近一次由 OSC 7 通告的当前工作目录（无通告为空串）。
    pub fn cwd(&self) -> &str {
        &self.cwd
    }

    /// 远端是否开启了括号粘贴模式（粘贴的文本要包在 `ESC[200~ … ESC[201~` 里）。
    pub fn bracketed_paste(&self) -> bool {
        self.bracketed_paste
    }

    /// 远端是否要求应用光标键模式（方向键发 `ESC O A` 而不是 `ESC [ A`）。
    pub fn application_cursor_keys(&self) -> bool {
        self.application_cursor_keys
    }

    /// 取走待发回远端的应答（查询应答），由输入侧写回远端。
    pub fn take_responses(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.responses)
    }

    /// 总行数（滚动历史 + 主屏）。
    pub fn line_count(&self) -> usize {
        self.scrollback.len() + self.rows
    }

    /// 缓冲区第 0 行对应的绝对行号（历史头部每被裁掉一行加一）。
    pub fn first_line(&self) -> usize {
        self.dropped
    }

    /// 是否停在备用屏幕上（此时没有可翻看的历史）。
    pub fn is_alternate(&self) -> bool {
        self.alt.is_some()
    }

    /// 改变屏幕尺寸：每行截断 / 补空；行数减少时顶部几行进历史，增多时底部补空行。
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if (cols, rows) == (self.cols, self.rows) {
            return;
        }
        let record_scrollback = self.alt.is_none();
        Self::reconcile_grid(
            &mut self.screen,
            &mut self.scrollback,
            &mut self.dropped,
            cols,
            rows,
            record_scrollback,
        );
        self.cols = cols;
        self.rows = rows;
        self.row = self.row.min(rows - 1);
        self.col = self.col.min(cols - 1);
        self.pending_wrap = false;
        self.saved.0 = self.saved.0.min(rows - 1);
        self.saved.1 = self.saved.1.min(cols - 1);
        self.saved.3 = false;
        self.top = 0;
        self.bottom = rows - 1;
    }

    fn reconcile_grid(
        screen: &mut Vec<Vec<Cell>>,
        scrollback: &mut Vec<Line>,
        dropped: &mut usize,
        cols: usize,
        rows: usize,
        record_scrollback: bool,
    ) {
        for row in screen.iter_mut() {
            row.truncate(cols);
            row.resize_with(cols, || blank(DEFAULT_STYLE));
            Self::repair_wide(row);
        }
        while screen.len() > rows {
            let removed = screen.remove(0);
            if record_scrollback {
                scrollback.push(collapse(&removed));
            }
        }
        while screen.len() < rows {
            screen.push(vec![Cell::default(); cols]);
        }
        if record_scrollback {
            let excess = scrollback.len().saturating_sub(SCROLLBACK_CAP);
            *dropped += excess;
            scrollback.drain(..excess);
        }
    }

    /// 全量复位（清屏 + 清历史 + 光标/样式/滚动区归位）。
    pub fn full_reset(&mut self) {
        self.cols = self.cols.max(1);
        // 旧内容的绝对行号全部作废：不会被新内容复用
        self.dropped += self.line_count();
        self.scrollback.clear();
        self.screen = vec![vec![Cell::default(); self.cols]; self.rows];
        self.row = 0;
        self.col = 0;
        self.pending_wrap = false;
        self.saved = (0, 0, Style::default(), false);
        self.top = 0;
        self.bottom = self.rows - 1;
        self.style = Style::default();
        self.state = State::Ground;
        self.csi.clear();
        self.osc_buf.clear();
        self.osc_overflow = false;
        self.title.clear();
        self.cwd.clear();
        self.pending.clear();
        self.responses.clear();
        self.cursor_visible = true;
        self.bracketed_paste = false;
        self.application_cursor_keys = false;
        self.alt = None;
    }

    /// 追加一段输出（可在任意位置切分：跨块的 UTF-8 与转义序列均正确拼接）。
    pub fn feed_bytes(&mut self, bytes: &[u8]) {
        let mut data = std::mem::take(&mut self.pending);
        data.extend_from_slice(bytes);
        let mut rest: &[u8] = &data;
        loop {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    self.feed(text);
                    break;
                }
                Err(err) => {
                    let (head, tail) = rest.split_at(err.valid_up_to());
                    self.feed(std::str::from_utf8(head).expect("合法 UTF-8 前缀"));
                    match err.error_len() {
                        // 非法字节：替换为 U+FFFD 后继续
                        Some(len) => {
                            self.feed("\u{FFFD}");
                            rest = &tail[len.min(tail.len())..];
                        }
                        // 结尾是不完整的 UTF-8：留待下一块
                        None => {
                            self.pending = tail.to_vec();
                            break;
                        }
                    }
                }
            }
        }
    }

    /// 追加一段已解码的文本。
    pub fn feed(&mut self, text: &str) {
        for ch in text.chars() {
            self.step(ch);
        }
    }

    /// 第 `index` 行（0 起，先是滚动历史再是主屏）的渲染数据；光标行带光标位置
    /// （列号是所在单元格的起始列：落在全角字符上时是它的第一列）。
    pub fn render_row(&self, index: usize) -> Option<Row> {
        let history = self.scrollback.len();
        let spans = if index < history {
            self.scrollback.get(index).cloned()?
        } else {
            collapse(self.screen.get(index - history)?)
        };
        if index != history + self.row || !self.cursor_visible {
            return Some(Row {
                spans,
                cursor: None,
            });
        }
        let cursor_cell = self.screen[self.row].get(self.col).map(|cell| cell.width);
        let cursor_wide = matches!(cursor_cell, Some(CellWidth::Wide | CellWidth::Continuation));
        // 光标停在全角字符的任意一半上都算落在这个字符上：列号归到它的第一列
        let col = if cursor_cell == Some(CellWidth::Continuation) {
            self.col - 1
        } else {
            self.col
        };
        Some(Row {
            cursor: Some((col, cursor_wide)),
            spans,
        })
    }

    fn step(&mut self, ch: char) {
        match self.state {
            State::Ground => match ch {
                '\x1b' => self.state = State::Escape,
                '\r' => {
                    self.col = 0;
                    self.pending_wrap = false;
                }
                '\n' | '\x0b' | '\x0c' => self.line_feed(),
                '\u{8}' => self.backspace(),
                '\t' => {
                    self.pending_wrap = false;
                    self.col = ((self.col / 8 + 1) * 8).min(self.cols - 1);
                }
                c if (c as u32) < 0x20 || (0x7f..=0x9f).contains(&(c as u32)) => {}
                c => self.put_char(c),
            },
            State::Escape => self.escape(ch),
            State::Csi => self.csi_step(ch),
            State::Osc => match ch {
                '\x07' => {
                    self.finish_osc();
                    self.state = State::Ground;
                }
                '\x1b' => self.state = State::OscEsc,
                c => {
                    if !self.osc_overflow {
                        if self.osc_buf.len() + c.len_utf8() <= OSC_CAP {
                            self.osc_buf.push(c);
                        } else {
                            self.osc_overflow = true;
                        }
                    }
                }
            },
            State::OscEsc => match ch {
                '\\' | '\x07' => {
                    self.finish_osc();
                    self.state = State::Ground;
                }
                _ => {
                    self.osc_buf.clear();
                    self.osc_overflow = false;
                    self.state = State::Escape;
                    self.escape(ch);
                }
            },
            State::StringIgnore => match ch {
                '\x07' => self.state = State::Ground,
                '\x1b' => self.state = State::StringIgnoreEsc,
                _ => {}
            },
            State::StringIgnoreEsc => match ch {
                '\\' | '\x07' => self.state = State::Ground,
                _ => {
                    self.state = State::Escape;
                    self.escape(ch);
                }
            },
            State::Charset => self.state = State::Ground,
        }
    }

    fn finish_osc(&mut self) {
        let raw = std::mem::take(&mut self.osc_buf);
        let overflowed = std::mem::replace(&mut self.osc_overflow, false);
        match parse_osc(&raw, overflowed) {
            Some(OscUpdate::Title(title)) => self.title = title,
            Some(OscUpdate::Cwd(cwd)) => self.cwd = cwd,
            None => {}
        }
    }

    fn wrap(&mut self) {
        self.col = 0;
        self.pending_wrap = false;
        self.line_feed();
    }

    /// 修好一行里被擦写 / 插删切断的全角字符：孤零零的第二列清成空格，缺第二列的全角字符补上。
    fn repair_wide(row: &mut [Cell]) {
        for col in 0..row.len() {
            match row[col].width {
                CellWidth::Continuation => {
                    if col == 0 || row[col - 1].width != CellWidth::Wide {
                        row[col].width = CellWidth::Narrow;
                        row[col].ch = ' ';
                    }
                }
                // 第二列没了（被擦掉或被截断）：整个字符清掉，不留半个字
                CellWidth::Wide
                    if row
                        .get(col + 1)
                        .is_none_or(|next| next.width != CellWidth::Continuation) =>
                {
                    row[col] = blank(row[col].style);
                }
                CellWidth::Wide => {}
                CellWidth::Narrow => {}
            }
        }
    }

    /// 在 `row` 的 `col` 处落笔前，清掉可能被拆开的全角字符的另一半。
    fn break_wide_at(&mut self, row: usize, col: usize) {
        let blank_style = self.blank_style();
        let cells = &mut self.screen[row];
        match cells[col].width {
            CellWidth::Wide => {
                if let Some(next) = cells.get_mut(col + 1) {
                    if next.width == CellWidth::Continuation {
                        *next = blank(blank_style);
                    }
                }
                cells[col] = blank(blank_style);
            }
            CellWidth::Continuation => {
                cells[col] = blank(blank_style);
                if col > 0 {
                    cells[col - 1] = blank(blank_style);
                }
            }
            CellWidth::Narrow => {}
        }
    }

    fn put_char(&mut self, ch: char) {
        let width = char_width(ch);
        if width == 0 {
            self.attach_mark(ch);
            return;
        }
        // 极端窄屏（cols == 1）下全角字符无法占 2 列，先归一化到单格再判断换行
        let effective_width = if width == 2 && self.cols < 2 {
            1
        } else {
            width
        };
        if self.pending_wrap {
            self.wrap();
        }
        if self.col + effective_width > self.cols {
            self.wrap();
        }
        self.break_wide_at(self.row, self.col);
        if effective_width == 2 {
            self.break_wide_at(self.row, self.col + 1);
        }
        self.screen[self.row][self.col] = Cell {
            ch,
            style: self.style,
            width: if effective_width == 2 {
                CellWidth::Wide
            } else {
                CellWidth::Narrow
            },
            marks: String::new(),
        };
        if effective_width == 2 {
            self.screen[self.row][self.col + 1] = Cell {
                ch: ' ',
                style: self.style,
                width: CellWidth::Continuation,
                marks: String::new(),
            };
        }
        if self.col + effective_width >= self.cols {
            self.col = self.cols - 1;
            self.pending_wrap = true;
        } else {
            self.col += effective_width;
            self.pending_wrap = false;
        }
    }

    /// 零宽字符跟随前一个有字符的格（行尾挂起换行时归本格；否则本行前一格；行首则是上一行最后一格）。
    fn attach_mark(&mut self, ch: char) {
        if self.pending_wrap {
            let at = self.mark_owner(self.row, self.col);
            self.screen[self.row][at].marks.push(ch);
        } else if self.col > 0 {
            let at = self.mark_owner(self.row, self.col - 1);
            self.screen[self.row][at].marks.push(ch);
        } else if self.row > 0 {
            let last = self.cols - 1;
            let at = self.mark_owner(self.row - 1, last);
            self.screen[self.row - 1][at].marks.push(ch);
        }
    }

    /// 第 `col` 格上的字符实际所在的格（全角字符的第二列归第一列）。
    fn mark_owner(&self, row: usize, col: usize) -> usize {
        if col > 0 && self.screen[row][col].width == CellWidth::Continuation {
            col - 1
        } else {
            col
        }
    }

    fn backspace(&mut self) {
        if self.pending_wrap {
            self.pending_wrap = false;
            self.col = self.mark_owner(self.row, self.col);
            return;
        }
        if self.col == 0 {
            return;
        }
        if self.screen[self.row][self.col - 1].width == CellWidth::Continuation {
            self.col -= 2;
        } else {
            self.col -= 1;
        }
    }

    fn line_feed(&mut self) {
        self.pending_wrap = false;
        if self.row == self.bottom {
            self.scroll_up(1);
        } else if self.row < self.rows - 1 {
            self.row += 1;
        }
    }

    fn reverse_index(&mut self) {
        self.pending_wrap = false;
        if self.row == self.top {
            self.scroll_down(1);
        } else if self.row > 0 {
            self.row -= 1;
        }
    }

    fn cursor_up(&mut self, n: usize) {
        self.pending_wrap = false;
        let limit = if self.row >= self.top { self.top } else { 0 };
        self.row = self.row.saturating_sub(n).max(limit);
    }

    fn cursor_down(&mut self, n: usize) {
        self.pending_wrap = false;
        let limit = if self.row <= self.bottom {
            self.bottom
        } else {
            self.rows - 1
        };
        self.row = self.row.saturating_add(n).min(limit);
    }

    fn blank_style(&self) -> Style {
        Style {
            bg: self.style.bg,
            ..Style::default()
        }
    }

    fn blank_row(&self) -> Vec<Cell> {
        let style = self.blank_style();
        vec![blank(style); self.cols]
    }

    /// 区内上滚：顶部滚出主屏顶的行进入历史（备用屏幕不记历史）。
    fn scroll_up(&mut self, n: usize) {
        let n = n.min(self.bottom.saturating_sub(self.top) + 1);
        let history: Vec<Line> = self
            .screen
            .drain(self.top..self.top + n)
            .map(|row| collapse(&row))
            .collect();
        if self.top == 0 && self.alt.is_none() {
            self.scrollback.extend(history);
            let excess = self.scrollback.len().saturating_sub(SCROLLBACK_CAP);
            self.dropped += excess;
            self.scrollback.drain(..excess);
        }
        let at = self.bottom + 1 - n;
        let blanks: Vec<Vec<Cell>> = (0..n).map(|_| self.blank_row()).collect();
        self.screen.splice(at..at, blanks);
    }

    /// 区内下滚：底部滚出主屏的行丢弃。
    fn scroll_down(&mut self, n: usize) {
        let n = n.min(self.bottom.saturating_sub(self.top) + 1);
        let cut = self.bottom + 1 - n;
        self.screen.drain(cut..cut + n);
        let blanks: Vec<Vec<Cell>> = (0..n).map(|_| self.blank_row()).collect();
        self.screen.splice(self.top..self.top, blanks);
    }

    fn erase_cells(&mut self, row: usize, start: usize, end: usize) {
        if start >= self.cols {
            return;
        }
        let style = self.blank_style();
        let end = end.min(self.cols);
        for cell in &mut self.screen[row][start..end] {
            *cell = blank(style);
        }
        Self::repair_wide(&mut self.screen[row]);
    }

    fn erase_display(&mut self, mode: u32) {
        match mode {
            0 => {
                self.erase_cells(self.row, self.col, self.cols);
                self.fill_blank(self.row + 1, self.rows);
            }
            1 => {
                self.fill_blank(0, self.row);
                self.erase_cells(self.row, 0, self.col + 1);
            }
            2 | 3 => {
                self.fill_blank(0, self.rows);
                if mode == 3 {
                    self.dropped += self.scrollback.len();
                    self.scrollback.clear();
                }
            }
            _ => {}
        }
    }

    fn fill_blank(&mut self, from: usize, to: usize) {
        let style = self.blank_style();
        for row in &mut self.screen[from..to] {
            row.fill(blank(style));
            Self::repair_wide(row);
        }
    }

    fn erase_line(&mut self, mode: u32) {
        match mode {
            0 => self.erase_cells(self.row, self.col, self.cols),
            1 => self.erase_cells(self.row, 0, self.col + 1),
            2 => self.erase_cells(self.row, 0, self.cols),
            _ => {}
        }
    }

    fn insert_lines(&mut self, n: usize) {
        if self.row < self.top || self.row > self.bottom {
            return;
        }
        let n = n.min(self.bottom - self.row + 1);
        let cut = self.bottom + 1 - n;
        self.screen.drain(cut..cut + n);
        let blanks: Vec<Vec<Cell>> = (0..n).map(|_| self.blank_row()).collect();
        self.screen.splice(self.row..self.row, blanks);
    }

    fn delete_lines(&mut self, n: usize) {
        if self.row < self.top || self.row > self.bottom {
            return;
        }
        let n = n.min(self.bottom - self.row + 1);
        self.screen.drain(self.row..self.row + n);
        let at = self.bottom + 1 - n;
        let blanks: Vec<Vec<Cell>> = (0..n).map(|_| self.blank_row()).collect();
        self.screen.splice(at..at, blanks);
    }

    fn escape(&mut self, ch: char) {
        self.state = State::Ground;
        match ch {
            '[' => {
                self.csi.clear();
                self.state = State::Csi;
            }
            ']' => {
                self.osc_buf.clear();
                self.osc_overflow = false;
                self.state = State::Osc;
            }
            'P' | 'X' | '^' | '_' => self.state = State::StringIgnore,
            '(' | ')' | '*' | '+' => self.state = State::Charset,
            '7' => self.saved = (self.row, self.col, self.style, self.pending_wrap),
            '8' => self.restore_cursor(),
            'D' => self.line_feed(),
            'M' => self.reverse_index(),
            'E' => {
                self.col = 0;
                self.pending_wrap = false;
                self.line_feed();
            }
            'c' => self.full_reset(),
            _ => {}
        }
    }

    fn restore_cursor(&mut self) {
        self.row = self.saved.0.min(self.rows - 1);
        self.col = self.saved.1.min(self.cols - 1);
        self.style = self.saved.2;
        self.pending_wrap = self.saved.3 && self.col == self.cols - 1;
    }

    fn csi_step(&mut self, ch: char) {
        match ch {
            '\x1b' => self.state = State::Escape,
            '\x18' | '\x1a' => self.state = State::Ground,
            '0'..='?' | ' '..='/' | ':' if self.csi.len() < CSI_CAP => self.csi.push(ch),
            '@'..='~' => {
                self.dispatch(ch);
                self.state = State::Ground;
            }
            _ => {}
        }
    }

    /// 把 CSI 参数串拆成「参数 → 子参数」：`38:5:196;1` → `[[38,5,196],[1]]`。
    fn params(&self) -> Vec<Vec<u32>> {
        self.csi
            .trim_start_matches(['<', '=', '>', '?'])
            .split(';')
            .map(|group| {
                group
                    .split(':')
                    .map(|part| {
                        part.chars()
                            .take_while(char::is_ascii_digit)
                            .collect::<String>()
                            .parse()
                            .unwrap_or(0)
                    })
                    .collect()
            })
            .collect()
    }

    fn dispatch(&mut self, final_byte: char) {
        // 私有序列（`?25l` 等）与带中间字节的一律只做模式跟踪 / 应答，不当普通参数用
        let private = self.csi.starts_with(['<', '=', '>', '?']);
        let intermediate = self.csi.chars().any(|c| matches!(c, ' '..='/'));
        if intermediate {
            return;
        }
        if private {
            self.dispatch_private(final_byte);
            return;
        }
        let groups = self.params();
        let params: Vec<u32> = groups.iter().map(|group| group[0]).collect();
        // 计数类参数：缺省或 0 均按 1
        let n = |index: usize| params.get(index).copied().unwrap_or(0).max(1) as usize;
        let first = params.first().copied().unwrap_or(0);
        match final_byte {
            'm' => apply_sgr(&mut self.style, &groups),
            'A' => self.cursor_up(n(0)),
            'B' => self.cursor_down(n(0)),
            'C' => {
                self.pending_wrap = false;
                self.col = self.col.saturating_add(n(0)).min(self.cols - 1);
            }
            'D' => {
                self.pending_wrap = false;
                self.col = self.col.saturating_sub(n(0));
            }
            'E' => {
                self.cursor_down(n(0));
                self.col = 0;
                self.pending_wrap = false;
            }
            'F' => {
                self.cursor_up(n(0));
                self.col = 0;
                self.pending_wrap = false;
            }
            'G' | '`' => {
                self.pending_wrap = false;
                self.col = (n(0) - 1).min(self.cols - 1);
            }
            'd' => {
                self.pending_wrap = false;
                self.row = (n(0) - 1).min(self.rows - 1);
            }
            'H' | 'f' => {
                self.pending_wrap = false;
                self.row = (n(0) - 1).min(self.rows - 1);
                self.col = (n(1) - 1).min(self.cols - 1);
            }
            'J' => {
                self.pending_wrap = false;
                self.erase_display(first);
            }
            'K' => {
                self.pending_wrap = false;
                self.erase_line(first);
            }
            'L' => {
                self.pending_wrap = false;
                self.insert_lines(n(0));
            }
            'M' => {
                self.pending_wrap = false;
                self.delete_lines(n(0));
            }
            '@' => {
                self.pending_wrap = false;
                let count = n(0).min(self.cols - self.col);
                let inserted = vec![blank(self.blank_style()); count];
                self.screen[self.row].splice(self.col..self.col, inserted);
                self.screen[self.row].truncate(self.cols);
                let row = self.row;
                Self::repair_wide(&mut self.screen[row]);
            }
            'P' => {
                self.pending_wrap = false;
                let count = n(0).min(self.cols - self.col);
                let filler = vec![blank(self.blank_style()); count];
                self.screen[self.row].drain(self.col..self.col + count);
                self.screen[self.row].extend(filler);
                let row = self.row;
                Self::repair_wide(&mut self.screen[row]);
            }
            'X' => {
                self.pending_wrap = false;
                self.erase_cells(self.row, self.col, self.col.saturating_add(n(0)));
            }
            'S' => {
                self.pending_wrap = false;
                self.scroll_up(n(0));
            }
            'T' => {
                self.pending_wrap = false;
                self.scroll_down(n(0));
            }
            'r' => self.set_margins(first, params.get(1).copied()),
            's' => self.saved = (self.row, self.col, self.style, self.pending_wrap),
            'u' => self.restore_cursor(),
            // 状态查询：OK / 光标位置（1 起）
            'n' if first == 5 => self.responses.extend_from_slice(b"\x1b[0n"),
            'n' if first == 6 => self
                .responses
                .extend_from_slice(format!("\x1b[{};{}R", self.row + 1, self.col + 1).as_bytes()),
            // 主设备属性：VT100 级
            'c' => self.responses.extend_from_slice(b"\x1b[?1;2c"),
            _ => {}
        }
    }

    /// 私有序列：DEC 模式开关与次设备属性查询。
    fn dispatch_private(&mut self, final_byte: char) {
        if self.csi.starts_with('>') {
            if final_byte == 'c' {
                // 次设备属性：VT100 / xterm 版本 95 / 固件 0
                self.responses.extend_from_slice(b"\x1b[>0;95;0c");
            }
            return;
        }
        if !self.csi.starts_with('?') {
            return;
        }
        match final_byte {
            'c' => self.responses.extend_from_slice(b"\x1b[?1;2c"),
            'h' | 'l' => {
                let on = final_byte == 'h';
                for mode in self.params().iter().map(|group| group[0]) {
                    match mode {
                        1 => self.application_cursor_keys = on,
                        25 => self.cursor_visible = on,
                        2004 => self.bracketed_paste = on,
                        47 | 1047 | 1049 => self.set_alt_screen(on),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn set_alt_screen(&mut self, on: bool) {
        if on == self.alt.is_some() {
            return;
        }
        if on {
            let saved = self.saved;
            self.alt = Some(MainScreen {
                scrollback: std::mem::take(&mut self.scrollback),
                screen: std::mem::replace(
                    &mut self.screen,
                    vec![vec![Cell::default(); self.cols]; self.rows],
                ),
                cols: self.cols,
                rows: self.rows,
                row: self.row,
                col: self.col,
                pending_wrap: self.pending_wrap,
                saved,
                top: self.top,
                bottom: self.bottom,
            });
            self.row = 0;
            self.col = 0;
            self.pending_wrap = false;
            self.top = 0;
            self.bottom = self.rows - 1;
            return;
        }
        if let Some(main) = self.alt.take() {
            let MainScreen {
                mut scrollback,
                mut screen,
                cols: main_cols,
                rows: main_rows,
                row,
                col,
                pending_wrap,
                saved,
                top,
                bottom,
            } = main;
            let resized = (main_cols, main_rows) != (self.cols, self.rows);
            if resized {
                Self::reconcile_grid(
                    &mut screen,
                    &mut scrollback,
                    &mut self.dropped,
                    self.cols,
                    self.rows,
                    true,
                );
            }
            self.scrollback = scrollback;
            self.screen = screen;
            self.row = row.min(self.rows - 1);
            self.col = col.min(self.cols - 1);
            if resized {
                self.pending_wrap = false;
                self.saved = (
                    saved.0.min(self.rows - 1),
                    saved.1.min(self.cols - 1),
                    saved.2,
                    false,
                );
                self.top = 0;
                self.bottom = self.rows - 1;
            } else {
                self.pending_wrap = pending_wrap && self.col == self.cols - 1;
                self.saved = saved;
                let top = top.min(self.rows - 1);
                let bottom = bottom.min(self.rows - 1);
                if top < bottom || self.rows == 1 {
                    self.top = top;
                    self.bottom = bottom;
                } else {
                    self.top = 0;
                    self.bottom = self.rows - 1;
                }
            }
        }
    }

    fn set_margins(&mut self, top: u32, bottom: Option<u32>) {
        let top = top.max(1) as usize - 1;
        let bottom = bottom.map_or(self.rows, |b| b as usize).saturating_sub(1);
        if top < bottom && bottom < self.rows {
            self.top = top;
            self.bottom = bottom;
            self.row = 0;
            self.col = 0;
            self.pending_wrap = false;
        }
    }
}

/// 把一行单元格合并为若干 [`Span`]（全角字符各自成段），并裁掉行尾无底色的空白。
fn collapse(cells: &[Cell]) -> Line {
    let last = cells.iter().rposition(|cell| {
        cell.ch != ' '
            || cell.width != CellWidth::Narrow
            || !cell.marks.is_empty()
            || cell.style.bg.is_some()
            || cell.style.inverse
    });
    let Some(last) = last else {
        return Vec::new();
    };
    let mut line: Line = Vec::new();
    let mut text = String::new();
    let mut start = 0;
    let mut current: Option<Style> = None;
    let mut col = 0;
    let flush = |line: &mut Line, text: &mut String, current: &mut Option<Style>, start: usize| {
        if let Some(style) = current.take() {
            if !text.is_empty() {
                line.push(Span {
                    col: start,
                    text: std::mem::take(text),
                    style,
                    wide: false,
                });
            }
        }
    };
    for cell in &cells[..=last] {
        if cell.width == CellWidth::Continuation {
            // 全角字符的第二列：没有字符，只占位
            col += 1;
            continue;
        }
        // 全角字符各自成段：渲染端按列定位，它后面的内容才不会跟着字体回退的宽度漂移
        let split = cell.width == CellWidth::Wide || current != Some(cell.style);
        if split {
            flush(&mut line, &mut text, &mut current, start);
            start = col;
        }
        if cell.width == CellWidth::Wide {
            line.push(Span {
                col,
                text: format!("{}{}", cell.ch, cell.marks),
                style: cell.style,
                wide: true,
            });
            current = None;
            // 只先计本格：紧随的 Continuation 格再计第二列
            col += 1;
            continue;
        }
        current = Some(cell.style);
        text.push(cell.ch);
        text.push_str(&cell.marks);
        col += 1;
    }
    flush(&mut line, &mut text, &mut current, start);
    line
}

#[cfg(test)]
mod tests;
