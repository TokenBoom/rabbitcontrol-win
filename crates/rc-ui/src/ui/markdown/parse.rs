//! 纯 Rust Markdown 解析器（零 `windows` 依赖，面向更新说明弹窗的有界安全 IR）。

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use super::url::is_safe_https_url;

/// 输入字节上限（64 KiB，按 UTF-8 字符边界安全截断）。
pub(super) const MAX_INPUT_BYTES: usize = 64 * 1024;
/// 最多解析出的块级节点数（含嵌套子块）。
pub(super) const MAX_BLOCKS: usize = 400;
/// 引用 / 列表最大容器嵌套深度；超出部分展平为平级块且保持栈配平。
pub(super) const MAX_NESTING_DEPTH: usize = 6;
/// 单个块 / 单元格最多容纳的行内节点数。
pub(super) const MAX_INLINES_PER_BLOCK: usize = 256;
/// 表格最大列数；超宽表格自动降级为行段落，避免窄弹窗列宽挤爆。
pub(super) const MAX_TABLE_COLS: usize = 6;
/// 表格正文最大行数；超长截断并标记 `truncated`。
pub(super) const MAX_TABLE_ROWS: usize = 40;

/// 解析后的文档中间表示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MarkdownDoc {
    pub(super) blocks: Vec<MdBlock>,
    pub(super) truncated: bool,
}

/// 块级节点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MdBlock {
    Heading {
        level: u8,
        inlines: Vec<MdInline>,
    },
    Paragraph(Vec<MdInline>),
    CodeBlock(String),
    BlockQuote(Vec<MdBlock>),
    List {
        ordered: bool,
        start: u64,
        items: Vec<MdListItem>,
    },
    Table {
        headers: Vec<Vec<MdInline>>,
        rows: Vec<Vec<Vec<MdInline>>>,
    },
    ThematicBreak,
}

/// 列表项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MdListItem {
    pub(super) task: Option<bool>,
    pub(super) blocks: Vec<MdBlock>,
}

/// 行内节点。`Link` 内仅允许 `Vec<MdRun>`，从类型上杜绝嵌套超链接。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MdInline {
    Run(MdRun),
    Link { url: String, runs: Vec<MdRun> },
    LineBreak,
}

/// 带扁平样式标志的文本段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MdRun {
    pub(super) text: String,
    pub(super) bold: bool,
    pub(super) italic: bool,
    pub(super) strikethrough: bool,
    pub(super) code: bool,
}

impl MdRun {
    fn same_style(&self, other: &Self) -> bool {
        self.bold == other.bold
            && self.italic == other.italic
            && self.strikethrough == other.strikethrough
            && self.code == other.code
    }
}

/// 解析更新说明 Markdown 文本为有界安全的中间表示。
pub(super) fn parse_markdown(input: &str) -> MarkdownDoc {
    let (bounded, input_truncated) = slice_utf8_prefix(input, MAX_INPUT_BYTES);
    let mut state = ParserState::new(input_truncated);
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_TABLES;
    for event in Parser::new_ext(bounded, options) {
        state.handle_event(event);
        if state.hit_block_limit {
            break;
        }
    }
    state.finish()
}

