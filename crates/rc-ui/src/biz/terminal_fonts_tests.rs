use super::*;

fn fake_ttf(tag: u8) -> Vec<u8> {
    let mut bytes = vec![0x00, 0x01, 0x00, 0x00, 0, 1, 0, 16, 0, 0, 0, 0];
    bytes.push(tag);
    bytes
}

fn fake_otf(tag: u8) -> Vec<u8> {
    let mut bytes = b"OTTO\0\x01\0\x10\0\0\0\0".to_vec();
    bytes.push(tag);
    bytes
}

fn sample_font(id: &str, family: &str, mono: bool) -> TerminalFontInfo {
    TerminalFontInfo {
        id: id.to_string(),
        family: family.to_string(),
        monospace: mono,
        size_bytes: 1024,
    }
}

fn unique_font_dir(tag: &str) -> PathBuf {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!("rc-term-fonts-{tag}-{}-{ns}", std::process::id()))
}

#[test]
fn font_cache_validates_magic_isolates_namespaces_and_evicts_lru_16() {
    assert!(sanitize_cached_font_id("../evil").is_err());
    assert!(sanitize_cached_font_id("bad/id").is_err());
    assert!(sanitize_cached_font_id("").is_err());
    assert!(validate_sfnt_magic(b"<html>not a font</html>").is_none());
    assert_eq!(validate_sfnt_magic(&fake_ttf(1)), Some("ttf"));
    assert_eq!(validate_sfnt_magic(&fake_otf(2)), Some("otf"));

    let k1 = device_scoped_font_cache_key(Some("111222333"), "abc_123").unwrap();
    let k2 = device_scoped_font_cache_key(Some("999888777"), "abc_123").unwrap();
    let k_unscoped = device_scoped_font_cache_key(None, &k1).unwrap();
    assert_ne!(k1, k2);
    assert_ne!(k1, k_unscoped);
    assert!(k1.starts_with("d_"));
    assert!(k_unscoped.starts_with("u_"));
    assert!(k1.len() <= 64);

    let dir = unique_font_dir("lru");
    for i in 0..(MAX_DISK_CACHED_FONTS + 4) {
        let key = format!("font_{i:02}");
        let bytes = if i % 2 == 0 {
            fake_ttf(i as u8)
        } else {
            fake_otf(i as u8)
        };
        let saved = save_cached_remote_font_to_dir(&dir, &key, &bytes).unwrap();
        assert!(saved.is_file());
    }
    let count = fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            matches!(
                e.path().extension().and_then(|s| s.to_str()),
                Some("ttf" | "otf")
            )
        })
        .count();
    assert_eq!(count, MAX_DISK_CACHED_FONTS);

    let latest_key = format!("font_{:02}", MAX_DISK_CACHED_FONTS + 3);
    assert!(find_cached_remote_font_in_dir(&dir, &latest_key).is_some());

    // 扩展名与魔数不匹配时必须拒绝（伪装成 .ttf 的 OTF 头）
    let mismatch_path = dir.join("fake_ext.ttf");
    fs::write(&mismatch_path, fake_otf(99)).unwrap();
    assert!(find_cached_remote_font_in_dir(&dir, "fake_ext").is_none());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn xaml_font_family_sanitizes_separators_uri_and_markup_chars() {
    assert_eq!(
        sanitize_xaml_font_family(Some(
            "JetBrains Mono, /C:\\Evil#Uri;\"{ThemeResource}<>&'\n"
        ))
        .as_deref(),
        Some("JetBrains Mono CEvilUriThemeResource")
    );
    assert_eq!(
        build_xaml_font_family_stack(TerminalFontSource::Local, Some("MesloLGS NF"), false),
        format!("MesloLGS NF, {DEFAULT_TERMINAL_FONT_STACK}")
    );
    assert_eq!(
        build_xaml_font_family_stack(TerminalFontSource::Remote, Some("MesloLGS NF"), false),
        DEFAULT_TERMINAL_FONT_STACK
    );
    assert_eq!(
        build_xaml_font_family_stack(TerminalFontSource::Remote, Some("MesloLGS NF"), true),
        format!("MesloLGS NF, {DEFAULT_TERMINAL_FONT_STACK}")
    );
}

