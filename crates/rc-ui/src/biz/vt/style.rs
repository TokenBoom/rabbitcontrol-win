//! VT 颜色、样式、调色板、列宽与文本段（[`Span`]）工具。

use unicode_width::UnicodeWidthChar;

/// 默认前景色（与会话窗口的深色令牌一致，偏冷的浅灰）。
pub const DEFAULT_FG: Rgb = Rgb(0xE6, 0xED, 0xF3);
/// 默认背景色（与会话窗口里终端画面的底色 `DarkTerminalBrush` 一致）。
pub const DEFAULT_BG: Rgb = Rgb(0x0C, 0x0F, 0x14);
/// 光标颜色（品牌蓝，与会话窗口的强调色一致）。
pub const CURSOR: Rgb = Rgb(0x34, 0x6C, 0xFF);
/// 选区底色（品牌蓝叠在终端底色上约三成）。
pub const SELECTION: Rgb = Rgb(0x22, 0x35, 0x6F);

/// 默认样式（全属性关闭）。
pub(super) const DEFAULT_STYLE: Style = Style {
    fg: None,
    bg: None,
    bold: false,
    dim: false,
    italic: false,
    underline: false,
    strike: false,
    inverse: false,
};

/// RGB 颜色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    /// `0xRRGGBB`（供 XAML 画刷）。
    pub const fn to_hex(self) -> u32 {
        ((self.0 as u32) << 16) | ((self.1 as u32) << 8) | self.2 as u32
    }
}

/// 终端调色板索引或真彩色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    /// 0–255 调色板索引。
    Indexed(u8),
    /// 真彩色。
    Rgb(Rgb),
}

/// 单元格样式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    /// 前景色；`None` = 默认。
    pub fg: Option<Color>,
    /// 背景色；`None` = 默认。
    pub bg: Option<Color>,
    /// 粗体（标准 8 色同时提亮为亮色）。
    pub bold: bool,
    /// 暗淡。
    pub dim: bool,
    /// 斜体。
    pub italic: bool,
    /// 下划线。
    pub underline: bool,
    /// 删除线。
    pub strike: bool,
    /// 反显（前景背景交换）。
    pub inverse: bool,
}

impl Default for Style {
    fn default() -> Self {
        DEFAULT_STYLE
    }
}

impl Style {
    /// 前景 / 背景色对：反显交换两者，粗体提亮标准色，暗淡把前景向背景折半。
    pub fn resolve_pair(self, default_fg: Rgb, default_bg: Rgb) -> (Rgb, Rgb) {
        let fg = self.fg.map_or(default_fg, |c| Self::resolve(c, self.bold));
        let bg = self.bg.map_or(default_bg, |c| Self::resolve(c, false));
        let (fg, bg) = if self.inverse { (bg, fg) } else { (fg, bg) };
        if self.dim {
            (mix(fg, bg), bg)
        } else {
            (fg, bg)
        }
    }

    fn resolve(color: Color, bold: bool) -> Rgb {
        match color {
            Color::Rgb(rgb) => rgb,
            Color::Indexed(n) => palette(if bold && n < 8 { n + 8 } else { n }),
        }
    }
}

/// xterm 256 色调色板；前 16 色是深色底上辨识度高的现代配色（同 GitHub Dark）。
pub fn palette(index: u8) -> Rgb {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    const BASIC: [Rgb; 16] = [
        Rgb(0x5C, 0x67, 0x73),
        Rgb(0xFF, 0x7B, 0x72),
        Rgb(0x3F, 0xB9, 0x50),
        Rgb(0xD2, 0x99, 0x22),
        Rgb(0x58, 0xA6, 0xFF),
        Rgb(0xBC, 0x8C, 0xFF),
        Rgb(0x39, 0xC5, 0xCF),
        Rgb(0xB1, 0xBA, 0xC4),
        Rgb(0x7D, 0x87, 0x94),
        Rgb(0xFF, 0xA1, 0x98),
        Rgb(0x56, 0xD3, 0x64),
        Rgb(0xE3, 0xB3, 0x41),
        Rgb(0x79, 0xC0, 0xFF),
        Rgb(0xD2, 0xA8, 0xFF),
        Rgb(0x56, 0xD4, 0xDD),
        Rgb(0xF0, 0xF6, 0xFC),
    ];
    match index {
        0..=15 => BASIC[index as usize],
        16..=231 => {
            let i = index - 16;
            Rgb(
                LEVELS[(i / 36) as usize],
                LEVELS[((i % 36) / 6) as usize],
                LEVELS[(i % 6) as usize],
            )
        }
        gray => {
            let v = 8 + (gray - 232) * 10;
            Rgb(v, v, v)
        }
    }
}

/// 按通道线性混合 `a`、`b`（`t` = 0 取 `a`，1 取 `b`）。
pub fn blend(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let channel = |x: u8, y: u8| (f32::from(x) * (1.0 - t) + f32::from(y) * t).round() as u8;
    Rgb(channel(a.0, b.0), channel(a.1, b.1), channel(a.2, b.2))
}

pub(super) fn mix(a: Rgb, b: Rgb) -> Rgb {
    blend(a, b, 0.5)
}

