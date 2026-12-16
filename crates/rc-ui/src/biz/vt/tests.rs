use super::style::mix;
use super::*;
use crate::biz::terminal::{Cursor, Terminal};

impl VtScreen {
    /// 是否处于行尾延迟换行挂起态。
    pub fn pending_wrap(&self) -> bool {
        self.pending_wrap
    }

    /// 光标是否显示（`?25l` 隐藏）。
    pub fn cursor_visible(&self) -> bool {
        self.cursor_visible
    }

    /// 第 `index` 行（0 起，先是滚动历史再是主屏）的纯文本。
    pub fn line_text(&self, index: usize) -> String {
        if index < self.scrollback.len() {
            return text_of(&self.scrollback[index]);
        }
        self.screen
            .get(index - self.scrollback.len())
            .map_or_else(String::new, |row| text_of(&collapse(row)))
    }

    /// 最近 `max_lines` 行（滚动历史尾部 + 主屏）的纯文本段。
    pub fn render_lines(&self, max_lines: usize) -> Vec<Line> {
        self.render_rows(max_lines)
            .into_iter()
            .map(|row| row.spans)
            .collect()
    }

    /// 最近 `max_lines` 行的渲染数据（滚动历史尾部 + 主屏）；光标行带光标位置。
    pub fn render_rows(&self, max_lines: usize) -> Vec<Row> {
        let skip = self.line_count().saturating_sub(max_lines);
        (skip..self.line_count())
            .map(|index| self.render_row(index).expect("行号来自 line_count 之内"))
            .collect()
    }
}

fn plain(line: &Line) -> String {
    line.iter().map(|span| span.text.as_str()).collect()
}

fn screen(text: &str) -> VtScreen {
    let mut vt = VtScreen::new(20, 4);
    vt.feed(text);
    vt
}

fn render(vt: &VtScreen) -> Vec<String> {
    vt.render_lines(usize::MAX).iter().map(plain).collect()
}

fn cell_of(ch: char) -> Cell {
    Cell {
        ch,
        style: DEFAULT_STYLE,
        width: if char_width(ch) == 2 {
            CellWidth::Wide
        } else {
            CellWidth::Narrow
        },
        marks: String::new(),
    }
}

fn cells_of(text: &str) -> Vec<Cell> {
    let mut cells = vec![Cell::default(); 20];
    for (cell, ch) in cells.iter_mut().zip(text.chars()) {
        *cell = cell_of(ch);
    }
    cells
}

fn spans_of(vt: &VtScreen, row: usize) -> Line {
    vt.render_rows(usize::MAX)[row].spans.clone()
}

#[test]
fn plain_text_and_cursor_return() {
    assert_eq!(
        render(&screen("hello\r\nworld")),
        ["hello", "world", "", ""]
    );
    assert_eq!(render(&screen("10%\r20%"))[0], "20%");
    assert_eq!(render(&screen("abc\u{8}X"))[0], "abX");
    assert_eq!(render(&screen("a\tb"))[0], "a       b");
}

#[test]
fn sgr_colors_split_into_spans() {
    let vt = screen("\x1b[31mred\x1b[0m plain");
    let line = spans_of(&vt, 0);
    assert_eq!(line.len(), 2);
    assert_eq!(line[0].text, "red");
    assert_eq!(line[0].col, 0);
    assert_eq!(line[0].style.fg, Some(Color::Indexed(1)));
    assert_eq!(
        line[0].style.resolve_pair(DEFAULT_FG, DEFAULT_BG).0,
        palette(1)
    );
    assert_eq!(line[1].text, " plain");
    assert_eq!(line[1].col, 3);
    assert_eq!(line[1].style, Style::default());
}

