//! 更新说明原生 XAML 富文本渲染器（纯 Windows XAML Islands 控件树，零 WebView / 零 `unsafe`）。

use std::fmt;
use std::sync::Arc;

use windows::core::{Interface, Result, HSTRING};
use windows::Foundation::{EventRegistrationToken, IReference, PropertyValue, TypedEventHandler};
use windows::UI::Text::{FontStyle, FontWeights, TextDecorations};
use windows::UI::Xaml::Controls::{
    Border, ColumnDefinition, ContentControl, Grid, Panel, RichTextBlock, RowDefinition,
    ScrollBarVisibility, ScrollMode, ScrollViewer, StackPanel, TextBlock, UIElementCollection,
    ZoomMode,
};
use windows::UI::Xaml::Documents::{
    Hyperlink, HyperlinkClickEventArgs, LineBreak, Paragraph, Run, Span, TextElement,
    UnderlineStyle,
};
use windows::UI::Xaml::Media::{Brush, FontFamily};
use windows::UI::Xaml::{
    CornerRadius, FrameworkElement, GridLength, GridUnitType, HorizontalAlignment, TextWrapping,
    Thickness, UIElement,
};

use super::parse::{parse_markdown, MarkdownDoc, MdBlock, MdInline, MdListItem, MdRun};
use crate::biz::update_check;
use crate::ui::widgets;

/// 空更新说明占位文案（对齐原 `chrome.rs` 文案）。
const EMPTY_NOTES_PLACEHOLDER: &str = "这次更新没有写更新说明";
/// 超限截断时的文末中性提示。
const TRUNCATED_NOTICE: &str = "……（更新说明较长，已截断，请点击「查看发布页面」查看完整内容）";
/// 列表缩进视觉最大层级（防止 352px 窄弹窗把正文挤窄）。
const MAX_VISUAL_LIST_DEPTH: usize = 4;

type LinkCallback = Arc<dyn Fn(String) + Send + Sync>;

/// 更新说明渲染缓存与 `Hyperlink.Click` 事件句柄注册表。
#[derive(Default)]
pub(crate) struct MarkdownRenderCache {
    rendered_notes: Option<String>,
    link_tokens: Vec<(Hyperlink, EventRegistrationToken)>,
}

impl fmt::Debug for MarkdownRenderCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MarkdownRenderCache")
            .field("cached", &self.rendered_notes.is_some())
            .field("link_count", &self.link_tokens.len())
            .finish()
    }
}

impl MarkdownRenderCache {
    /// 显式摘除全部已注册的 `Hyperlink.Click` 回调句柄并清空缓存键（清空视图或 `App::shutdown` 时调用）。
    pub(crate) fn clear_handlers(&mut self) {
        for (hyperlink, token) in self.link_tokens.drain(..) {
            let _ = hyperlink.RemoveClick(token);
        }
        self.rendered_notes = None;
    }
}

/// 复用 `styles.xaml` 浅色表面 Token 的单次渲染画刷与字体集合。
struct Palette {
    text_primary: Brush,
    text_body: Brush,
    text_secondary: Brush,
    link: Brush,
    inline_code: Brush,
    code_bg: Brush,
    code_border: Brush,
    quote_border: Brush,
    divider: Brush,
    mono_font: FontFamily,
}

impl Palette {
    fn new() -> Result<Self> {
        Ok(Self {
            text_primary: widgets::solid_brush("#1D2129")?,
            text_body: widgets::solid_brush("#3B4252")?,
            text_secondary: widgets::solid_brush("#6E7685")?,
            link: widgets::solid_brush("#3370FF")?,
            inline_code: widgets::solid_brush("#2962E8")?,
            code_bg: widgets::solid_brush("#FFFFFF")?,
            code_border: widgets::solid_brush("#E5E7EB")?,
            quote_border: widgets::solid_brush("#D9DEE5")?,
            divider: widgets::solid_brush("#ECEEF2")?,
            mono_font: FontFamily::CreateInstanceWithName(HSTRING::from(
                "Consolas, Cascadia Mono, Courier New",
            ))?,
        })
    }
}