/// 字符占的列数：全角 2、半角 1、组合字符与控制字符 0。
pub fn char_width(ch: char) -> usize {
    if ch.is_control() {
        return 0;
    }
    ch.width().unwrap_or(0)
}

/// 列上一段同一样式的文本。
///
/// `wide` 为真时 `text` 恰好一个全角字符（占 2 列）；否则每个字符占 1 列。
/// 组合字符跟随所属字符，含在 `text` 里。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    /// 起始列（0 起）。
    pub col: usize,
    /// 文本。
    pub text: String,
    /// 样式。
    pub style: Style,
    /// 是否恰好一个全角字符。
    pub wide: bool,
}

impl Span {
    /// 占的列数（组合字符不占列）。
    pub fn cols(&self) -> usize {
        if self.wide {
            2
        } else {
            self.text.chars().map(char_width).sum()
        }
    }
}

/// 一行文本（若干 [`Span`]）。
pub type Line = Vec<Span>;

/// 一行的渲染数据：若干段 + 可选的光标位置（列、是否落在全角字符上）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// 文本段。
    pub spans: Line,
    /// 光标所在的列与它是否落在全角字符上；这一行没有光标时为 `None`。
    pub cursor: Option<(usize, bool)>,
}

/// 把一行拼成纯文本（段之间的空隙补空格；全角字符后面留出它占的第二列）。
pub fn text_of(line: &Line) -> String {
    let mut out = String::new();
    let mut col = 0;
    for span in line {
        while col < span.col {
            out.push(' ');
            col += 1;
        }
        out.push_str(&span.text);
        col += span.cols();
    }
    out
}

/// 取一行文本里落在列区间 `[start, end)` 的部分（按显示列裁剪，全角字符只算在起始列）。
pub fn clip_cols(text: &str, start: usize, end: usize) -> String {
    let mut out = String::new();
    let mut col = 0;
    let mut included = false;
    for ch in text.chars() {
        let width = char_width(ch);
        if width > 0 && col >= end {
            break;
        }
        if width == 0 {
            // 组合字符属于前一个字符：前一个在选区里它才在（选区边界上的组合字符也要带上）
            if included {
                out.push(ch);
            }
            continue;
        }
        included = col >= start && col < end;
        if included {
            out.push(ch);
        }
        col += width;
    }
    out
}

/// 应用一组 SGR 参数到当前样式。
pub(super) fn apply_sgr(style: &mut Style, groups: &[Vec<u32>]) {
    let mut i = 0;
    while i < groups.len() {
        let p = groups[i][0];
        match p {
            0 => *style = Style::default(),
            1 => style.bold = true,
            2 => style.dim = true,
            3 => style.italic = true,
            4 => {
                style.underline = groups
                    .get(i)
                    .is_none_or(|group| group.len() < 2 || !matches!(group[1], 0 | 24 | 27))
            }
            5 | 6 | 8 => {} // 闪烁 / 隐藏：不影响静态显示
            7 => style.inverse = true,
            9 => style.strike = true,
            21 => style.underline = true,
            22 => {
                style.bold = false;
                style.dim = false;
            }
            23 => style.italic = false,
            24 => style.underline = false,
            27 => style.inverse = false,
            29 => style.strike = false,
            30..=37 => style.fg = Some(Color::Indexed((p - 30) as u8)),
            39 => style.fg = None,
            40..=47 => style.bg = Some(Color::Indexed((p - 40) as u8)),
            49 => style.bg = None,
            90..=97 => style.fg = Some(Color::Indexed((p - 82) as u8)),
            100..=107 => style.bg = Some(Color::Indexed((p - 92) as u8)),
            38 | 48 => {
                // 冒号形式（`38:5:n` / `38:2:r:g:b`）子参数都在本组里；
                // 分号形式的后续参数最多看 4 个（`2 r g b`）
                let (color, skip) = if groups[i].len() > 1 {
                    (extended_color(&groups[i][1..]), 0)
                } else {
                    let tail: Vec<u32> = groups
                        .iter()
                        .skip(i + 1)
                        .take(4)
                        .map(|group| group[0])
                        .collect();
                    let skip = extended_color_len(&tail);
                    (extended_color(&tail), skip)
                };
                if let Some(color) = color {
                    if p == 38 {
                        style.fg = Some(color);
                    } else {
                        style.bg = Some(color);
                    }
                }
                i += skip;
            }
            _ => {}
        }
        i += 1;
    }
}

/// 扩展颜色的参数体：`5 n`（256 色）或 `2 r g b`（真彩色）。
fn extended_color(params: &[u32]) -> Option<Color> {
    match params {
        [5, n, ..] => Some(Color::Indexed(*n as u8)),
        [2, r, g, b] => Some(Color::Rgb(Rgb(*r as u8, *g as u8, *b as u8))),
        // 真彩色多一个色彩空间占位（ITU T.416，常为空 → 0）
        [2, _, r, g, b] => Some(Color::Rgb(Rgb(*r as u8, *g as u8, *b as u8))),
        _ => None,
    }
}

/// 分号形式下扩展颜色占掉的后续参数个数。
fn extended_color_len(params: &[u32]) -> usize {
    match params {
        [5, ..] => 2,
        [2, ..] => 4,
        _ => 0,
    }
}