#[test]
fn extended_colors_bold_inverse_dim() {
    let vt = screen("\x1b[1;31mA\x1b[38;5;196mB\x1b[48;2;1;2;3mC\x1b[7mD");
    let line = &spans_of(&vt, 0);
    assert_eq!(plain(line), "ABCD");
    assert_eq!(
        line[0].style.resolve_pair(DEFAULT_FG, DEFAULT_BG).0,
        palette(9)
    );
    assert_eq!(line[1].style.fg, Some(Color::Indexed(196)));
    assert_eq!(
        line[2].style.bg,
        Some(Color::Rgb(Rgb(1, 2, 3))),
        "真彩色背景"
    );
    assert_eq!(
        line[3].style.resolve_pair(DEFAULT_FG, DEFAULT_BG),
        (Rgb(1, 2, 3), palette(196))
    );
    assert_eq!(
        line[2].style.resolve_pair(DEFAULT_FG, DEFAULT_BG),
        (palette(196), Rgb(1, 2, 3))
    );
    let plain_inverse = screen("\x1b[7mx");
    let style = plain_inverse
        .render_rows(usize::MAX)
        .remove(0)
        .spans
        .remove(0)
        .style;
    assert_eq!(
        style.resolve_pair(DEFAULT_FG, DEFAULT_BG),
        (DEFAULT_BG, DEFAULT_FG)
    );
    let dim = screen("\x1b[2;37mx");
    let style = dim.render_rows(usize::MAX).remove(0).spans.remove(0).style;
    assert_eq!(
        style.resolve_pair(DEFAULT_FG, DEFAULT_BG).0,
        mix(palette(7), DEFAULT_BG)
    );
}

#[test]
fn sgr_additions_strike_colon_colors_and_reset_rules() {
    let vt = screen("\x1b[9m\x1b[38:5:196mA\x1b[0m\x1b[48:2:1:2:3mB\x1b[1;2;21m\x1b[22mC");
    let rows = vt.render_rows(usize::MAX);
    let line = &rows[0].spans;
    assert!(line[0].style.strike);
    assert_eq!(line[0].style.fg, Some(Color::Indexed(196)));
    assert_eq!(line[1].style.bg, Some(Color::Rgb(Rgb(1, 2, 3))));
    assert_eq!(
        line[2].style,
        Style {
            bg: Some(Color::Rgb(Rgb(1, 2, 3))),
            underline: true,
            ..Style::default()
        }
    );
    let vt = screen("\x1b[38:2:1:2:3;4mA");
    let style = vt.render_rows(usize::MAX)[0].spans[0].style;
    assert_eq!(style.fg, Some(Color::Rgb(Rgb(1, 2, 3))));
    assert!(style.underline);
}

#[test]
fn erase_display_and_line() {
    assert_eq!(render(&screen("hello\x1b[2Kworld"))[0], "     world");
    assert_eq!(render(&screen("hello\x1b[2K\rworld"))[0], "world");
    assert_eq!(render(&screen("hello\x1b[1Kx"))[0], "     x");
    let vt = screen("aaa\r\nbbb\x1b[2J\x1b[HX");
    assert_eq!(render(&vt), ["X", "", "", ""]);
}

#[test]
fn cursor_addressing_overwrites() {
    let vt = screen("\x1b[2;3HX");
    assert_eq!(render(&vt), ["", "  X", "", ""]);
}

#[test]
fn scrolling_pushes_history() {
    let vt = screen("1\r\n2\r\n3\r\n4\r\n5\r\n6");
    assert_eq!(
        vt.scrollback,
        [cells_of("1"), cells_of("2")].map(|cells| collapse(&cells))
    );
    assert_eq!(render(&vt), ["1", "2", "3", "4", "5", "6"]);
    assert_eq!(SCROLLBACK_CAP, 5000);
    let mut long = VtScreen::new(8, 2);
    for i in 0..(SCROLLBACK_CAP + 10) {
        long.feed(&format!("{i}\r\n"));
    }
    assert_eq!(long.scrollback.len(), SCROLLBACK_CAP);
}

#[test]
fn scroll_region_confines_scrolling() {
    let mut vt = VtScreen::new(4, 4);
    vt.feed("a\r\nb\r\nc\r\nd\x1b[2;3r\x1b[2;1H\n\n");
    assert_eq!(render(&vt), ["a", "c", "", "d"]);

    // CSI M (DL) 必须在滚动区底部补空行，不得把区外的底部状态栏顶上来
    let mut vt_dl = VtScreen::new(4, 4);
    vt_dl.feed("a\r\nb\r\nc\r\nd\x1b[2;3r\x1b[2;1H\x1b[1M");
    assert_eq!(render(&vt_dl), ["a", "c", "", "d"]);
}

