//! 回归测试：界面元素名字的静态核对（不需要 XAML 运行时）。
//!
//! # 为什么需要
//!
//! 登录成功后要往 `AccountEmail` 写账号，而那个元素早在界面改版时就被删掉了。
//! 查找失败返回的错误码是 S_OK（显示成「操作成功完成。」），登录流程静默中断，
//! 任何人都进不了主界面——截图和「只测登录页」的自动化都发现不了。同一个毛病
//! 还让会话窗口起不来（`FileDownloadPick` 在 XAML 里叫另一个名字，接线在那里中断）。
//!
//! 所以这里做两个方向的核对：
//!
//! - 代码里按字面量名字查找的元素，必须存在于 `view.xaml` / `session_window.xaml`；
//! - XAML 里可交互且未禁用的控件，必须被代码按名字引用（否则点了没有反应）。

#![cfg(test)]

use std::path::Path;

const MAIN_XAML: &str = include_str!("../ui/assets/view.xaml");
const SESSION_XAML: &str = include_str!("../ui/assets/session_window.xaml");
const TERMINAL_XAML: &str = include_str!("../ui/assets/terminal_window.xaml");

/// 第一个参数是元素名字的辅助函数。
const HELPERS: &[&str] = &[
    "label",
    "set_visible",
    "click",
    "set_checked_named",
    "switch_toggled",
    "term_label",
    "term_set_visible",
    "term_set_enabled",
    "term_click",
];

/// 不带类型标注的 `find("Name"` / `find_opt("Name"` / `term_find("Name"` / `term_find_opt("Name"`（类型由左侧推断）。
const PLAIN_FIND: &[&str] = &["find", "find_opt", "term_find", "term_find_opt"];

/// 需要代码响应的控件标签。
const INTERACTIVE_TAGS: &[&str] = &[
    "Button",
    "ToggleSwitch",
    "ToggleButton",
    "ComboBox",
    "TextBox",
    "PasswordBox",
    "CheckBox",
    "Slider",
];

pub(super) fn collect_rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs")
            // 静态核对测试自己的字符串字面量是样本，不是真实的界面查找
            && path
                .file_name()
                .is_some_and(|name| !name.to_string_lossy().ends_with("_test.rs"))
        {
            out.push(path);
        }
    }
}

fn xaml_names(text: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find("x:Name=\"") {
        let after = &rest[pos + "x:Name=\"".len()..];
        let end = after.find('"').unwrap_or(after.len());
        names.push(&after[..end]);
        rest = &after[end..];
    }
    names
}

pub(super) fn line_of(text: &str, pos: usize) -> usize {
    text[..pos].bytes().filter(|b| *b == b'\n').count() + 1
}

