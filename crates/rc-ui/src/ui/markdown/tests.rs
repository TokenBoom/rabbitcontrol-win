use super::parse::{
    parse_markdown, MdBlock, MdInline, MdRun, MAX_BLOCKS, MAX_INLINES_PER_BLOCK, MAX_INPUT_BYTES,
    MAX_TABLE_ROWS,
};
use super::url::is_safe_https_url;

fn plain_text_of_inlines(inlines: &[MdInline]) -> String {
    let mut out = String::new();
    for item in inlines {
        match item {
            MdInline::Run(r) => out.push_str(&r.text),
            MdInline::Link { runs, .. } => {
                for r in runs {
                    out.push_str(&r.text);
                }
            }
            MdInline::LineBreak => out.push('\n'),
        }
    }
    out
}

fn collect_all_text(blocks: &[MdBlock], out: &mut String) {
    for block in blocks {
        match block {
            MdBlock::Heading { inlines, .. } | MdBlock::Paragraph(inlines) => {
                out.push_str(&plain_text_of_inlines(inlines));
                out.push('\n');
            }
            MdBlock::CodeBlock(code) => {
                out.push_str(code);
                out.push('\n');
            }
            MdBlock::BlockQuote(children) => collect_all_text(children, out),
            MdBlock::List { items, .. } => {
                for item in items {
                    collect_all_text(&item.blocks, out);
                }
            }
            MdBlock::Table { headers, rows } => {
                for cell in headers {
                    out.push_str(&plain_text_of_inlines(cell));
                }
                for row in rows {
                    for cell in row {
                        out.push_str(&plain_text_of_inlines(cell));
                    }
                }
            }
            MdBlock::ThematicBreak => {}
        }
    }
}