#[test]
fn insert_and_delete() {
    assert_eq!(render(&screen("abcdef\x1b[1;1H\x1b[2P"))[0], "cdef");
    assert_eq!(
        render(&screen("abcdef\x1b[1;1H\x1b[2@"))[0],
        "  abcdef".trim_end()
    );
    assert_eq!(render(&screen("abcdef\x1b[1;1H\x1b[3X"))[0], "   def");
}

#[test]
fn osc_parses_title_and_cwd_while_dcs_is_isolated() {
    let vt1 = screen("\x1b]0;窗口标题\x07ok");
    assert_eq!(render(&vt1)[0], "ok");
    assert_eq!(vt1.title(), "窗口标题");

    let vt2 = screen("\x1b]2;build-host\x1b\\\x1b]7;file://MacBook/Users/yii/my%20work\x07ok");
    assert_eq!(render(&vt2)[0], "ok");
    assert_eq!(vt2.title(), "build-host");
    assert_eq!(vt2.cwd(), "/Users/yii/my work");

    assert_eq!(render(&screen("\x1b(B\x1b[5nvisible"))[0], "visible");
    // DCS / APC 必须走 StringIgnore，绝不能污染 OSC 标题或工作目录
    let vt3 = screen("\x1b]0;safe\x07\x1bP0;hacked\x1b\\\x1b_7;file://h/evil\x1b\\ok");
    assert_eq!(render(&vt3)[0], "ok");
    assert_eq!(vt3.title(), "safe");
    assert_eq!(vt3.cwd(), "");
}

#[test]
fn malformed_and_overflowed_osc7_do_not_corrupt_metadata() {
    let mut vt = screen("\x1b]0;init\x07\x1b]7;file://host/valid/dir\x07");
    assert_eq!(vt.title(), "init");
    assert_eq!(vt.cwd(), "/valid/dir");

    // 畸形 OSC 7 忽略，保持原 CWD
    vt.feed("\x1b]7;http://example.com/nope\x07");
    vt.feed("\x1b]7;file://host-without-slash\x07");
    vt.feed("\x1b]7;file://host/\x07");
    assert_eq!(vt.cwd(), "/");

    // 超过 OSC_CAP（4096）的失控 OSC 7 必须整体丢弃，不能用截断前缀覆盖有效目录
    vt.feed("\x1b]7;file://host/safe/path\x07");
    let huge = format!("\x1b]7;file://host/{}\x07", "a".repeat(5000));
    vt.feed(&huge);
    assert_eq!(vt.cwd(), "/safe/path");

    // 溢出后的下一次正常 OSC 仍然可以正常解析（osc_overflow 必须已清零）
    vt.feed("\x1b]7;file://host/after/overflow\x07");
    assert_eq!(vt.cwd(), "/after/overflow");

    // 合法但含控制字符与非法百分号编码的 OSC 7 保持容错
    vt.feed("\x1b]7;file://host/dir%ZZ%20ok\x01\x07");
    assert_eq!(vt.cwd(), "/dir%ZZ ok");
}

#[test]
fn feed_bytes_joins_split_sequences() {
    let mut vt = VtScreen::new(20, 2);
    let bytes = "中x".as_bytes();
    vt.feed_bytes(&bytes[..2]);
    vt.feed_bytes(&bytes[2..]);
    vt.feed_bytes(b"\x1b[3");
    vt.feed_bytes(b"1mred");
    let line = vt.render_lines(usize::MAX).remove(0);
    assert_eq!(plain(&line), "中xred");
    let red = line.iter().find(|span| span.text == "red").expect("红色段");
    assert_eq!(red.style.fg, Some(Color::Indexed(1)));
    assert_eq!(red.col, 3);
}

