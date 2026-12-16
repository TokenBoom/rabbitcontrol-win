//! W3 终端字体与字号设置弹窗 UI、本机/远程字体异步拉取与 XAML 画布热重测。

use std::sync::atomic::Ordering;

use rc_tools::fonts::TerminalFontInfo;
use windows::core::{Interface, Result, HSTRING};
use windows::UI::Xaml::Controls::Primitives::{ButtonBase, RangeBase, ToggleButton};
use windows::UI::Xaml::Controls::{
    Button, CheckBox, ContentControl, Control, StackPanel, TextBlock, TextBox,
};
use windows::UI::Xaml::Media::FontFamily;
use windows::UI::Xaml::{
    CornerRadius, FrameworkElement, HorizontalAlignment, RoutedEventHandler, Thickness,
};

use crate::app::actions::{set_checked, Action, Event};
use crate::app::{as_ui_element, panel_children, App};
use crate::biz::terminal_fonts::{
    build_xaml_font_family_stack, device_scoped_font_cache_key, find_cached_remote_font_in_dir,
    save_cached_remote_font_to_dir, terminal_font_cache_dir, TerminalFontSource,
};
use crate::ui::widgets;

impl App {
    /// 从当前内存 `AppPrefs` 同步终端字体配置。
    pub(crate) fn sync_terminal_font_from_prefs(&mut self) {
        let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner()).clone();
        self.term.fonts.sync_from_prefs(&prefs);
    }

    /// 打开字体设置弹窗并按需异步扫描本机/远端字体目录。
    pub(crate) fn open_terminal_font_modal(&mut self) -> Result<()> {
        self.sync_terminal_font_from_prefs();
        self.term.fonts.open_modal();
        self.term_set_visible("TermWinFontOverlay", true)?;
        if !self.term.fonts.local_loaded && !self.term.fonts.local_loading {
            self.spawn_scan_local_fonts();
        }
        if self.term.fonts.draft_source == TerminalFontSource::Remote
            && !self.term.fonts.remote_loaded
            && !self.term.fonts.remote_loading
        {
            self.request_remote_font_list();
        }
        self.sync_terminal_font_modal()?;
        Ok(())
    }

    pub(crate) fn close_terminal_font_modal(&mut self) -> Result<()> {
        self.term.fonts.close_modal();
        self.term_set_visible("TermWinFontOverlay", false)
    }

    pub(crate) fn on_terminal_font_tab(&mut self, tab: u8) -> Result<()> {
        let source = match tab {
            1 => TerminalFontSource::Local,
            2 => TerminalFontSource::Remote,
            _ => TerminalFontSource::Default,
        };
        self.term.fonts.set_draft_source(source);
        match source {
            TerminalFontSource::Local
                if !self.term.fonts.local_loaded && !self.term.fonts.local_loading =>
            {
                self.spawn_scan_local_fonts();
            }
            TerminalFontSource::Remote
                if !self.term.fonts.remote_loaded && !self.term.fonts.remote_loading =>
            {
                self.request_remote_font_list();
            }
            _ => {}
        }
        self.sync_terminal_font_modal()
    }

    pub(crate) fn on_terminal_font_search(&mut self, query: String) -> Result<()> {
        self.term.fonts.search_query = query;
        self.render_terminal_font_list()
    }

    pub(crate) fn on_terminal_font_mono_only(&mut self, only: bool) -> Result<()> {
        self.term.fonts.monospace_only = only;
        self.render_terminal_font_list()
    }

    pub(crate) fn on_terminal_font_refresh(&mut self) -> Result<()> {
        match self.term.fonts.draft_source {
            TerminalFontSource::Local if !self.term.fonts.local_loading => {
                self.term.fonts.local_loaded = false;
                self.spawn_scan_local_fonts();
            }
            TerminalFontSource::Remote if !self.term.fonts.remote_loading => {
                self.term.fonts.remote_loaded = false;
                self.request_remote_font_list();
            }
            _ => {}
        }
        self.sync_terminal_font_modal()
    }

    pub(crate) fn on_terminal_font_select(&mut self, id: String, family: String) -> Result<()> {
        let src = self.term.fonts.draft_source;
        self.term.fonts.select_draft_font(src, id, family);
        self.sync_terminal_font_modal()
    }

    pub(crate) fn on_terminal_font_size_changed(&mut self, size: u16) -> Result<()> {
        self.term.fonts.set_draft_size(size);
        self.sync_terminal_font_preview()
    }

    pub(crate) fn on_terminal_font_reset(&mut self) -> Result<()> {
        self.term.fonts.reset_draft_to_default();
        self.sync_terminal_font_modal()
    }

    /// 校验草稿并持久化到 `AppPrefs`，同时刷新当前画布字体度量与远程字体拉取。
    pub(crate) fn on_terminal_font_save(&mut self) -> Result<()> {
        let patch = match self.term.fonts.build_draft_patch() {
            Ok(p) => p,
            Err(err) => {
                self.term.fonts.status_message = Some(err);
                return self.sync_terminal_font_modal();
            }
        };
        if let Err(err) = self.save_prefs_patch_checked(|prefs| prefs.apply_terminal_patch(patch)) {
            self.term.fonts.status_message = Some(err);
            return self.sync_terminal_font_modal();
        }
        self.sync_terminal_font_from_prefs();
        self.close_terminal_font_modal()?;
        if self.term.fonts.source == TerminalFontSource::Remote {
            self.maybe_prefetch_saved_remote_font();
        }
        self.apply_terminal_font_to_canvas()?;
        self.sync_terminal_window_ui()?;
        self.show_terminal_toast("已保存终端字体设置")
    }

    /// 打开本地远程字体缓存目录（供用户查看或手动双击安装字体到系统）。
    pub(crate) fn on_terminal_font_open_dir(&mut self) -> Result<()> {
        let dir = terminal_font_cache_dir();
        let _ = std::fs::create_dir_all(&dir);
        if let Err(err) = crate::ui::shell::open_url(&dir.to_string_lossy()) {
            let _ = self.show_terminal_toast(&format!("打开字体目录失败：{err}"));
        }
        Ok(())
    }

    pub(crate) fn on_terminal_font_dismiss_fallback(&mut self) -> Result<()> {
        self.term.fonts.fallback_notice = None;
        self.term_set_visible("TermWinFontFallbackBar", false)
    }

    /// 后台线程异步扫描本机已安装字体（零阻塞 UI 线程）。
    fn spawn_scan_local_fonts(&mut self) {
        self.term.fonts.local_loading = true;
        let events = self.sender();
        let _ = std::thread::Builder::new()
            .name("rc-ui-scan-fonts".to_string())
            .spawn(move || {
                let fonts = rc_tools::fonts::list_local_fonts();
                events.send(Event::TerminalLocalFontsLoaded(Ok(fonts)));
            });
    }

    pub(crate) fn on_terminal_local_fonts_loaded(
        &mut self,
        result: std::result::Result<Vec<TerminalFontInfo>, String>,
    ) -> Result<()> {
        self.term.fonts.local_loading = false;
        match result {
            Ok(fonts) => {
                self.term.fonts.local_fonts = fonts;
                self.term.fonts.local_loaded = true;
            }
            Err(err) => {
                self.term.fonts.status_message = Some(err);
            }
        }
        if self.term.fonts.modal_open {
            self.sync_terminal_font_modal()?;
        }
        Ok(())
    }

    fn request_remote_font_list(&mut self) {
        let Some(active) = self.session.as_ref() else {
            self.term.fonts.status_message = Some("尚未连接到被控端，无法读取远程字体".to_string());
            return;
        };
        if !active.handle.is_running() || !self.terminal_allowed {
            self.term.fonts.status_message = Some("当前会话不可用，无法读取远程字体".to_string());
            return;
        }
        self.term.fonts.remote_loading = true;
        if let Err(err) = active.handle.tools().terminal_list_remote_fonts() {
            self.term.fonts.remote_loading = false;
            self.term.fonts.status_message = Some(format!("拉取远程字体列表失败：{err}"));
        }
    }

    pub(crate) fn on_terminal_remote_font_list(
        &mut self,
        fonts: Vec<TerminalFontInfo>,
    ) -> Result<()> {
        self.term.fonts.remote_loading = false;
        self.term.fonts.remote_loaded = true;
        self.term.fonts.remote_fonts = fonts;
        if self.term.fonts.modal_open {
            self.sync_terminal_font_modal()?;
        }
        Ok(())
    }

    /// 若当前生效配置为远程字体，先在后台线程检查本地 LRU 磁盘缓存（零阻塞 UI 线程），未命中再向被控端拉取。
    pub(crate) fn maybe_prefetch_saved_remote_font(&mut self) {
        if self.term.fonts.source != TerminalFontSource::Remote {
            return;
        }
        let (Some(font_id), Some(family)) = (
            self.term.fonts.font_id.clone(),
            self.term.fonts.family.clone(),
        ) else {
            return;
        };
        let device_key = self.session.as_ref().map(|s| s.target_id.clone());
        let Ok(scoped_key) = device_scoped_font_cache_key(device_key.as_deref(), &font_id) else {
            return;
        };
        let Some(seq) = self.term.fonts.begin_remote_font_fetch(&font_id, &family) else {
            return;
        };
        let dir = terminal_font_cache_dir();
        let events = self.sender();
        let _ = std::thread::Builder::new()
            .name("rc-ui-font-probe".to_string())
            .spawn(move || {
                let cached = find_cached_remote_font_in_dir(&dir, &scoped_key);
                events.send(Event::TerminalRemoteFontCacheChecked {
                    seq,
                    font_id,
                    family,
                    cached,
                });
            });
    }

    /// 后台本地缓存探测返回：命中则注册私有字体并刷新画布，未命中则在会话就绪时向被控端发起拉取。
    pub(crate) fn on_terminal_remote_font_cache_checked(
        &mut self,
        seq: u64,
        font_id: String,
        family: String,
        cached: Option<std::path::PathBuf>,
    ) -> Result<()> {
        let is_current = self
            .term
            .fonts
            .remote_fetch_in_flight
            .as_ref()
            .is_some_and(|(s, id, _)| *s == seq && *id == font_id);
        if !is_current {
            return Ok(());
        }
        if let Some(cached_path) = cached {
            let gdi_ok = self
                .term
                .private_fonts
                .load_font_file(&cached_path)
                .unwrap_or(false);
            if self
                .term
                .fonts
                .on_remote_font_loaded(seq, &font_id, &family, true, gdi_ok, None)
            {
                self.apply_terminal_font_to_canvas()?;
            }
            return self.sync_terminal_window_ui();
        }
        let Some(active) = self.session.as_ref() else {
            self.term.fonts.remote_fetch_in_flight = None;
            return Ok(());
        };
        if !active.handle.is_running() || !self.terminal_allowed {
            self.term.fonts.remote_fetch_in_flight = None;
            return Ok(());
        }
        if let Err(err) = active.handle.tools().terminal_fetch_remote_font(font_id) {
            self.term.fonts.remote_fetch_in_flight = None;
            self.term.fonts.status_message = Some(format!("拉取远程字体失败：{err}"));
        }
        Ok(())
    }

    /// 远端字体下载就绪：在后台线程写入按设备隔离的磁盘缓存并做 SFNT 魔数校验，再回到 UI 线程注册私有字体。
    pub(crate) fn on_terminal_remote_font_ready(
        &mut self,
        font_id: String,
        family: String,
        ok: bool,
        error: Option<String>,
    ) -> Result<()> {
        let Some((seq, inflight_id, inflight_fam)) = self.term.fonts.remote_fetch_in_flight.clone()
        else {
            return Ok(());
        };
        if inflight_id != font_id {
            return Ok(());
        }
        let effective_family = if family.trim().is_empty() {
            inflight_fam
        } else {
            family
        };
        if !ok {
            self.term.fonts.on_remote_font_loaded(
                seq,
                &font_id,
                &effective_family,
                false,
                false,
                error.as_deref(),
            );
            self.sync_terminal_window_ui()?;
            return Ok(());
        }
        let Some(active) = self.session.as_ref() else {
            self.term.fonts.remote_fetch_in_flight = None;
            return Ok(());
        };
        let bytes = match active
            .handle
            .tools()
            .terminal_get_cached_remote_font(&font_id)
        {
            Ok(b) => b,
            Err(err) => {
                self.term.fonts.on_remote_font_loaded(
                    seq,
                    &font_id,
                    &effective_family,
                    false,
                    false,
                    Some(&err),
                );
                self.sync_terminal_window_ui()?;
                return Ok(());
            }
        };
        let device_key = active.target_id.clone();
        let Ok(scoped_key) = device_scoped_font_cache_key(Some(&device_key), &font_id) else {
            self.term.fonts.remote_fetch_in_flight = None;
            return Ok(());
        };
        let dir = terminal_font_cache_dir();
        // 先卸载可能持有同一路径锁的旧 GDI 私有字体，避免 Windows 覆盖写入共享冲突
        for ext in ["ttf", "otf"] {
            let p = dir.join(format!("{scoped_key}.{ext}"));
            let _ = self.term.private_fonts.unload_font_file(&p);
        }
        let events = self.sender();
        let _ = std::thread::Builder::new()
            .name("rc-ui-font-cache".to_string())
            .spawn(move || {
                let res = save_cached_remote_font_to_dir(&dir, &scoped_key, &bytes);
                events.send(Event::TerminalRemoteFontPrepared {
                    seq,
                    font_id,
                    family: effective_family,
                    result: res,
                });
            });
        Ok(())
    }

    pub(crate) fn on_terminal_remote_font_prepared(
        &mut self,
        seq: u64,
        font_id: String,
        family: String,
        result: std::result::Result<std::path::PathBuf, String>,
    ) -> Result<()> {
        let is_current = self
            .term
            .fonts
            .remote_fetch_in_flight
            .as_ref()
            .is_some_and(|(s, id, _)| *s == seq && *id == font_id);
        if !is_current {
            return Ok(());
        }
        match result {
            Ok(path) => {
                let gdi_ok = self
                    .term
                    .private_fonts
                    .load_font_file(&path)
                    .unwrap_or(false);
                if self
                    .term
                    .fonts
                    .on_remote_font_loaded(seq, &font_id, &family, true, gdi_ok, None)
                {
                    self.apply_terminal_font_to_canvas()?;
                }
            }
            Err(err) => {
                self.term.fonts.on_remote_font_loaded(
                    seq,
                    &font_id,
                    &family,
                    false,
                    false,
                    Some(&err),
                );
            }
        }
        self.sync_terminal_window_ui()
    }

    /// 按当前生效字体与字号重新测量格子度量并刷新终端画布。
    pub(crate) fn apply_terminal_font_to_canvas(&mut self) -> Result<()> {
        if self.term.host.is_none() {
            return Ok(());
        }
        let family = self.term.fonts.effective_xaml_font_family();
        let size = self.term.fonts.effective_font_size();
        let key = (family.clone(), size.round() as u16);
        if self.terminal_view.metrics.is_some() && self.term.last_applied_font_key == key {
            return Ok(());
        }
        self.term.last_applied_font_key = key;
        self.terminal_view.set_font(&family, size);
        self.fit_terminal_grid()?;
        self.terminal_dirty = true;
        Ok(())
    }

    fn sync_terminal_font_modal(&self) -> Result<()> {
        if self.term.host.is_none() {
            return Ok(());
        }
        self.term.font_ui_suppress.store(true, Ordering::Release);
        let src = self.term.fonts.draft_source;
        for (name, checked) in [
            ("TermWinFontTabDefault", src == TerminalFontSource::Default),
            ("TermWinFontTabLocal", src == TerminalFontSource::Local),
            ("TermWinFontTabRemote", src == TerminalFontSource::Remote),
        ] {
            if let Some(toggle) = self.term_find_opt::<ToggleButton>(name) {
                let _ = set_checked(&toggle, checked);
            }
        }
        if let Some(slider) = self.term_find_opt::<RangeBase>("TermWinFontSizeSlider") {
            let _ = slider.SetValue(f64::from(self.term.fonts.draft_size));
        }
        if let Some(search) = self.term_find_opt::<TextBox>("TermWinFontSearch") {
            let cur = search.Text().unwrap_or_default().to_string();
            if cur != self.term.fonts.search_query {
                let _ = search.SetText(HSTRING::from(self.term.fonts.search_query.as_str()));
            }
        }
        if let Some(mono) = self.term_find_opt::<CheckBox>("TermWinFontMonoOnly") {
            if let Ok(toggle) = mono.cast::<ToggleButton>() {
                let _ = set_checked(&toggle, self.term.fonts.monospace_only);
            }
        }
        self.term.font_ui_suppress.store(false, Ordering::Release);

        self.term_set_visible("TermWinFontPickerPanel", src != TerminalFontSource::Default)?;
        self.sync_terminal_font_preview()?;
        self.render_terminal_font_list()
    }

    fn sync_terminal_font_preview(&self) -> Result<()> {
        let size = self.term.fonts.draft_size;
        self.term_label("TermWinFontSizeValue", &format!("{size} px"))?;
        if let Some(preview) = self.term_find_opt::<TextBlock>("TermWinFontPreview") {
            let stack = build_xaml_font_family_stack(
                self.term.fonts.draft_source,
                self.term.fonts.draft_family.as_deref(),
                true,
            );
            if let Ok(ff) = FontFamily::CreateInstanceWithName(HSTRING::from(stack.as_str())) {
                let _ = preview.SetFontFamily(&ff);
            }
            let _ = preview.SetFontSize(f64::from(size));
        }
        Ok(())
    }

    fn render_terminal_font_list(&self) -> Result<()> {
        let Some(panel) = self.term_find_opt::<StackPanel>("TermWinFontList") else {
            return Ok(());
        };
        let src = self.term.fonts.draft_source;
        let status = if let Some(msg) = self.term.fonts.status_message.as_deref() {
            msg.to_string()
        } else {
            match src {
                TerminalFontSource::Default => String::new(),
                TerminalFontSource::Local if self.term.fonts.local_loading => {
                    "正在扫描本机系统字体…".to_string()
                }
                TerminalFontSource::Remote if self.term.fonts.remote_loading => {
                    "正在拉取被控端字体列表…".to_string()
                }
                _ => {
                    let count = self.term.fonts.filtered_draft_fonts().len();
                    format!("共找到 {count} 款字体")
                }
            }
        };
        self.term_label("TermWinFontListStatus", &status)?;

        let children = panel_children(&panel)?;
        children.Clear()?;
        if src == TerminalFontSource::Default {
            return Ok(());
        }

        let filtered = self.term.fonts.filtered_draft_fonts();
        let events = self.sender();
        // 限制单次渲染 120 项防 XAML 树过深卡顿，搜索框可精准过滤全部 512 项
        for info in filtered.into_iter().take(120) {
            let selected = self
                .term
                .fonts
                .draft_family
                .as_deref()
                .is_some_and(|f| f.eq_ignore_ascii_case(&info.family))
                && (self.term.fonts.draft_font_id.is_none()
                    || self.term.fonts.draft_font_id.as_deref() == Some(info.id.as_str()));
            let btn = Button::new()?;
            let fe: FrameworkElement = btn.clone().cast()?;
            fe.SetHorizontalAlignment(HorizontalAlignment::Stretch)?;
            fe.SetHeight(32.0)?;
            let ctrl: Control = btn.clone().cast()?;
            ctrl.SetHorizontalContentAlignment(HorizontalAlignment::Left)?;
            ctrl.SetPadding(Thickness {
                Left: 10.0,
                Top: 0.0,
                Right: 10.0,
                Bottom: 0.0,
            })?;
            ctrl.SetCornerRadius(CornerRadius {
                TopLeft: 6.0,
                TopRight: 6.0,
                BottomRight: 6.0,
                BottomLeft: 6.0,
            })?;
            ctrl.SetBackground(&widgets::solid_brush(if selected {
                "#26346CFF"
            } else {
                "#00000000"
            })?)?;
            ctrl.SetBorderThickness(Thickness {
                Left: if selected { 1.0 } else { 0.0 },
                Top: if selected { 1.0 } else { 0.0 },
                Right: if selected { 1.0 } else { 0.0 },
                Bottom: if selected { 1.0 } else { 0.0 },
            })?;
            if selected {
                ctrl.SetBorderBrush(&widgets::solid_brush("#5B86FF")?)?;
            }
            let tag = if info.monospace { "等宽" } else { "比例" };
            let text = format!("{}  ({tag})", info.family);
            let tb = TextBlock::new()?;
            tb.SetText(HSTRING::from(text.as_str()))?;
            tb.SetFontSize(12.5)?;
            tb.SetForeground(&widgets::solid_brush(if selected {
                "#FFFFFF"
            } else {
                "#D0D7DE"
            })?)?;
            let content_ctrl: ContentControl = btn.clone().cast()?;
            content_ctrl.SetContent(&tb)?;

            let id = info.id.clone();
            let fam = info.family.clone();
            let sender = events.clone();
            let base: ButtonBase = btn.clone().cast()?;
            base.Click(RoutedEventHandler::new(move |_, _| {
                sender.send(Event::Click(Action::TermWinFontSelect(
                    id.clone(),
                    fam.clone(),
                )));
                Ok(())
            }))?;
            children.Append(&as_ui_element(&btn)?)?;
        }
        Ok(())
    }
}