/// 将更新说明 Markdown 渲染到 `host`（内容未变时 O(1) 命中缓存，零重建、不重置滚动）。
///
/// 返回 `Ok(true)` 表示本次重建了内容，`Ok(false)` 表示命中缓存未改动。
pub(crate) fn render_update_notes<F>(
    host: &StackPanel,
    scroll: Option<&ScrollViewer>,
    cache: &mut MarkdownRenderCache,
    raw_notes: &str,
    on_link: F,
) -> Result<bool>
where
    F: Fn(String) + Send + Sync + 'static,
{
    if cache.rendered_notes.as_deref() == Some(raw_notes) {
        return Ok(false);
    }

    let doc = parse_markdown(raw_notes);
    let callback: LinkCallback = Arc::new(on_link);
    let mut staged_links = Vec::new();

    let mount_res =
        build_document_elements(&doc, &callback, &mut staged_links).and_then(|elements| {
            cache.clear_handlers();
            let children = panel_children(host)?;
            children.Clear()?;
            for el in elements {
                children.Append(&el)?;
            }
            Ok(())
        });

    match mount_res {
        Ok(()) => {
            cache.link_tokens = staged_links;
            cache.rendered_notes = Some(raw_notes.to_string());
            reset_scroll_to_top(scroll);
            Ok(true)
        }
        Err(err) => {
            revoke_links(&mut staged_links);
            tracing::warn!("[update] 更新说明 Markdown 富文本渲染失败，回退纯文本：{err}");
            render_plain_fallback(host, scroll, cache, raw_notes)?;
            Ok(true)
        }
    }
}

/// 清空更新说明容器、摘除全部超链接回调并重置缓存。
pub(crate) fn clear_update_notes(host: &StackPanel, cache: &mut MarkdownRenderCache) -> Result<()> {
    cache.clear_handlers();
    panel_children(host)?.Clear()
}

fn revoke_links(links: &mut Vec<(Hyperlink, EventRegistrationToken)>) {
    for (hl, token) in links.drain(..) {
        let _ = hl.RemoveClick(token);
    }
}

fn reset_scroll_to_top(scroll: Option<&ScrollViewer>) {
    let Some(sv) = scroll else {
        return;
    };
    if let Ok(y0) = PropertyValue::CreateDouble(0.0).and_then(|v| v.cast::<IReference<f64>>()) {
        let _ = sv.ChangeViewWithOptionalAnimation(
            Option::<IReference<f64>>::None,
            &y0,
            Option::<IReference<f32>>::None,
            true,
        );
    }
}

fn render_plain_fallback(
    host: &StackPanel,
    scroll: Option<&ScrollViewer>,
    cache: &mut MarkdownRenderCache,
    raw_notes: &str,
) -> Result<()> {
    cache.clear_handlers();
    let children = panel_children(host)?;
    children.Clear()?;

    let plain = update_check::plain_notes(raw_notes);
    let text = if plain.is_empty() {
        EMPTY_NOTES_PLACEHOLDER
    } else {
        &plain
    };
    let tb = TextBlock::new()?;
    tb.SetText(HSTRING::from(text))?;
    tb.SetFontSize(13.0)?;
    tb.SetLineHeight(20.0)?;
    tb.SetTextWrapping(TextWrapping::Wrap)?;
    tb.SetIsTextSelectionEnabled(true)?;
    tb.SetForeground(&widgets::solid_brush("#6E7685")?)?;
    children.Append(&tb.cast::<UIElement>()?)?;

    // 写入缓存，避免下载进度每 250ms 刷新时反复触发失败降级重建
    cache.rendered_notes = Some(raw_notes.to_string());
    reset_scroll_to_top(scroll);
    Ok(())
}