#[test]
fn render_tail_and_wrap_and_pending_wrap_semantics() {
    let mut vt = VtScreen::new(4, 2);
    vt.feed("abcd");
    assert_eq!(vt.cursor(), (0, 3));
    assert!(vt.pending_wrap());
    // 满行后紧跟 \r\n 不产生多余空行
    vt.feed("\r\nef");
    assert_eq!(render(&vt), ["abcd", "ef"]);
    assert!(!vt.pending_wrap());

    // 连续写满行后再写普通字符才自动换行
    let mut vt2 = VtScreen::new(4, 2);
    vt2.feed("abcdef");
    assert_eq!(render(&vt2), ["abcd", "ef"]);
    let lines = vt2.render_lines(1);
    assert_eq!(plain(&lines[0]), "ef");

    // 满行态 DSR 6n 报告列号合法（<= cols）
    let mut vt3 = VtScreen::new(4, 2);
    vt3.feed("abcd\x1b[6n");
    assert_eq!(vt3.take_responses(), b"\x1b[1;4R".to_vec());

    // 满行态 BS 清除 pending_wrap 并回到最后一格覆写
    let mut vt4 = VtScreen::new(4, 2);
    vt4.feed("abcd\u{8}X");
    assert_eq!(render(&vt4), ["abcX", ""]);
}

#[test]
fn pending_wrap_interacts_correctly_with_save_restore_and_erase_and_terminal() {
    // ESC 7 / ESC 8 保留 pending_wrap
    let mut vt = VtScreen::new(4, 2);
    vt.feed("abcd\x1b7\x1b[2;1Hxy\x1b8Z");
    assert_eq!(render(&vt), ["abcd", "Zy"]);

    // 满行态 EL 0/1/2 与 ED 0/1 必须清除 pending_wrap
    let mut vt_el0 = VtScreen::new(4, 2);
    vt_el0.feed("abcd\x1b[0KZ");
    assert!(!vt_el0.pending_wrap() || vt_el0.cursor() == (0, 3));
    assert_eq!(render(&vt_el0), ["abcZ", ""]);

    let mut vt_el1 = VtScreen::new(4, 2);
    vt_el1.feed("abcd\x1b[1KZ");
    assert_eq!(render(&vt_el1), ["   Z", ""]);

    let mut vt_el2 = VtScreen::new(4, 2);
    vt_el2.feed("abcd\x1b[2KZ");
    assert_eq!(render(&vt_el2), ["   Z", ""]);

    let mut vt_ed0 = VtScreen::new(4, 2);
    vt_ed0.feed("abcd\x1b[0JZ");
    assert_eq!(render(&vt_ed0), ["abcZ", ""]);

    let mut vt_ed1 = VtScreen::new(4, 2);
    vt_ed1.feed("abcd\x1b[1JZ");
    assert_eq!(render(&vt_ed1), ["   Z", ""]);

    // Terminal::cursor_cell 与 selected_text 在 pending_wrap 下合法不越界
    let mut term = Terminal::new(4, 2);
    term.feed_output(b"abcd");
    assert_eq!(term.cursor_cell(), Some((0, 3)));
    let frame = term.frame(Cursor::Solid);
    assert_eq!(frame.rows.len(), 2);
    term.select_at((0, 0), 1);
    term.extend_selection((0, 4));
    assert_eq!(term.selected_text(), "abcd");
}

#[test]
fn wide_characters_take_two_columns_and_stay_on_one_row() {
    let mut vt = VtScreen::new(6, 2);
    vt.feed("中文ab");
    let spans = spans_of(&vt, 0);
    assert_eq!(
        spans
            .iter()
            .map(|span| (span.col, span.text.as_str()))
            .collect::<Vec<_>>(),
        [(0, "中"), (2, "文"), (4, "ab")]
    );
    assert!(spans[0].wide && spans[1].wide && !spans[2].wide);
    assert_eq!(vt.cursor(), (0, 5));
    assert!(vt.pending_wrap());

    let mut vt = VtScreen::new(2, 2);
    vt.feed("a文");
    assert_eq!(vt.cursor(), (1, 1));
    assert!(vt.pending_wrap());
    assert_eq!(spans_of(&vt, 0)[0].text, "a");
    assert_eq!(spans_of(&vt, 1)[0].text, "文");

    // 极端窄屏（cols == 1）写全角字符不应在写前多换一行
    let mut vt_narrow = VtScreen::new(1, 2);
    vt_narrow.feed("中");
    assert_eq!(vt_narrow.cursor(), (0, 0));
    assert!(vt_narrow.pending_wrap());
    assert_eq!(render(&vt_narrow), ["中", ""]);
    vt_narrow.feed("文");
    assert_eq!(render(&vt_narrow), ["中", "文"]);

    let mut vt = VtScreen::new(6, 2);
    vt.feed("中文\x1b[1;1HX");
    assert_eq!(
        spans_of(&vt, 0)
            .iter()
            .map(|span| span.text.as_str())
            .collect::<Vec<_>>(),
        ["X ", "文"]
    );

    let mut vt = VtScreen::new(6, 2);
    vt.feed("中文\x1b[1;2HY");
    assert_eq!(
        spans_of(&vt, 0)
            .iter()
            .map(|span| span.text.as_str())
            .collect::<Vec<_>>(),
        [" Y", "文"]
    );

    let mut vt = VtScreen::new(6, 2);
    vt.feed("中\u{8}\u{8}Z");
    assert_eq!(vt.cursor(), (0, 1));
    assert_eq!(spans_of(&vt, 0)[0].text, "Z");
}