#[test]
fn real_v0_2_31_release_notes_parse_completely_without_truncation() {
    let notes = r#"本版本将 Windows 客户端远程终端（W3）的窗口架构、多会话托管、无头纯工具生命周期、锁屏二次验证、字体设置与终端仿真器全面对齐 macOS 权威设计，消除旧版内嵌侧边栏单会话与强绑定桌面窗口的架构差异。

### 核心重构与新增能力

- **独立暗色远程终端窗口（`TerminalWindow`）与双视图会话托管**：
  - 将远程终端从 `SessionWindow` 侧栏抽屉彻底迁出至独立 Win32 + XAML Islands 窗口（默认 `960×640`、最小 `680×460`）。
  - 完整对齐 macOS「**会话列表视图 / 实况终端视图**」双视图：最多托管 8 个远端后台 PTY，关闭独立终端窗口仅发 `Detach`。
- **无头纯工具会话解耦与平滑降级/热升级**：
  - 直接从设备页打开远程终端仅建无头纯工具会话；点击顶栏「打开桌面」原地热升级复绑画面并恢复音频状态。
  - 关闭终端窗口仅在无桌面窗且无活跃单应用镜像窗时断开无头会话；代理模式关窗守卫（`HIDE_INSTEAD_OF_CLOSE_UI`）纳入终端窗与在途无头连接。
- **锁屏二次验证门禁与 Windows DPAPI 异步凭据**：
  - `rc-win32core` 新增 `terminal_cred.rs`，基于 Windows DPAPI（`CRYPTPROTECT_UI_FORBIDDEN` + `write_volatile` 释放前清零 + 单句柄无 TOCTOU 读 + 原子替换）在后台线程异步读写，严格按 `(session_gen, unlock_seq, device_key)` 代次门禁防跨设备串密。
- **本机 / 远程终端字体设置与 GDI 私有字体热加载**：
  - 支持默认 / 本机字体 / 远端字体三标签切换、搜索与「仅等宽」筛选、11–24 px 实时字号滑块预览及 `AppPrefs` 持久化。
  - 远端字体采用按设备隔离的 SHA-256 磁盘缓存（SFNT 魔数校验 + LRU-16 淘汰）与后台异步缓存探测，经 `AddFontResourceExW(..., FR_PRIVATE)` 进程私有注册并动态重测画布度量。
- **VT 仿真器与有界分块输入队列增强**：
  - 滚动历史由 500 行提升至 **5,000 行**（与 macOS `xterm.js` 一致），补齐 `pending_wrap`、OSC 0/2 标题与 OSC 7 工作目录解析。
  - 新增 `TerminalInputQueue`：UTF-8 安全 16 KiB 分块、16 MiB 上限校验、每拍限流 4 块、`QueueFull` 200-tick 退避。

### 产物清单

- `rabbitcontrol-win-v0.2.31-setup.exe`：Windows 安装程序（Inno Setup）
- `rabbitcontrol-win-v0.2.31.zip`：绿色便携压缩包
- `SHA256SUMS.txt`：全部产物 SHA-256 校验清单

### 依赖与注意事项

- 依赖核心仓：`rabbitcontrol-core v0.2.86`（零核心仓/媒体热路径改动）
- 查看源码：[TokenBoom/rabbitcontrol-win](https://github.com/TokenBoom/rabbitcontrol-win)
"#;

    assert!(notes.chars().count() > 1200, "样本应超过旧版 1200 字截断线");
    let doc = parse_markdown(notes);
    assert!(!doc.truncated, "正常长更新说明不应被截断");

    let mut all_text = String::new();
    collect_all_text(&doc.blocks, &mut all_text);
    assert!(all_text.contains("核心重构与新增能力"));
    assert!(all_text.contains("产物清单"));
    assert!(all_text.contains("SHA256SUMS.txt"));
    assert!(all_text.contains("依赖与注意事项"));
    assert!(!all_text.contains("**"), "加粗标记不应残留到渲染文本");
    assert!(
        !all_text.contains("`TerminalWindow`"),
        "行内代码反引号不应残留"
    );
}

#[test]
fn tight_and_loose_nested_lists_and_task_items_parse_properly() {
    let md = "\
1. **第一项**
   - 嵌套无序子项 A
   - 嵌套无序子项 B
2. 第二项

- [x] 已完成任务
- [ ] 待办任务

* 松散第一段

  松散第二段
";
    let doc = parse_markdown(md);
    assert!(!doc.truncated);
    assert_eq!(doc.blocks.len(), 3);

    match &doc.blocks[0] {
        MdBlock::List {
            ordered,
            start,
            items,
        } => {
            assert!(*ordered);
            assert_eq!(*start, 1);
            assert_eq!(items.len(), 2);
            assert_eq!(items[0].blocks.len(), 2);
            assert!(matches!(items[0].blocks[0], MdBlock::Paragraph(_)));
            assert!(matches!(
                items[0].blocks[1],
                MdBlock::List { ordered: false, .. }
            ));
        }
        other => panic!("期望有序列表，实际：{other:?}"),
    }

    match &doc.blocks[1] {
        MdBlock::List { items, .. } => {
            assert_eq!(items.len(), 2);
            assert_eq!(items[0].task, Some(true));
            assert_eq!(items[1].task, Some(false));
        }
        other => panic!("期望任务列表，实际：{other:?}"),
    }

    match &doc.blocks[2] {
        MdBlock::List { items, .. } => {
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].blocks.len(), 2);
        }
        other => panic!("期望松散列表，实际：{other:?}"),
    }
}