#[test]
fn font_state_prevents_cross_source_contamination_and_stale_remote_races() {
    let mut st = TerminalFontState::new();
    st.local_fonts = vec![
        sample_font("f1", "JetBrains Mono", true),
        sample_font("f2", "Arial", false),
        sample_font("f3", "Cascadia Code", true),
    ];
    st.local_loaded = true;
    st.open_modal();
    st.set_draft_source(TerminalFontSource::Local);
    assert_eq!(st.filtered_draft_fonts().len(), 2);

    st.search_query = "jet".to_string();
    assert_eq!(st.filtered_draft_fonts().len(), 1);
    assert_eq!(st.filtered_draft_fonts()[0].family, "JetBrains Mono");

    st.monospace_only = false;
    st.search_query.clear();
    assert_eq!(st.filtered_draft_fonts().len(), 3);

    // 未选字体时构建 local patch 应报错
    assert!(st.build_draft_patch().is_err());

    st.select_draft_font(
        TerminalFontSource::Local,
        "f1".to_string(),
        "JetBrains Mono".to_string(),
    );
    // 切换到 Remote 页签时必须清空 draft_family/draft_font_id，防止跨源污染
    st.set_draft_source(TerminalFontSource::Remote);
    assert!(st.draft_family.is_none());
    assert!(st.draft_font_id.is_none());
    assert!(st.build_draft_patch().is_err());

    // 选一个远程字体并持久化
    st.select_draft_font(
        TerminalFontSource::Remote,
        "rf1".to_string(),
        "RemoteMono".to_string(),
    );
    st.set_draft_size(16);
    let remote_patch = st.build_draft_patch().unwrap();
    let mut prefs = AppPrefs::default();
    prefs.apply_terminal_patch(remote_patch).unwrap();
    st.sync_from_prefs(&prefs);
    assert_eq!(st.source, TerminalFontSource::Remote);
    assert_eq!(st.font_id.as_deref(), Some("rf1"));

    // 再切回 Local（无 font_id）持久化时必须清除旧 remote font_id
    st.open_modal();
    st.set_draft_source(TerminalFontSource::Local);
    st.draft_family = Some("Cascadia Code".to_string());
    let local_patch = st.build_draft_patch().unwrap();
    prefs.apply_terminal_patch(local_patch).unwrap();
    assert_eq!(prefs.terminal_font_source, "local");
    assert_eq!(prefs.terminal_font_id, None);
    st.sync_from_prefs(&prefs);
    assert_eq!(st.font_id, None);

    // A -> B -> A 乱序与跨会话竞态：旧 seq1 绝不能覆盖 seq3 或污染新会话
    let seq1 = st.begin_remote_font_fetch("rf1", "RemoteMono").unwrap();
    assert!(st.begin_remote_font_fetch("rf1", "RemoteMono").is_none());
    let _seq2 = st.begin_remote_font_fetch("rf2", "OtherMono").unwrap();
    let seq3 = st.begin_remote_font_fetch("rf1", "RemoteMono").unwrap();
    assert_ne!(seq1, seq3);

    // 过期 seq1 即使 font_id 与当前相同也必须被丢弃
    assert!(!st.on_remote_font_loaded(seq1, "rf1", "RemoteMono", true, true, None));
    assert!(st.remote_fetch_in_flight.is_some());

    // 当前 seq3 生效：非本机已装但 GDI 已加载 → 挂非阻塞安装提示
    assert!(st.on_remote_font_loaded(seq3, "rf1", "RemoteMono", true, true, None));
    assert_eq!(
        st.loaded_remote_font,
        Some(("rf1".to_string(), "RemoteMono".to_string()))
    );
    assert!(st.fallback_notice.is_some());

    // 切换会话后旧拉取回包必须被拒绝（即使 saved prefs 仍为 Remote + rf1）
    let seq4 = st.begin_remote_font_fetch("rf1", "RemoteMono").unwrap();
    st.reset_remote_for_session();
    assert!(!st.on_remote_font_loaded(seq4, "rf1", "RemoteMono", true, true, None));
    assert!(st.loaded_remote_font.is_none());
}