/// 去掉整行注释，避免把注释里的示例当成真实查找。
pub(super) fn strip_comment_lines(source: &str) -> String {
    source
        .lines()
        .map(|line| {
            if line.trim_start().starts_with("//") {
                ""
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `helper("Name"`：辅助函数名后（可跨行）紧跟的字符串字面量。
fn lookups_via_helper(source: &str, helper: &str) -> Vec<(String, usize)> {
    let bytes = source.as_bytes();
    let pattern = format!("{helper}(");
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(pos) = source[from..].find(&pattern) {
        let start = from + pos;
        let mut at = start + pattern.len();
        from = at;
        // 前一个字符不能是标识符字符（排除 `set_label(` 之类）
        if start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
            continue;
        }
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        if bytes.get(at) != Some(&b'"') {
            continue;
        }
        let name_start = at + 1;
        let name_end = name_start + source[name_start..].find('"').unwrap_or(0);
        if name_end > name_start {
            found.push((
                source[name_start..name_end].to_string(),
                line_of(source, start),
            ));
        }
        from = name_end;
    }
    found
}

/// `find::<T>("Name"` / `find_opt::<T>("Name"`：泛型参数之后紧跟的字符串字面量。
fn lookups_via_find(source: &str) -> Vec<(String, usize)> {
    let bytes = source.as_bytes();
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(pos) = source[from..].find("::<") {
        let start = from + pos;
        // 泛型在调用括号之前（`find::<T>("名字"`）：它前面的文本必须以 `find` / `find_opt` 结尾，
        // 且 `find` 前面不能还是标识符字符
        let head = &source[..start];
        let is_find = ["find", "find_opt", "term_find", "term_find_opt"]
            .iter()
            .any(|keyword| {
                head.ends_with(keyword)
                    && !head[..head.len() - keyword.len()]
                        .ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            });
        if !is_find {
            from = start + 3;
            continue;
        }
        let Some(close) = source[start..].find('>') else {
            break;
        };
        let mut at = start + close + 1;
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        // 泛型之后是调用括号，再是名字字面量
        if bytes.get(at) != Some(&b'(') {
            from = start + 3;
            continue;
        }
        at += 1;
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        if bytes.get(at) != Some(&b'"') {
            from = start + 3;
            continue;
        }
        let name_start = at + 1;
        let name_end = name_start + source[name_start..].find('"').unwrap_or(0);
        if name_end > name_start {
            found.push((
                source[name_start..name_end].to_string(),
                line_of(source, start),
            ));
        }
        from = name_end;
    }
    found
}

/// `const NAME: &[&str] = [ "A", "B" ];` 里的全部字符串（按名字循环查找的元素清单）。
fn lookups_via_name_lists(source: &str) -> Vec<(String, usize)> {
    let mut found = Vec::new();
    let mut rest = source;
    let mut offset = 0;
    while let Some(pos) = rest.find("&[&str] = [") {
        let start = offset + pos + "&[&str] = [".len();
        let body = &source[start..];
        let end = body.find("];").unwrap_or(0);
        let mut piece = &body[..end];
        let mut piece_offset = start;
        while let Some(q) = piece.find('"') {
            let after = &piece[q + 1..];
            let close = after.find('"').unwrap_or(0);
            let name = &after[..close];
            if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                found.push((name.to_string(), line_of(source, piece_offset + q)));
            }
            piece = &after[close..];
            piece_offset += q + 1 + close;
        }
        rest = &body[end..];
        offset = start + end;
    }
    found
}

/// XAML 里可交互且未禁用的控件 `(标签, 名字)`。
fn interactive_controls(text: &str) -> Vec<(String, String)> {
    let mut controls = Vec::new();
    for tag in INTERACTIVE_TAGS {
        let mut rest = text;
        let pattern = format!("<{tag}");
        while let Some(pos) = rest.find(&pattern) {
            let after = &rest[pos..];
            let end = after.find('>').unwrap_or(after.len());
            let element = &after[..end];
            // 标签名后必须紧跟空白或属性，排除 `<ButtonX`
            let boundary = element.get(pattern.len()..pattern.len() + 1);
            let is_tag = boundary.is_some_and(|c| c.starts_with(char::is_whitespace));
            if is_tag {
                if let Some(name) = element
                    .find("x:Name=\"")
                    .map(|at| &element[at + 8..])
                    .and_then(|tail| tail.split('"').next())
                {
                    if !element.contains("IsEnabled=\"False\"") {
                        controls.push((tag.to_string(), name.to_string()));
                    }
                }
            }
            rest = &after[end..];
        }
    }
    controls
}

#[test]
fn every_looked_up_element_exists_in_xaml() {
    let defined: std::collections::HashSet<&str> = xaml_names(MAIN_XAML)
        .into_iter()
        .chain(xaml_names(SESSION_XAML))
        .chain(xaml_names(TERMINAL_XAML))
        .collect();
    assert!(
        defined.len() > 100,
        "XAML 解析异常：只找到 {} 个命名元素",
        defined.len()
    );

    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_rust_files(&crate_dir.join("src").join("app"), &mut files);
    files.push(crate_dir.join("src").join("main.rs"));
    assert!(files.len() > 5, "源码文件数量异常：{}", files.len());

    let mut missing = Vec::new();
    let mut looked_up = 0;
    for file in &files {
        let source = strip_comment_lines(&std::fs::read_to_string(file).expect("读取源码"));
        let relative = file
            .strip_prefix(crate_dir)
            .unwrap_or(file)
            .display()
            .to_string();
        let mut lookups = Vec::new();
        for helper in HELPERS.iter().chain(PLAIN_FIND) {
            lookups.extend(lookups_via_helper(&source, helper));
        }
        lookups.extend(lookups_via_find(&source));
        lookups.extend(lookups_via_name_lists(&source));
        for (name, line) in lookups {
            looked_up += 1;
            if !defined.contains(name.as_str()) {
                missing.push(format!("{name}  ({relative}:{line})"));
            }
        }
    }
    assert!(looked_up > 100, "扫描异常：只找到 {looked_up} 处按名字查找");
    assert!(
        missing.is_empty(),
        "代码里查找的界面元素在 XAML 中不存在（调用会在该处静默失败）：\n{}",
        missing.join("\n")
    );
}

#[test]
fn every_enabled_interactive_control_is_referenced() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sources = vec![std::fs::read_to_string(crate_dir.join("src").join("main.rs")).unwrap()];
    let mut files = Vec::new();
    collect_rust_files(&crate_dir.join("src").join("app"), &mut files);
    for file in files {
        sources.push(strip_comment_lines(&std::fs::read_to_string(file).unwrap()));
    }
    let sources: Vec<String> = {
        let mut all = sources;
        let mut ui = Vec::new();
        collect_rust_files(&crate_dir.join("src").join("ui"), &mut ui);
        for file in ui {
            if file.file_name().is_some_and(|f| f != "names_test.rs") {
                all.push(strip_comment_lines(&std::fs::read_to_string(file).unwrap()));
            }
        }
        all
    };

    let mut dead = Vec::new();
    for (xaml, label) in [
        (MAIN_XAML, "view.xaml"),
        (SESSION_XAML, "session_window.xaml"),
        (TERMINAL_XAML, "terminal_window.xaml"),
    ] {
        for (tag, name) in interactive_controls(xaml) {
            let quoted = format!("\"{name}\"");
            if !sources.iter().any(|source| source.contains(&quoted)) {
                dead.push(format!("<{tag} x:Name=\"{name}\" />  ({label})"));
            }
        }
    }
    assert!(
        dead.is_empty(),
        "界面上的可交互控件没有任何代码引用（点了不会有反应）：\n{}",
        dead.join("\n")
    );
}

#[test]
fn the_scanner_itself_works() {
    let source = "// label(\"CommentedOut\", x)\nself.label(\"Multi\", x);\nself.label(\n    \"NextLine\",\n    x,\n)?;\nlet a = self.find::<TextBlock>(\"Found\")?;\nlet b = self.find_opt::<Control>(\n    \"OptFound\",\n)?;\nlet c: TextBlock = self.find(\"PlainFound\")?;\nlet d = self.find_opt(\"PlainOpt\");\nconst BUSY_CONTROLS: &[&str] = [\"A1\", \"A2\"];\nfn set_label() {}\nset_label(\"NotALookup\");\n";
    let stripped = strip_comment_lines(source);
    let mut names: Vec<String> = lookups_via_helper(&stripped, "label")
        .into_iter()
        .chain(
            PLAIN_FIND
                .iter()
                .flat_map(|helper| lookups_via_helper(&stripped, helper)),
        )
        .map(|(name, _)| name)
        .collect();
    names.extend(
        lookups_via_find(&stripped)
            .into_iter()
            .map(|(name, _)| name),
    );
    names.extend(
        lookups_via_name_lists(&stripped)
            .into_iter()
            .map(|(name, _)| name),
    );
    names.sort();
    assert_eq!(
        names,
        [
            "A1",
            "A2",
            "Found",
            "Multi",
            "NextLine",
            "OptFound",
            "PlainFound",
            "PlainOpt",
        ]
    );

    let xaml = "<Button x:Name=\"On\" Content=\"x\"/>\n<Button\n  x:Name=\"Off\"\n  IsEnabled=\"False\" />\n<Button x:Name=\"Split\"\n Content=\"y\" />\n<ToggleSwitch x:Name=\"Switch\" OnContent=\"\"/>\n<Border x:Name=\"NotControl\"/>\n";
    let controls = interactive_controls(xaml);
    assert_eq!(
        controls,
        [
            ("Button".to_string(), "On".to_string()),
            ("Button".to_string(), "Split".to_string()),
            ("ToggleSwitch".to_string(), "Switch".to_string())
        ]
    );
}

/// 直接在主窗口根上按名字查找（`self.root.FindName("…"`），只对主窗口里的元素成立。
///
/// 会话窗口有自己独立的 XAML 根：它的按钮必须经 `find()`（双根）查找。曾经接线的辅助函数
/// 只在主窗口根上找，会话窗口的第一个按钮就让接线中断，任何连接都发不出去。
#[test]
fn direct_main_root_lookups_only_target_main_window_elements() {
    let main_names: std::collections::HashSet<&str> = xaml_names(MAIN_XAML).into_iter().collect();
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_rust_files(&crate_dir.join("src").join("app"), &mut files);
    let mut wrong = Vec::new();
    let mut seen = 0;
    for file in &files {
        let source = strip_comment_lines(&std::fs::read_to_string(file).expect("读取源码"));
        let relative = file
            .strip_prefix(crate_dir)
            .unwrap_or(file)
            .display()
            .to_string();
        // 只看明确写在主窗口根上的查找；行模板在自己的容器上 FindName 是合法的
        let call = "self.root.FindName(";
        let pattern = format!("{call}\"");
        let mut from = 0;
        while let Some(pos) = source[from..].find(&pattern) {
            let start = from + pos;
            from = start + pattern.len();
            let Some((name, end)) = quoted_after(&source, start + call.len()) else {
                continue;
            };
            seen += 1;
            if !main_names.contains(name.as_str()) {
                wrong.push(format!("{name}  ({relative}:{})", line_of(&source, start)));
            }
            from = end;
        }
    }
    assert!(seen > 0, "扫描异常：没找到任何直接在主窗口根上的查找");
    assert!(
        wrong.is_empty(),
        "这些元素不在主窗口里，不能直接在主窗口根上按名字查找（会话窗口的元素请用 find()）：\n{}",
        wrong.join("\n")
    );
}

/// `…("Name"`：跳过空白后读取紧跟的字符串字面量。
fn quoted_after(source: &str, mut at: usize) -> Option<(String, usize)> {
    let bytes = source.as_bytes();
    while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    if bytes.get(at) != Some(&b'"') {
        return None;
    }
    let start = at + 1;
    let end = start + source[start..].find('"')?;
    Some((source[start..end].to_string(), end))
}

/// 界面与代码引用的每个图标都得在图标表里（漏生成、名字写错都会让图标变成空白）。
#[test]
fn every_referenced_icon_exists() {
    const ICONS_XAML: &str = include_str!("../ui/assets/icons.xaml");
    let keys: std::collections::HashSet<&str> = ICONS_XAML
        .split("x:Key=\"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .collect();
    assert!(
        keys.len() > 100,
        "图标字典解析异常：只找到 {} 个键",
        keys.len()
    );

    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sources = vec![
        MAIN_XAML.to_string(),
        SESSION_XAML.to_string(),
        TERMINAL_XAML.to_string(),
        include_str!("../ui/assets/styles.xaml").to_string(),
        include_str!("../ui/widgets.rs").to_string(),
    ];
    let mut files = Vec::new();
    collect_rust_files(&crate_dir.join("src").join("app"), &mut files);
    for file in &files {
        sources.push(std::fs::read_to_string(file).expect("读取源码"));
    }

    let mut missing = Vec::new();
    let mut seen = 0;
    for source in &sources {
        for prefix in ["Geo.", "IcMenu."] {
            let mut from = 0;
            while let Some(pos) = source[from..].find(prefix) {
                let start = from + pos + prefix.len();
                // 图标名只含小写字母、数字与短横线；注释里的 `IcCaption.*` 这类通配写法不算
                let end = source[start..]
                    .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
                    .map_or(source.len(), |i| start + i);
                let name = &source[start..end];
                from = end;
                if name.is_empty() {
                    continue;
                }
                seen += 1;
                let key = format!("{prefix}{name}");
                if !keys.contains(key.as_str()) {
                    missing.push(key);
                }
            }
        }
    }
    assert!(seen > 100, "扫描异常：只核对了 {seen} 处图标引用");
    missing.sort();
    missing.dedup();
    assert!(
        missing.is_empty(),
        "这些图标在 icons.xaml 里没有（重跑 scripts/make-icons.py）：\n{}",
        missing.join("\n")
    );
}

/// 窗口标题栏的最小化 / 最大化按钮必须使用窗口控制图标，不能误用全屏缩放图标（Geo.minimize）。
#[test]
fn caption_buttons_use_window_control_icons() {
    for line in MAIN_XAML
        .lines()
        .filter(|l| l.contains("x:Name=\"Minimize\"") || l.contains("x:Name=\"LoginMinimize\""))
    {
        assert!(
            line.contains("Geo.window-minimize"),
            "主窗口最小化按钮未使用横线图标：{line}"
        );
    }
    for line in SESSION_XAML
        .lines()
        .filter(|l| l.contains("x:Name=\"SessionMinimize\""))
    {
        assert!(
            line.contains("Geo.window-minimize"),
            "会话窗口最小化按钮未使用横线图标：{line}"
        );
    }
    assert!(
        SESSION_XAML.contains("Geo.window-maximize"),
        "会话窗口最大化按钮未使用窗口方框图标 Geo.window-maximize"
    );
    assert!(
        TERMINAL_XAML.contains("x:Name=\"TermWinMinimize\"")
            && TERMINAL_XAML.contains("Geo.window-minimize"),
        "终端窗口最小化按钮未使用横线图标 Geo.window-minimize"
    );
    assert!(
        TERMINAL_XAML.contains("x:Name=\"TermWinMaximize\"")
            && TERMINAL_XAML.contains("Geo.window-maximize"),
        "终端窗口最大化按钮未使用窗口方框图标 Geo.window-maximize"
    );
    for name in ["window-minimize", "window-maximize", "window-restore"] {
        assert!(
            crate::ui::icons::geometry(name).is_some(),
            "图标几何表缺少 {name}"
        );
    }
}