#[test]
fn inline_styles_links_code_blocks_quotes_rules_and_tables() {
    let md = r#"# 主标题

普通 **粗体** *斜体* ~~删除~~ `code` [**粗体链接**](https://github.com/TokenBoom/rabbitcontrol-win)

> 引用段落

---

```rust
fn main() {
    println!("hi");
}
```

| 模块 | 状态 |
| --- | --- |
| `rc-ui` | **就绪** |
"#;
    let doc = parse_markdown(md);
    assert!(!doc.truncated);
    assert!(matches!(doc.blocks[0], MdBlock::Heading { level: 1, .. }));

    match &doc.blocks[1] {
        MdBlock::Paragraph(inlines) => {
            assert!(inlines.iter().any(
                |i| matches!(i, MdInline::Run(MdRun { text, bold: true, .. }) if text == "粗体")
            ));
            assert!(inlines.iter().any(
                |i| matches!(i, MdInline::Run(MdRun { text, italic: true, .. }) if text == "斜体")
            ));
            assert!(inlines.iter().any(|i| matches!(
                i,
                MdInline::Run(MdRun {
                    text,
                    strikethrough: true,
                    ..
                }) if text == "删除"
            )));
            assert!(inlines.iter().any(
                |i| matches!(i, MdInline::Run(MdRun { text, code: true, .. }) if text == "code")
            ));
            assert!(inlines.iter().any(|i| matches!(
                i,
                MdInline::Link { url, runs }
                    if url == "https://github.com/TokenBoom/rabbitcontrol-win"
                    && runs.len() == 1
                    && runs[0].bold
                    && runs[0].text == "粗体链接"
            )));
        }
        other => panic!("期望段落，实际：{other:?}"),
    }

    assert!(matches!(doc.blocks[2], MdBlock::BlockQuote(_)));
    assert!(matches!(doc.blocks[3], MdBlock::ThematicBreak));
    assert_eq!(
        doc.blocks[4],
        MdBlock::CodeBlock("fn main() {\n    println!(\"hi\");\n}".to_string())
    );
    match &doc.blocks[5] {
        MdBlock::Table { headers, rows } => {
            assert_eq!(headers.len(), 2);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].len(), 2);
        }
        other => panic!("期望表格，实际：{other:?}"),
    }
}

#[test]
fn wide_and_tall_tables_degrade_and_cap_safely() {
    let wide = "\
| c1 | c2 | c3 | c4 | c5 | c6 | c7 |
| - | - | - | - | - | - | - |
| 1 | 2 | 3 | 4 | 5 | 6 | 7 |
";
    let doc = parse_markdown(wide);
    assert!(
        doc.blocks
            .iter()
            .all(|b| !matches!(b, MdBlock::Table { .. })),
        "超过最大列数的宽表应降级为段落"
    );

    let mut tall = String::from("| a | b |\n| - | - |\n");
    for idx in 0..(MAX_TABLE_ROWS + 5) {
        tall.push_str(&format!("| k{idx} | v{idx} |\n"));
    }
    let tall_doc = parse_markdown(&tall);
    assert!(tall_doc.truncated);
    match &tall_doc.blocks[0] {
        MdBlock::Table { rows, .. } => assert_eq!(rows.len(), MAX_TABLE_ROWS),
        other => panic!("期望表格，实际：{other:?}"),
    }
}

#[test]
fn url_allowlist_blocks_all_dangerous_schemes_and_injections() {
    assert_eq!(
        is_safe_https_url("HTTPS://GitHub.com/TokenBoom/rabbitcontrol-win?a=1#top").as_deref(),
        Some("https://GitHub.com/TokenBoom/rabbitcontrol-win?a=1#top")
    );
    assert_eq!(
        is_safe_https_url("  <https://example.com:8443/path>  ").as_deref(),
        Some("https://example.com:8443/path")
    );
    assert_eq!(
        is_safe_https_url("https://[::1]:443/health").as_deref(),
        Some("https://[::1]:443/health")
    );
    assert_eq!(
        is_safe_https_url("https://192.168.1.10/release/%E4%B8%AD%E6%96%87%20v1").as_deref(),
        Some("https://192.168.1.10/release/%E4%B8%AD%E6%96%87%20v1")
    );

    let bad_urls = [
        "",
        "http://example.com",
        "javascript:alert(1)",
        "file:///C:/Windows/System32/calc.exe",
        "data:text/html,<script>alert(1)</script>",
        "ms-msdt:/id",
        "vbscript:msgbox(1)",
        "\\\\attacker\\share\\evil.exe",
        "https://github.com@evil.com/phish",
        "https://user:pass@github.com",
        "https://github.com\\@evil.com",
        "https://example.com/a\"b",
        "https://example.com/a'b",
        "https://example.com/a b",
        "https://example.com/a\r\nb",
        "https://example.com/\u{202E}exe",
        "https://example.com/\u{200B}hidden",
        "https://example.com/\u{061C}alm",
        "https://example.com/\u{00AD}shy",
        "https://example.com/%",
        "https://example.com/%2",
        "https://example.com/%ZZ",
        "https://example.com/%COMSPEC%",
        "https://example.com/%00",
        "https://example.com/%0d%0a",
        "https://999.999.999.999/",
        "https://0177.0.0.1/",
        "https://2130706433/",
        "https://0/",
        "https://example.com:0/",
        "https://example.com:00443/",
        "https://example.com:99999/",
        "https://example.com:+443/",
        "https://example.com:/",
        "https:///no-host",
        "https://.leading.dot/",
        "https://bad..dot/",
        "https://-bad.host/",
        "https://[::1:xyz]/",
        "relative/path.html",
    ];
    for url in bad_urls {
        assert!(
            is_safe_https_url(url).is_none(),
            "危险或不合法 URL 不应放行：{url:?}"
        );
    }

    let overlong = format!("https://example.com/{}", "a".repeat(2050));
    assert!(is_safe_https_url(&overlong).is_none());
}