fn build_document_elements(
    doc: &MarkdownDoc,
    on_link: &LinkCallback,
    links: &mut Vec<(Hyperlink, EventRegistrationToken)>,
) -> Result<Vec<UIElement>> {
    let palette = Palette::new()?;
    let mut elements = Vec::new();

    if doc.blocks.is_empty() {
        let tb = TextBlock::new()?;
        tb.SetText(HSTRING::from(EMPTY_NOTES_PLACEHOLDER))?;
        tb.SetFontSize(13.0)?;
        tb.SetLineHeight(20.0)?;
        tb.SetTextWrapping(TextWrapping::Wrap)?;
        tb.SetIsTextSelectionEnabled(true)?;
        tb.SetForeground(&palette.text_secondary)?;
        elements.push(tb.cast::<UIElement>()?);
        return Ok(elements);
    }

    for (idx, block) in doc.blocks.iter().enumerate() {
        elements.push(render_block(
            block,
            &palette,
            on_link,
            links,
            idx == 0,
            false,
            0,
        )?);
    }

    if doc.truncated {
        let notice = TextBlock::new()?;
        notice.SetText(HSTRING::from(TRUNCATED_NOTICE))?;
        notice.SetFontSize(12.0)?;
        notice.SetLineHeight(18.0)?;
        notice.SetTextWrapping(TextWrapping::Wrap)?;
        notice.SetIsTextSelectionEnabled(true)?;
        notice.SetForeground(&palette.text_secondary)?;
        notice.cast::<FrameworkElement>()?.SetMargin(Thickness {
            Left: 0.0,
            Top: 4.0,
            Right: 0.0,
            Bottom: 0.0,
        })?;
        elements.push(notice.cast::<UIElement>()?);
    }

    Ok(elements)
}

fn render_block(
    block: &MdBlock,
    palette: &Palette,
    on_link: &LinkCallback,
    links: &mut Vec<(Hyperlink, EventRegistrationToken)>,
    is_first: bool,
    in_quote: bool,
    list_depth: usize,
) -> Result<UIElement> {
    match block {
        MdBlock::Heading { level, inlines } => {
            render_heading(*level, inlines, palette, on_link, links, is_first)
        }
        MdBlock::Paragraph(inlines) => render_paragraph(inlines, palette, on_link, links, in_quote),
        MdBlock::CodeBlock(code) => render_code_block(code, palette),
        MdBlock::BlockQuote(children) => {
            render_block_quote(children, palette, on_link, links, list_depth)
        }
        MdBlock::List {
            ordered,
            start,
            items,
        } => render_list(
            *ordered, *start, items, palette, on_link, links, in_quote, list_depth,
        ),
        MdBlock::Table { headers, rows } => render_table(headers, rows, palette, on_link, links),
        MdBlock::ThematicBreak => render_thematic_break(palette),
    }
}

fn render_heading(
    level: u8,
    inlines: &[MdInline],
    palette: &Palette,
    on_link: &LinkCallback,
    links: &mut Vec<(Hyperlink, EventRegistrationToken)>,
    is_first: bool,
) -> Result<UIElement> {
    let (font_size, line_height, top_margin, fg) = match level {
        1 => (15.5, 22.5, 8.0, &palette.text_primary),
        2 => (14.5, 21.0, 6.0, &palette.text_primary),
        3 => (13.5, 20.0, 4.0, &palette.text_primary),
        _ => (13.0, 19.5, 2.0, &palette.text_secondary),
    };
    let rtb = create_rich_text_block(font_size, line_height, fg)?;
    rtb.SetFontWeight(FontWeights::SemiBold()?)?;
    let p = build_paragraph_with_inlines(inlines, palette, on_link, links, true)?;
    rtb.Blocks()?.Append(&p)?;

    let margin = Thickness {
        Left: 0.0,
        Top: if is_first { 0.0 } else { top_margin },
        Right: 0.0,
        Bottom: 0.0,
    };

    if level == 1 {
        let border = Border::new()?;
        border.SetBorderBrush(&palette.divider)?;
        border.SetBorderThickness(Thickness {
            Left: 0.0,
            Top: 0.0,
            Right: 0.0,
            Bottom: 1.0,
        })?;
        border.SetPadding(Thickness {
            Left: 0.0,
            Top: 0.0,
            Right: 0.0,
            Bottom: 4.0,
        })?;
        border.cast::<FrameworkElement>()?.SetMargin(margin)?;
        border.SetChild(&rtb.cast::<UIElement>()?)?;
        return border.cast();
    }

    rtb.cast::<FrameworkElement>()?.SetMargin(margin)?;
    rtb.cast()
}