fn slice_utf8_prefix(input: &str, max_bytes: usize) -> (&str, bool) {
    if input.len() <= max_bytes {
        return (input, false);
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    (&input[..end], true)
}

enum Container {
    Root(Vec<MdBlock>),
    BlockQuote(Vec<MdBlock>),
    List {
        ordered: bool,
        start: u64,
        items: Vec<MdListItem>,
    },
    ListItem {
        task: Option<bool>,
        blocks: Vec<MdBlock>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverflowTag {
    BlockQuote,
    List,
    Item,
}

enum Leaf {
    Heading {
        level: u8,
        inlines: Vec<MdInline>,
    },
    Paragraph {
        inlines: Vec<MdInline>,
        allow_task_marker: bool,
    },
    CodeBlock(String),
    HtmlBlock(String),
    Table {
        headers: Vec<Vec<MdInline>>,
        rows: Vec<Vec<Vec<MdInline>>>,
        in_head: bool,
        current_row: Vec<Vec<MdInline>>,
        current_cell: Option<Vec<MdInline>>,
    },
}

struct ActiveLink {
    url: Option<String>,
    runs: Vec<MdRun>,
}

struct ParserState {
    containers: Vec<Container>,
    overflow_tags: Vec<OverflowTag>,
    leaf: Option<Leaf>,
    /// 紧缩列表项（或展平溢出项）内没有 `Paragraph` 包裹的行内暂存缓冲。
    pending_inlines: Vec<MdInline>,
    bold_depth: u32,
    italic_depth: u32,
    strike_depth: u32,
    link_depth: u32,
    active_link: Option<ActiveLink>,
    image_depth: u32,
    total_blocks: usize,
    hit_block_limit: bool,
    truncated: bool,
}

impl ParserState {
    fn new(truncated: bool) -> Self {
        Self {
            containers: vec![Container::Root(Vec::new())],
            overflow_tags: Vec::new(),
            leaf: None,
            pending_inlines: Vec::new(),
            bold_depth: 0,
            italic_depth: 0,
            strike_depth: 0,
            link_depth: 0,
            active_link: None,
            image_depth: 0,
            total_blocks: 0,
            hit_block_limit: false,
            truncated,
        }
    }

    fn container_depth(&self) -> usize {
        self.containers.len().saturating_sub(1)
    }

    fn handle_event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.on_start(tag),
            Event::End(tag_end) => self.on_end(tag_end),
            Event::Text(text) => self.on_text(&text),
            Event::Code(code) => self.on_inline_code(&code),
            Event::Html(html) => self.on_html(&html),
            Event::InlineHtml(html) => self.on_inline_html(&html),
            Event::SoftBreak | Event::HardBreak => self.on_line_break(),
            Event::Rule => {
                self.flush_pending_inlines();
                self.push_block(MdBlock::ThematicBreak);
            }
            Event::TaskListMarker(checked) => self.on_task_marker(checked),
            Event::FootnoteReference(label) => {
                self.push_styled_text(&format!("[^{label}]"), false);
            }
            Event::InlineMath(math) | Event::DisplayMath(math) => {
                self.push_styled_text(&math, true);
            }
        }
    }

    fn on_start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                self.flush_pending_inlines();
                let allow_task_marker = self.overflow_tags.is_empty()
                    && matches!(
                        self.containers.last(),
                        Some(Container::ListItem { task: None, blocks }) if blocks.is_empty()
                    );
                self.leaf = Some(Leaf::Paragraph {
                    inlines: Vec::new(),
                    allow_task_marker,
                });
            }
            Tag::Heading { level, .. } => {
                self.flush_pending_inlines();
                self.leaf = Some(Leaf::Heading {
                    level: heading_level_u8(level),
                    inlines: Vec::new(),
                });
            }
            Tag::CodeBlock(_) => {
                self.flush_pending_inlines();
                self.leaf = Some(Leaf::CodeBlock(String::new()));
            }
            Tag::HtmlBlock => {
                self.flush_pending_inlines();
                self.leaf = Some(Leaf::HtmlBlock(String::new()));
            }
            Tag::BlockQuote(_) => {
                self.flush_pending_inlines();
                if self.container_depth() >= MAX_NESTING_DEPTH || !self.overflow_tags.is_empty() {
                    self.overflow_tags.push(OverflowTag::BlockQuote);
                } else {
                    self.containers.push(Container::BlockQuote(Vec::new()));
                }
            }
            Tag::List(start_opt) => {
                self.flush_pending_inlines();
                if self.container_depth() >= MAX_NESTING_DEPTH || !self.overflow_tags.is_empty() {
                    self.overflow_tags.push(OverflowTag::List);
                } else {
                    self.containers.push(Container::List {
                        ordered: start_opt.is_some(),
                        start: start_opt.unwrap_or(1),
                        items: Vec::new(),
                    });
                }
            }
            Tag::Item => {
                self.flush_pending_inlines();
                if self.overflow_tags.last() == Some(&OverflowTag::List) {
                    self.overflow_tags.push(OverflowTag::Item);
                } else {
                    self.containers.push(Container::ListItem {
                        task: None,
                        blocks: Vec::new(),
                    });
                }
            }
            Tag::Table(_) => {
                self.flush_pending_inlines();
                self.leaf = Some(Leaf::Table {
                    headers: Vec::new(),
                    rows: Vec::new(),
                    in_head: false,
                    current_row: Vec::new(),
                    current_cell: None,
                });
            }
            Tag::TableHead => {
                if let Some(Leaf::Table {
                    in_head,
                    current_row,
                    ..
                }) = self.leaf.as_mut()
                {
                    *in_head = true;
                    current_row.clear();
                }
            }
            Tag::TableRow => {
                if let Some(Leaf::Table { current_row, .. }) = self.leaf.as_mut() {
                    current_row.clear();
                }
            }
            Tag::TableCell => {
                if let Some(Leaf::Table { current_cell, .. }) = self.leaf.as_mut() {
                    *current_cell = Some(Vec::new());
                }
            }
            Tag::Strong => self.bold_depth = self.bold_depth.saturating_add(1),
            Tag::Emphasis => self.italic_depth = self.italic_depth.saturating_add(1),
            Tag::Strikethrough => self.strike_depth = self.strike_depth.saturating_add(1),
            Tag::Link { dest_url, .. } => {
                if self.link_depth == 0 {
                    self.active_link = Some(ActiveLink {
                        url: is_safe_https_url(&dest_url),
                        runs: Vec::new(),
                    });
                }
                self.link_depth = self.link_depth.saturating_add(1);
            }
            Tag::Image { .. } => {
                self.image_depth = self.image_depth.saturating_add(1);
            }
            Tag::FootnoteDefinition(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::Superscript
            | Tag::Subscript
            | Tag::MetadataBlock(_) => {}
        }
    }

    fn on_end(&mut self, tag_end: TagEnd) {
        match tag_end {
            TagEnd::Paragraph => {
                self.flush_active_link();
                if let Some(Leaf::Paragraph { inlines, .. }) = self.leaf.take() {
                    if !inlines.is_empty() {
                        self.push_block(MdBlock::Paragraph(inlines));
                    }
                }
            }
            TagEnd::Heading(_) => {
                self.flush_active_link();
                if let Some(Leaf::Heading { level, inlines }) = self.leaf.take() {
                    if !inlines.is_empty() {
                        self.push_block(MdBlock::Heading { level, inlines });
                    }
                }
            }
            TagEnd::CodeBlock => {
                if let Some(Leaf::CodeBlock(mut code)) = self.leaf.take() {
                    if code.ends_with('\n') {
                        code.pop();
                    }
                    if code.ends_with('\r') {
                        code.pop();
                    }
                    self.push_block(MdBlock::CodeBlock(code));
                }
            }
            TagEnd::HtmlBlock => {
                if let Some(Leaf::HtmlBlock(raw)) = self.leaf.take() {
                    let trimmed = raw.trim();
                    if !trimmed.is_empty() {
                        self.push_block(MdBlock::Paragraph(vec![MdInline::Run(MdRun {
                            text: trimmed.to_string(),
                            bold: false,
                            italic: false,
                            strikethrough: false,
                            code: false,
                        })]));
                    }
                }
            }
            TagEnd::BlockQuote(_) => {
                self.flush_pending_inlines();
                if self.overflow_tags.last() == Some(&OverflowTag::BlockQuote) {
                    self.overflow_tags.pop();
                    return;
                }
                if let Some(Container::BlockQuote(blocks)) = self.pop_non_root_container() {
                    if !blocks.is_empty() {
                        self.attach_block_to_parent(MdBlock::BlockQuote(blocks));
                    }
                }
            }
            TagEnd::List(_) => {
                self.flush_pending_inlines();
                if self.overflow_tags.last() == Some(&OverflowTag::List) {
                    self.overflow_tags.pop();
                    return;
                }
                if let Some(Container::List {
                    ordered,
                    start,
                    items,
                }) = self.pop_non_root_container()
                {
                    if !items.is_empty() {
                        self.attach_block_to_parent(MdBlock::List {
                            ordered,
                            start,
                            items,
                        });
                    }
                }
            }
            TagEnd::Item => {
                self.flush_pending_inlines();
                if self.overflow_tags.last() == Some(&OverflowTag::Item) {
                    self.overflow_tags.pop();
                    return;
                }
                if let Some(Container::ListItem { task, blocks }) = self.pop_non_root_container() {
                    self.push_list_item(task, blocks);
                }
            }
            TagEnd::TableCell => {
                self.flush_active_link();
                if let Some(Leaf::Table {
                    current_row,
                    current_cell,
                    ..
                }) = self.leaf.as_mut()
                {
                    let cell = current_cell.take().unwrap_or_default();
                    current_row.push(cell);
                }
            }
            TagEnd::TableHead => {
                if let Some(Leaf::Table {
                    headers,
                    in_head,
                    current_row,
                    ..
                }) = self.leaf.as_mut()
                {
                    *headers = std::mem::take(current_row);
                    *in_head = false;
                }
            }
            TagEnd::TableRow => {
                let mut hit_row_limit = false;
                if let Some(Leaf::Table {
                    rows,
                    in_head,
                    current_row,
                    ..
                }) = self.leaf.as_mut()
                {
                    let row = std::mem::take(current_row);
                    if !*in_head {
                        if rows.len() < MAX_TABLE_ROWS {
                            rows.push(row);
                        } else {
                            hit_row_limit = true;
                        }
                    }
                }
                if hit_row_limit {
                    self.truncated = true;
                }
            }
            TagEnd::Table => {
                if let Some(Leaf::Table { headers, rows, .. }) = self.leaf.take() {
                    self.push_table_or_degrade(headers, rows);
                }
            }
            TagEnd::Strong => self.bold_depth = self.bold_depth.saturating_sub(1),
            TagEnd::Emphasis => self.italic_depth = self.italic_depth.saturating_sub(1),
            TagEnd::Strikethrough => self.strike_depth = self.strike_depth.saturating_sub(1),
            TagEnd::Link => {
                if self.link_depth > 0 {
                    self.link_depth -= 1;
                    if self.link_depth == 0 {
                        self.flush_active_link();
                    }
                }
            }
            TagEnd::Image => {
                self.image_depth = self.image_depth.saturating_sub(1);
            }
            TagEnd::FootnoteDefinition
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition
            | TagEnd::Superscript
            | TagEnd::Subscript
            | TagEnd::MetadataBlock(_) => {}
        }
    }

    fn on_text(&mut self, text: &str) {
        if let Some(Leaf::CodeBlock(buf)) = self.leaf.as_mut() {
            buf.push_str(text);
            return;
        }
        if let Some(Leaf::HtmlBlock(buf)) = self.leaf.as_mut() {
            buf.push_str(text);
            return;
        }
        // 独立图片不拉取、不展示冗余 alt；位于链接内的徽标图片保留 alt 以便链接可点。
        if self.image_depth > 0 && self.link_depth == 0 {
            return;
        }
        self.push_styled_text(text, false);
    }

    fn on_inline_code(&mut self, code: &str) {
        if self.image_depth > 0 && self.link_depth == 0 {
            return;
        }
        self.push_styled_text(code, true);
    }

    fn on_html(&mut self, html: &str) {
        if let Some(Leaf::HtmlBlock(buf)) = self.leaf.as_mut() {
            buf.push_str(html);
        } else {
            self.push_styled_text(html, false);
        }
    }

    fn on_inline_html(&mut self, html: &str) {
        if self.image_depth > 0 && self.link_depth == 0 {
            return;
        }
        self.push_styled_text(html, false);
    }

    fn on_line_break(&mut self) {
        if self.image_depth > 0 && self.link_depth == 0 {
            return;
        }
        if self.active_link.is_some() {
            self.push_styled_text(" ", false);
            return;
        }
        self.push_inline(MdInline::LineBreak);
    }

    fn on_task_marker(&mut self, checked: bool) {
        if self.overflow_tags.is_empty() {
            let in_first_para = matches!(
                self.leaf,
                Some(Leaf::Paragraph {
                    allow_task_marker: true,
                    ..
                })
            );
            let at_item_start = self.leaf.is_none() && self.pending_inlines.is_empty();
            if at_item_start || in_first_para {
                if let Some(Container::ListItem { task, blocks }) = self.containers.last_mut() {
                    if task.is_none() && blocks.is_empty() {
                        *task = Some(checked);
                        if let Some(Leaf::Paragraph {
                            allow_task_marker, ..
                        }) = self.leaf.as_mut()
                        {
                            *allow_task_marker = false;
                        }
                        return;
                    }
                }
            }
        }
        self.push_styled_text(if checked { "[x] " } else { "[ ] " }, false);
    }

    fn push_styled_text(&mut self, text: &str, code: bool) {
        if text.is_empty() {
            return;
        }
        let run = MdRun {
            text: text.to_string(),
            bold: self.bold_depth > 0,
            italic: self.italic_depth > 0,
            strikethrough: self.strike_depth > 0,
            code,
        };
        if let Some(link) = self.active_link.as_mut() {
            if let Some(last) = link.runs.last_mut() {
                if last.same_style(&run) {
                    last.text.push_str(&run.text);
                    return;
                }
            }
            if link.runs.len() < MAX_INLINES_PER_BLOCK {
                link.runs.push(run);
            } else {
                self.truncated = true;
            }
            return;
        }
        self.push_inline(MdInline::Run(run));
    }

    fn flush_active_link(&mut self) {
        self.link_depth = 0;
        let Some(link) = self.active_link.take() else {
            return;
        };
        if link.runs.is_empty() {
            return;
        }
        match link.url {
            Some(url) => self.push_inline(MdInline::Link {
                url,
                runs: link.runs,
            }),
            None => {
                for run in link.runs {
                    self.push_inline(MdInline::Run(run));
                }
            }
        }
    }

    fn push_inline(&mut self, inline: MdInline) {
        let target: &mut Vec<MdInline> = match self.leaf.as_mut() {
            Some(Leaf::Heading { inlines, .. }) | Some(Leaf::Paragraph { inlines, .. }) => inlines,
            Some(Leaf::Table {
                current_cell: Some(cell),
                ..
            }) => cell,
            Some(Leaf::CodeBlock(_)) | Some(Leaf::HtmlBlock(_)) | Some(Leaf::Table { .. }) => {
                return;
            }
            None => &mut self.pending_inlines,
        };

        if let MdInline::Run(run) = inline {
            if let Some(MdInline::Run(last)) = target.last_mut() {
                if last.same_style(&run) {
                    last.text.push_str(&run.text);
                    return;
                }
            }
            if target.len() < MAX_INLINES_PER_BLOCK {
                target.push(MdInline::Run(run));
            } else {
                self.truncated = true;
            }
            return;
        }

        if target.len() < MAX_INLINES_PER_BLOCK {
            target.push(inline);
        } else {
            self.truncated = true;
        }
    }

    fn flush_pending_inlines(&mut self) {
        self.flush_active_link();
        let inlines = std::mem::take(&mut self.pending_inlines);
        if !inlines.is_empty() {
            self.push_block(MdBlock::Paragraph(inlines));
        }
    }

    fn push_table_or_degrade(
        &mut self,
        headers: Vec<Vec<MdInline>>,
        rows: Vec<Vec<Vec<MdInline>>>,
    ) {
        let col_count = rows
            .iter()
            .map(Vec::len)
            .max()
            .unwrap_or(0)
            .max(headers.len());
        if col_count == 0 {
            return;
        }
        if col_count <= MAX_TABLE_COLS {
            self.push_block(MdBlock::Table { headers, rows });
            return;
        }
        if !headers.is_empty() {
            let line = flatten_table_row_to_inlines(&headers, true);
            if !line.is_empty() {
                self.push_block(MdBlock::Paragraph(line));
            }
        }
        for row in rows {
            let line = flatten_table_row_to_inlines(&row, false);
            if !line.is_empty() {
                self.push_block(MdBlock::Paragraph(line));
            }
        }
    }

    fn push_list_item(&mut self, task: Option<bool>, blocks: Vec<MdBlock>) {
        if blocks.is_empty() {
            if task.is_none() || self.hit_block_limit {
                return;
            }
            if self.total_blocks >= MAX_BLOCKS {
                self.hit_block_limit = true;
                self.truncated = true;
                return;
            }
            if let Some(Container::List { items, .. }) = self.containers.last_mut() {
                self.total_blocks += 1;
                items.push(MdListItem { task, blocks });
            }
            return;
        }
        if let Some(Container::List { items, .. }) = self.containers.last_mut() {
            items.push(MdListItem { task, blocks });
        } else {
            for b in blocks {
                self.attach_block_to_parent(b);
            }
        }
    }

    fn push_block(&mut self, block: MdBlock) {
        if self.total_blocks >= MAX_BLOCKS {
            self.hit_block_limit = true;
            self.truncated = true;
            return;
        }
        self.total_blocks += 1;
        self.attach_block_to_parent(block);
    }

    /// 将已开启的容器节点挂回父容器，不受 `MAX_BLOCKS` 拒绝拦截（防止截断发生在列表/引用内时整块蒸发）。
    fn attach_block_to_parent(&mut self, block: MdBlock) {
        match self.containers.last_mut() {
            Some(Container::Root(blocks))
            | Some(Container::BlockQuote(blocks))
            | Some(Container::ListItem { blocks, .. }) => blocks.push(block),
            Some(Container::List { items, .. }) => items.push(MdListItem {
                task: None,
                blocks: vec![block],
            }),
            None => {}
        }
    }

    fn pop_non_root_container(&mut self) -> Option<Container> {
        if self.containers.len() > 1 {
            self.containers.pop()
        } else {
            None
        }
    }

    fn finish(mut self) -> MarkdownDoc {
        self.flush_active_link();
        if let Some(leaf) = self.leaf.take() {
            match leaf {
                Leaf::Paragraph { inlines, .. } if !inlines.is_empty() => {
                    self.push_block(MdBlock::Paragraph(inlines));
                }
                Leaf::Heading { level, inlines } if !inlines.is_empty() => {
                    self.push_block(MdBlock::Heading { level, inlines });
                }
                Leaf::CodeBlock(mut code) => {
                    if code.ends_with('\n') {
                        code.pop();
                    }
                    if code.ends_with('\r') {
                        code.pop();
                    }
                    self.push_block(MdBlock::CodeBlock(code));
                }
                Leaf::HtmlBlock(raw) if !raw.trim().is_empty() => {
                    self.push_block(MdBlock::Paragraph(vec![MdInline::Run(MdRun {
                        text: raw.trim().to_string(),
                        bold: false,
                        italic: false,
                        strikethrough: false,
                        code: false,
                    })]));
                }
                Leaf::Table { headers, rows, .. } => {
                    self.push_table_or_degrade(headers, rows);
                }
                _ => {}
            }
        }
        self.flush_pending_inlines();
        while self.containers.len() > 1 {
            match self.containers.pop() {
                Some(Container::BlockQuote(blocks)) if !blocks.is_empty() => {
                    self.attach_block_to_parent(MdBlock::BlockQuote(blocks));
                }
                Some(Container::List {
                    ordered,
                    start,
                    items,
                }) if !items.is_empty() => {
                    self.attach_block_to_parent(MdBlock::List {
                        ordered,
                        start,
                        items,
                    });
                }
                Some(Container::ListItem { task, blocks }) => {
                    self.push_list_item(task, blocks);
                }
                _ => {}
            }
        }
        let blocks = match self.containers.pop() {
            Some(Container::Root(blocks)) => blocks,
            _ => Vec::new(),
        };
        MarkdownDoc {
            blocks,
            truncated: self.truncated,
        }
    }
}

fn heading_level_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn flatten_table_row_to_inlines(cells: &[Vec<MdInline>], bold: bool) -> Vec<MdInline> {
    let mut joined = String::new();
    for cell in cells {
        let text = collect_inlines_text(cell);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            joined.push_str(" · ");
        }
        joined.push_str(trimmed);
    }
    if joined.is_empty() {
        return Vec::new();
    }
    vec![MdInline::Run(MdRun {
        text: joined,
        bold,
        italic: false,
        strikethrough: false,
        code: false,
    })]
}

fn collect_inlines_text(inlines: &[MdInline]) -> String {
    let mut out = String::new();
    for item in inlines {
        match item {
            MdInline::Run(r) => out.push_str(&r.text),
            MdInline::Link { runs, .. } => {
                for r in runs {
                    out.push_str(&r.text);
                }
            }
            MdInline::LineBreak => out.push(' '),
        }
    }
    out
}