#[test]
fn raw_html_unsafe_links_and_images_are_sanitized() {
    let md = "\
<script>alert(1)</script>

段落含 <TextBlock Text=\"x\"/> 与 [坏链接](javascript:alert(1)) 以及 ![截图](https://example.com/a.png) 和 [![徽标](https://example.com/b.svg)](https://github.com/TokenBoom)
";
    let doc = parse_markdown(md);
    assert!(!doc.truncated);

    // 原始 HTML 块与行内 HTML 必须作为纯文本字面量存在
    let mut text = String::new();
    collect_all_text(&doc.blocks, &mut text);
    assert!(text.contains("<script>alert(1)</script>"));
    assert!(text.contains("<TextBlock Text=\"x\"/>"));
    assert!(text.contains("坏链接"));
    assert!(!text.contains("截图"), "独立图片 alt 不应混入正文");
    assert!(text.contains("徽标"), "链接内徽标图片应保留 alt 文字");

    // 坏链接必须降级为普通 Run，而非 Link；安全徽标链接保留 Link
    let para = match &doc.blocks[1] {
        MdBlock::Paragraph(inlines) => inlines,
        other => panic!("期望第二块为段落，实际：{other:?}"),
    };
    let links: Vec<&str> = para
        .iter()
        .filter_map(|i| match i {
            MdInline::Link { url, .. } => Some(url.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(links, vec!["https://github.com/TokenBoom"]);
}

#[test]
fn huge_multibyte_input_and_deep_nesting_never_panic_or_overflow() {
    let huge = "中文更新说明。".repeat((MAX_INPUT_BYTES / 6) + 200);
    let doc = parse_markdown(&huge);
    assert!(doc.truncated);
    assert!(!doc.blocks.is_empty());

    let deep_quotes = format!("{}深层引用文本", "> ".repeat(64));
    let q_doc = parse_markdown(&deep_quotes);
    let mut q_text = String::new();
    collect_all_text(&q_doc.blocks, &mut q_text);
    assert!(q_text.contains("深层引用文本"));

    let mut many_blocks = String::new();
    for i in 0..(MAX_BLOCKS + 50) {
        many_blocks.push_str(&format!("段落 {i}\n\n"));
    }
    let b_doc = parse_markdown(&many_blocks);
    assert!(b_doc.truncated);
    assert!(b_doc.blocks.len() <= MAX_BLOCKS);

    let empty = parse_markdown("   \n\n\t  ");
    assert!(empty.blocks.is_empty());
    assert!(!empty.truncated);

    let image_only = parse_markdown("![封面](https://example.com/cover.png)");
    assert!(image_only.blocks.is_empty());
}

#[test]
fn block_limit_inside_list_or_quote_preserves_collected_container() {
    let mut big_list = String::new();
    for i in 0..(MAX_BLOCKS + 20) {
        big_list.push_str(&format!("- 列表项 {i}\n"));
    }
    let list_doc = parse_markdown(&big_list);
    assert!(list_doc.truncated);
    assert_eq!(list_doc.blocks.len(), 1);
    match &list_doc.blocks[0] {
        MdBlock::List { items, .. } => assert_eq!(items.len(), MAX_BLOCKS),
        other => panic!("截断不应丢弃外层列表，实际：{other:?}"),
    }

    let mut exact_400 = String::new();
    for i in 0..MAX_BLOCKS {
        exact_400.push_str(&format!("段落 {i}\n\n"));
    }
    let exact_doc = parse_markdown(&exact_400);
    assert!(!exact_doc.truncated, "恰好 MAX_BLOCKS 块不应误标截断");
    assert_eq!(exact_doc.blocks.len(), MAX_BLOCKS);

    let mut big_quote = String::new();
    for i in 0..(MAX_BLOCKS + 10) {
        big_quote.push_str(&format!("> 引用 {i}\n>\n"));
    }
    let quote_doc = parse_markdown(&big_quote);
    assert!(quote_doc.truncated);
    assert_eq!(quote_doc.blocks.len(), 1);
    match &quote_doc.blocks[0] {
        MdBlock::BlockQuote(children) => assert_eq!(children.len(), MAX_BLOCKS),
        other => panic!("截断不应丢弃外层引用，实际：{other:?}"),
    }
}

#[test]
fn overflow_nested_task_list_does_not_corrupt_outer_list_item() {
    let md = "\
- L1
  - L2
    - L3
      - [x] L4 任务1
      - [ ] L4 任务2
";
    let doc = parse_markdown(md);
    let MdBlock::List { items: l1, .. } = &doc.blocks[0] else {
        panic!("期望 L1 列表");
    };
    let MdBlock::List { items: l2, .. } = &l1[0].blocks[1] else {
        panic!("期望 L2 列表");
    };
    let MdBlock::List { items: l3, .. } = &l2[0].blocks[1] else {
        panic!("期望 L3 列表");
    };
    assert_eq!(l3[0].task, None, "溢出层任务标记不得篡改外层普通列表项");
    let mut text = String::new();
    collect_all_text(&l3[0].blocks, &mut text);
    assert!(text.contains("[x] L4 任务1"));
    assert!(text.contains("[ ] L4 任务2"));
}

#[test]
fn ultra_wide_table_degrades_into_single_run_per_row() {
    let cols = MAX_INLINES_PER_BLOCK + 50;
    let header = format!("{}|\n", "|h".repeat(cols));
    let sep = format!("{}|\n", "|-".repeat(cols));
    let row = format!("{}|\n", "|v".repeat(cols));
    let doc = parse_markdown(&format!("{header}{sep}{row}"));
    assert_eq!(doc.blocks.len(), 2);
    for block in &doc.blocks {
        match block {
            MdBlock::Paragraph(inlines) => {
                assert_eq!(inlines.len(), 1, "降级表格每行应合并为单个 Run");
            }
            other => panic!("期望段落，实际：{other:?}"),
        }
    }
}

#[test]
fn empty_and_truncated_task_items_respect_block_limit_without_orphan_checkbox() {
    let empty_storm = "- [x] \n* [x] \n".repeat(MAX_BLOCKS + 50);
    let storm_doc = parse_markdown(&empty_storm);
    assert!(storm_doc.truncated);
    assert!(
        storm_doc.blocks.len() <= MAX_BLOCKS,
        "空正文任务项不得绕过 MAX_BLOCKS，实际顶层块数={}",
        storm_doc.blocks.len()
    );

    let full_tasks = "- [x] 已完成任务\n".repeat(MAX_BLOCKS + 10);
    let task_doc = parse_markdown(&full_tasks);
    assert!(task_doc.truncated);
    assert_eq!(task_doc.blocks.len(), 1);
    match &task_doc.blocks[0] {
        MdBlock::List { items, .. } => {
            assert_eq!(items.len(), MAX_BLOCKS);
            assert!(
                items.iter().all(|it| !it.blocks.is_empty()),
                "截断边界不得残留无文字的孤立任务勾选框"
            );
        }
        other => panic!("期望列表，实际：{other:?}"),
    }
}

#[test]
fn open_external_url_action_is_not_protected_by_client_lock() {
    let action = crate::app::actions::Action::OpenExternalUrl(
        "https://github.com/TokenBoom/rabbitcontrol-win".to_string(),
    );
    assert!(!action.is_protected_by_lock());
    assert!(!action.is_light_toggle());
}