fn render_paragraph(
    inlines: &[MdInline],
    palette: &Palette,
    on_link: &LinkCallback,
    links: &mut Vec<(Hyperlink, EventRegistrationToken)>,
    in_quote: bool,
) -> Result<UIElement> {
    let fg = if in_quote {
        &palette.text_secondary
    } else {
        &palette.text_body
    };
    let rtb = create_rich_text_block(13.0, 20.0, fg)?;
    let p = build_paragraph_with_inlines(inlines, palette, on_link, links, false)?;
    rtb.Blocks()?.Append(&p)?;
    rtb.cast()
}

fn render_code_block(code: &str, palette: &Palette) -> Result<UIElement> {
    let border = Border::new()?;
    border.SetBackground(&palette.code_bg)?;
    border.SetBorderBrush(&palette.code_border)?;
    border.SetBorderThickness(Thickness {
        Left: 1.0,
        Top: 1.0,
        Right: 1.0,
        Bottom: 1.0,
    })?;
    border.SetCornerRadius(CornerRadius {
        TopLeft: 6.0,
        TopRight: 6.0,
        BottomRight: 6.0,
        BottomLeft: 6.0,
    })?;
    border.SetPadding(Thickness {
        Left: 10.0,
        Top: 8.0,
        Right: 10.0,
        Bottom: 8.0,
    })?;

    let sv = create_horizontal_scroll_viewer()?;
    let tb = TextBlock::new()?;
    tb.SetText(HSTRING::from(code))?;
    tb.SetFontFamily(&palette.mono_font)?;
    tb.SetFontSize(11.5)?;
    tb.SetLineHeight(17.0)?;
    tb.SetForeground(&palette.text_primary)?;
    tb.SetTextWrapping(TextWrapping::NoWrap)?;
    tb.SetIsTextSelectionEnabled(true)?;

    sv.cast::<ContentControl>()?.SetContent(&tb)?;
    border.SetChild(&sv.cast::<UIElement>()?)?;
    border.cast()
}

fn render_block_quote(
    children: &[MdBlock],
    palette: &Palette,
    on_link: &LinkCallback,
    links: &mut Vec<(Hyperlink, EventRegistrationToken)>,
    list_depth: usize,
) -> Result<UIElement> {
    let border = Border::new()?;
    border.SetBorderBrush(&palette.quote_border)?;
    border.SetBorderThickness(Thickness {
        Left: 3.0,
        Top: 0.0,
        Right: 0.0,
        Bottom: 0.0,
    })?;
    border.SetPadding(Thickness {
        Left: 10.0,
        Top: 2.0,
        Right: 0.0,
        Bottom: 2.0,
    })?;

    let stack = StackPanel::new()?;
    stack.SetSpacing(4.0)?;
    let stack_children = panel_children(&stack)?;
    for (idx, child) in children.iter().enumerate() {
        stack_children.Append(&render_block(
            child,
            palette,
            on_link,
            links,
            idx == 0,
            true,
            list_depth,
        )?)?;
    }
    border.SetChild(&stack.cast::<UIElement>()?)?;
    border.cast()
}