#[test]
fn combining_marks_follow_their_base_and_take_no_column() {
    let mut vt = VtScreen::new(20, 2);
    vt.feed("e\u{301}x");
    assert_eq!(vt.cursor(), (0, 2));
    let spans = spans_of(&vt, 0);
    assert_eq!(spans[0].text, "e\u{301}x");
    vt.feed("\r中\u{309}");
    let spans = spans_of(&vt, 0);
    assert_eq!(
        spans
            .iter()
            .map(|span| span.text.as_str())
            .collect::<Vec<_>>(),
        ["中\u{309}"]
    );
}

#[test]
fn text_helpers_respect_columns() {
    let mut vt = VtScreen::new(10, 2);
    vt.feed("中文ab");
    assert_eq!(vt.line_text(0), "中文ab");
    assert_eq!(text_of(&spans_of(&vt, 0)), "中文ab");
    assert_eq!(clip_cols("中文ab", 0, 2), "中");
    assert_eq!(clip_cols("中文ab", 2, 6), "文ab");
    assert_eq!(clip_cols("中文ab", 1, 3), "文");
    assert_eq!(clip_cols("中文ab", 3, 6), "ab");
    assert_eq!(clip_cols("e\u{301}x", 0, 1), "e\u{301}");
}

#[test]
fn alternate_screen_round_trip_without_history() {
    let mut vt = VtScreen::new(10, 3);
    vt.feed("prompt$ \x1b[?1049h");
    assert_eq!(render(&vt), ["", "", ""]);
    vt.feed("full\x1b[3;1Hscreen\x1b[1;1H");
    assert!(vt.scrollback.is_empty());
    vt.feed("\x1b[?1049l");
    assert_eq!(render(&vt), ["prompt$", "", ""]);
    assert_eq!(vt.cursor(), (0, 8));

    let mut vt = VtScreen::new(10, 2);
    vt.feed("main");
    vt.feed("\x1b[?1049h1\r\n2\r\n3");
    assert!(vt.scrollback.is_empty());
    vt.feed("\x1b[?1049l");
    assert_eq!(vt.line_count(), 2);
}

#[test]
fn resize_inside_alternate_screen_reconciles_main_screen_on_exit() {
    // 进入备用屏后放大尺寸再退出，主屏必须按新尺寸补齐，不能因旧 rows/cols 越界 panic
    let mut term = Terminal::new(6, 2);
    term.feed_output(b"ab\xE4\xB8\xAD\r\nline2");
    term.feed_output(b"\x1b[?1049h");
    term.resize(12, 5);
    term.feed_output(b"alt");
    term.feed_output(b"\x1b[?1049l");
    let frame = term.frame(Cursor::Solid);
    assert_eq!(term.size(), (12, 5));
    assert_eq!(frame.rows.len(), 5);
    // 再继续写满新行并向右下角移动光标，确保每一行长度 == 12、总行数 == 5
    term.feed_output(b"\x1b[5;12HX");
    assert_eq!(term.cursor_cell(), Some((4, 11)));

    // 进入备用屏后缩小尺寸再退出，主屏多余顶行应进入历史、宽字符被截断处必须修好
    let mut vt = VtScreen::new(6, 4);
    vt.feed("row0\r\nrow1\r\nab中\r\nrow3");
    vt.feed("\x1b[?1049h");
    vt.resize(3, 2);
    vt.feed("\x1b[?1049l");
    assert_eq!(vt.size(), (3, 2));
    assert_eq!(vt.screen.len(), 2);
    assert!(vt.screen.iter().all(|r| r.len() == 3));
    assert_eq!(vt.scrollback.len(), 2);
    assert_eq!(vt.line_text(0), "row");
    assert_eq!(vt.line_text(2), "ab");
    assert_eq!(vt.line_text(3), "row");
}