#[allow(clippy::too_many_arguments)]
fn render_list(
    ordered: bool,
    start: u64,
    items: &[MdListItem],
    palette: &Palette,
    on_link: &LinkCallback,
    links: &mut Vec<(Hyperlink, EventRegistrationToken)>,
    in_quote: bool,
    list_depth: usize,
) -> Result<UIElement> {
    let list_stack = StackPanel::new()?;
    list_stack.SetSpacing(4.0)?;
    if list_depth > 0 && list_depth <= MAX_VISUAL_LIST_DEPTH {
        list_stack
            .cast::<FrameworkElement>()?
            .SetMargin(Thickness {
                Left: 14.0,
                Top: 2.0,
                Right: 0.0,
                Bottom: 0.0,
            })?;
    }

    let list_children = panel_children(&list_stack)?;
    for (idx, item) in items.iter().enumerate() {
        let marker = format_list_marker(ordered, start, idx, list_depth, item.task);
        let row = Grid::new()?;
        row.SetColumnSpacing(6.0)?;

        let col0 = ColumnDefinition::new()?;
        col0.SetWidth(GridLength {
            Value: 1.0,
            GridUnitType: GridUnitType::Auto,
        })?;
        let col1 = ColumnDefinition::new()?;
        col1.SetWidth(GridLength {
            Value: 1.0,
            GridUnitType: GridUnitType::Star,
        })?;
        row.ColumnDefinitions()?.Append(&col0)?;
        row.ColumnDefinitions()?.Append(&col1)?;

        let marker_tb = TextBlock::new()?;
        marker_tb.SetText(HSTRING::from(marker))?;
        marker_tb.SetFontSize(13.0)?;
        marker_tb.SetLineHeight(20.0)?;
        marker_tb.SetForeground(&palette.text_secondary)?;
        Grid::SetColumn(&marker_tb.cast::<FrameworkElement>()?, 0)?;

        let body_stack = StackPanel::new()?;
        body_stack.SetSpacing(4.0)?;
        let body_children = panel_children(&body_stack)?;
        for (b_idx, block) in item.blocks.iter().enumerate() {
            body_children.Append(&render_block(
                block,
                palette,
                on_link,
                links,
                b_idx == 0,
                in_quote,
                list_depth + 1,
            )?)?;
        }
        Grid::SetColumn(&body_stack.cast::<FrameworkElement>()?, 1)?;

        let row_children = grid_children(&row)?;
        row_children.Append(&marker_tb.cast::<UIElement>()?)?;
        row_children.Append(&body_stack.cast::<UIElement>()?)?;
        list_children.Append(&row.cast::<UIElement>()?)?;
    }

    list_stack.cast()
}

fn format_list_marker(
    ordered: bool,
    start: u64,
    idx: usize,
    list_depth: usize,
    task: Option<bool>,
) -> String {
    if let Some(checked) = task {
        return if checked { "☑" } else { "☐" }.to_string();
    }
    if ordered {
        let num = start.saturating_add(idx as u64);
        if list_depth % 2 == 1 && (1..=26).contains(&num) {
            let letter = (b'a' + (num as u8) - 1) as char;
            return format!("{letter}.");
        }
        return format!("{num}.");
    }
    match list_depth {
        0 => "•",
        1 => "◦",
        _ => "▪",
    }
    .to_string()
}

fn render_table(
    headers: &[Vec<MdInline>],
    rows: &[Vec<Vec<MdInline>>],
    palette: &Palette,
    on_link: &LinkCallback,
    links: &mut Vec<(Hyperlink, EventRegistrationToken)>,
) -> Result<UIElement> {
    let col_count = rows
        .iter()
        .map(Vec::len)
        .max()
        .unwrap_or(0)
        .max(headers.len());

    let border = Border::new()?;
    border.SetBackground(&palette.code_bg)?;
    border.SetBorderBrush(&palette.code_border)?;
    border.SetBorderThickness(Thickness {
        Left: 1.0,
        Top: 1.0,
        Right: 1.0,
        Bottom: 1.0,
    })?;
    border.SetCornerRadius(CornerRadius {
        TopLeft: 6.0,
        TopRight: 6.0,
        BottomRight: 6.0,
        BottomLeft: 6.0,
    })?;
    border.SetPadding(Thickness {
        Left: 8.0,
        Top: 6.0,
        Right: 8.0,
        Bottom: 6.0,
    })?;

    let grid = Grid::new()?;
    grid.SetColumnSpacing(12.0)?;
    grid.SetRowSpacing(4.0)?;
    let col_max_width = match col_count {
        1 => 316.0,
        2 => 200.0,
        3 => 150.0,
        _ => 130.0,
    };
    for _ in 0..col_count {
        let col = ColumnDefinition::new()?;
        col.SetWidth(GridLength {
            Value: 1.0,
            GridUnitType: GridUnitType::Auto,
        })?;
        col.SetMaxWidth(col_max_width)?;
        grid.ColumnDefinitions()?.Append(&col)?;
    }

    let has_header = !headers.is_empty();
    let total_rows = (if has_header { 2 } else { 0 }) + rows.len();
    for _ in 0..total_rows {
        let row_def = RowDefinition::new()?;
        row_def.SetHeight(GridLength {
            Value: 1.0,
            GridUnitType: GridUnitType::Auto,
        })?;
        grid.RowDefinitions()?.Append(&row_def)?;
    }

    let children = grid_children(&grid)?;
    let mut row_cursor: i32 = 0;

    if has_header {
        for (col_idx, cell) in headers.iter().enumerate() {
            let rtb = create_rich_text_block(12.5, 18.5, &palette.text_primary)?;
            rtb.SetFontWeight(FontWeights::SemiBold()?)?;
            let p = build_paragraph_with_inlines(cell, palette, on_link, links, true)?;
            rtb.Blocks()?.Append(&p)?;
            let fe = rtb.cast::<FrameworkElement>()?;
            Grid::SetRow(&fe, row_cursor)?;
            Grid::SetColumn(&fe, col_idx as i32)?;
            children.Append(&rtb.cast::<UIElement>()?)?;
        }
        row_cursor += 1;

        let sep = Border::new()?;
        sep.SetBackground(&palette.divider)?;
        let fe = sep.cast::<FrameworkElement>()?;
        fe.SetHeight(1.0)?;
        fe.SetHorizontalAlignment(HorizontalAlignment::Stretch)?;
        Grid::SetRow(&fe, row_cursor)?;
        Grid::SetColumn(&fe, 0)?;
        Grid::SetColumnSpan(&fe, col_count as i32)?;
        children.Append(&sep.cast::<UIElement>()?)?;
        row_cursor += 1;
    }

    for row in rows {
        for (col_idx, cell) in row.iter().enumerate() {
            let rtb = create_rich_text_block(12.5, 18.5, &palette.text_body)?;
            let p = build_paragraph_with_inlines(cell, palette, on_link, links, false)?;
            rtb.Blocks()?.Append(&p)?;
            let fe = rtb.cast::<FrameworkElement>()?;
            Grid::SetRow(&fe, row_cursor)?;
            Grid::SetColumn(&fe, col_idx as i32)?;
            children.Append(&rtb.cast::<UIElement>()?)?;
        }
        row_cursor += 1;
    }

    let sv = create_horizontal_scroll_viewer()?;
    sv.cast::<ContentControl>()?.SetContent(&grid)?;
    border.SetChild(&sv.cast::<UIElement>()?)?;
    border.cast()
}

fn render_thematic_break(palette: &Palette) -> Result<UIElement> {
    let line = Border::new()?;
    line.SetBackground(&palette.divider)?;
    let fe = line.cast::<FrameworkElement>()?;
    fe.SetHeight(1.0)?;
    fe.SetHorizontalAlignment(HorizontalAlignment::Stretch)?;
    fe.SetMargin(Thickness {
        Left: 0.0,
        Top: 4.0,
        Right: 0.0,
        Bottom: 4.0,
    })?;
    line.cast()
}