#[test]
fn large_csi_parameters_saturate_without_overflow() {
    let mut vt = VtScreen::new(10, 4);
    vt.feed("hello\x1b[4294967295C\x1b[4294967295B\x1b[4294967295X");
    assert_eq!(vt.cursor(), (3, 9));
}

#[test]
fn dec_modes_are_tracked() {
    let mut vt = VtScreen::new(10, 2);
    assert!(vt.cursor_visible());
    vt.feed("\x1b[?25l");
    assert!(!vt.cursor_visible());
    vt.feed("\x1b[?25h\x1b[?2004h\x1b[?1h");
    assert!(vt.cursor_visible());
    assert!(vt.bracketed_paste());
    assert!(vt.application_cursor_keys());
    vt.feed("\x1bc");
    assert!(!vt.bracketed_paste() && !vt.application_cursor_keys());
}

#[test]
fn queries_are_answered() {
    let mut vt = VtScreen::new(10, 4);
    vt.feed("ab\x1b[6n\x1b[5n\x1b[c\x1b[>c\x1b[?c");
    assert_eq!(
        vt.take_responses(),
        b"\x1b[1;3R\x1b[0n\x1b[?1;2c\x1b[>0;95;0c\x1b[?1;2c".to_vec()
    );
    assert!(vt.take_responses().is_empty());
}

#[test]
fn cursor_is_reported_on_its_row_only() {
    let mut vt = VtScreen::new(6, 3);
    vt.feed("中文\x1b[2;1H\x1b[1;2H");
    let rows = vt.render_rows(usize::MAX);
    assert_eq!(rows[0].cursor, Some((0, true)));
    assert_eq!(rows[1].cursor, None);
    assert_eq!(rows[2].cursor, None);
    vt.feed("\x1b[?25l");
    assert!(vt
        .render_rows(usize::MAX)
        .iter()
        .all(|row| row.cursor.is_none()));
}

#[test]
fn resize_keeps_text_and_clamps_the_cursor() {
    let mut vt = VtScreen::new(10, 4);
    vt.feed("hello\x1b[4;10H");
    vt.resize(4, 2);
    assert_eq!(vt.size(), (4, 2));
    assert_eq!(vt.cursor(), (1, 3));
    assert_eq!(vt.line_count(), 4);
    assert_eq!(vt.line_text(0), "hell");

    let mut vt = VtScreen::new(4, 2);
    vt.feed("ab中");
    vt.resize(3, 2);
    assert_eq!(
        spans_of(&vt, 0)
            .iter()
            .map(|span| span.text.as_str())
            .collect::<Vec<_>>(),
        ["ab"]
    );
    vt.resize(6, 3);
    assert_eq!(vt.size(), (6, 3));
    assert_eq!(vt.line_text(0), "ab");
}

#[test]
fn erasing_half_of_a_wide_character_clears_the_whole_character() {
    let mut vt = VtScreen::new(8, 2);
    vt.feed("中文\x1b[1;2H\x1b[K");
    assert_eq!(vt.line_text(0), "");
    let mut vt = VtScreen::new(8, 2);
    vt.feed("中文\x1b[1;2H\x1b[1X");
    assert_eq!(
        spans_of(&vt, 0)
            .iter()
            .map(|span| (span.col, span.text.as_str()))
            .collect::<Vec<_>>(),
        [(0, "  "), (2, "文")]
    );
    let mut vt = VtScreen::new(8, 2);
    vt.feed("中文\x1b[1;1H\x1b[1X");
    assert_eq!(
        spans_of(&vt, 0)
            .iter()
            .map(|span| (span.col, span.text.as_str()))
            .collect::<Vec<_>>(),
        [(0, "  "), (2, "文")]
    );
}