fn create_rich_text_block(font_size: f64, line_height: f64, fg: &Brush) -> Result<RichTextBlock> {
    let rtb = RichTextBlock::new()?;
    rtb.SetFontSize(font_size)?;
    rtb.SetLineHeight(line_height)?;
    rtb.SetForeground(fg)?;
    rtb.SetTextWrapping(TextWrapping::Wrap)?;
    rtb.SetIsTextSelectionEnabled(true)?;
    Ok(rtb)
}

fn create_horizontal_scroll_viewer() -> Result<ScrollViewer> {
    let sv = ScrollViewer::new()?;
    sv.SetHorizontalScrollBarVisibility(ScrollBarVisibility::Auto)?;
    sv.SetHorizontalScrollMode(ScrollMode::Auto)?;
    sv.SetVerticalScrollBarVisibility(ScrollBarVisibility::Disabled)?;
    sv.SetVerticalScrollMode(ScrollMode::Disabled)?;
    sv.SetZoomMode(ZoomMode::Disabled)?;
    Ok(sv)
}

fn build_paragraph_with_inlines(
    inlines: &[MdInline],
    palette: &Palette,
    on_link: &LinkCallback,
    links: &mut Vec<(Hyperlink, EventRegistrationToken)>,
    inherit_bold: bool,
) -> Result<Paragraph> {
    let paragraph = Paragraph::new()?;
    let target = paragraph.Inlines()?;
    for item in inlines {
        match item {
            MdInline::Run(run_spec) => {
                let run = build_run(run_spec, palette, inherit_bold, false)?;
                target.Append(&run)?;
            }
            MdInline::Link { url, runs } => {
                if runs.is_empty() {
                    continue;
                }
                let hl = Hyperlink::new()?;
                hl.cast::<TextElement>()?.SetForeground(&palette.link)?;
                hl.SetUnderlineStyle(UnderlineStyle::Single)?;
                let hl_inlines = hl.cast::<Span>()?.Inlines()?;
                for r in runs {
                    let run = build_run(r, palette, inherit_bold, true)?;
                    hl_inlines.Append(&run)?;
                }
                let cb = Arc::clone(on_link);
                let click_url = url.clone();
                let token = hl.Click(
                    TypedEventHandler::<Hyperlink, HyperlinkClickEventArgs>::new(move |_, _| {
                        cb(click_url.clone());
                        Ok(())
                    }),
                )?;
                links.push((hl.clone(), token));
                target.Append(&hl)?;
            }
            MdInline::LineBreak => {
                target.Append(&LineBreak::new()?)?;
            }
        }
    }
    Ok(paragraph)
}

fn build_run(spec: &MdRun, palette: &Palette, inherit_bold: bool, in_link: bool) -> Result<Run> {
    let run = Run::new()?;
    run.SetText(HSTRING::from(spec.text.as_str()))?;
    let te = run.cast::<TextElement>()?;
    if spec.bold {
        te.SetFontWeight(FontWeights::SemiBold()?)?;
        if !in_link && !inherit_bold {
            te.SetForeground(&palette.text_primary)?;
        }
    }
    if spec.italic {
        te.SetFontStyle(FontStyle::Italic)?;
    }
    if spec.strikethrough {
        te.SetTextDecorations(TextDecorations::Strikethrough)?;
    }
    if spec.code {
        te.SetFontFamily(&palette.mono_font)?;
        te.SetFontSize(12.0)?;
        if !in_link {
            te.SetForeground(&palette.inline_code)?;
        }
    }
    Ok(run)
}

fn panel_children(panel: &StackPanel) -> Result<UIElementCollection> {
    panel.cast::<Panel>()?.Children()
}

fn grid_children(grid: &Grid) -> Result<UIElementCollection> {
    grid.cast::<Panel>()?.Children()
}
