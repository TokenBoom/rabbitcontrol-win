//! 终端画布渲染与输入（挂载于独立远程终端窗口 `terminal_window.xaml`）。
//!
//! 屏幕内容来自 [`Terminal`]（纯逻辑的视口 / 选区 / 绘制指令），这里只做三件事：
//!
//! 1. **度量**：按当前选定的字体家族与字号量出等宽字宽，定下格子（列宽 / 行高 / 字间距）；
//! 2. **画**：两张叠放的 `Canvas`——底下铺底色条 / 选区 / 光标，上面放文本。元素按行入池复用，
//!    每次刷新只改属性、不重建；内容没变的行直接跳过；
//! 3. **输入**：透明的 `TextBox`（`TerminalIme`）持有键盘焦点，承接可打印字符与输入法；其余按键在
//!    `PreviewKeyDown` 里用 [`encode_key`] 编码，并统一经 `TerminalInputQueue` 分块限流发送。

use std::collections::HashMap;

use windows::core::{Interface, Result, HSTRING};
use windows::Foundation::{Size, TypedEventHandler};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MENU, VK_SHIFT};
use windows::UI::Input::PointerPointProperties;
use windows::UI::Text::{FontStyle, FontWeights, TextDecorations};
use windows::UI::Xaml::Controls::{Canvas, Control, Grid, Panel, TextBlock, TextBox};
use windows::UI::Xaml::Input::{KeyEventHandler, PointerEventHandler};
use windows::UI::Xaml::Media::{Brush, FontFamily, SolidColorBrush};
use windows::UI::Xaml::Shapes::{Rectangle, Shape};
use windows::UI::Xaml::{
    FocusState, FrameworkElement, LineStackingStrategy, RoutedEventHandler,
    SizeChangedEventHandler, TextWrapping, UIElement, Visibility,
};

use crate::biz::terminal::{Cursor, Frame, Op, ScrollRange, Terminal, TextStyle};
use crate::biz::terminal_fonts::DEFAULT_TERMINAL_FONT_STACK;
use crate::biz::terminal_keys::{encode_key, KeyAction, Modifiers};
use crate::biz::terminal_manager::TerminalViewMode;
use rc_client_core::session_bridge::SessionUpdate;

use super::super::actions::{Event, Events, TerminalEvent, TerminalPointer};
use super::super::{copy_to_clipboard, App};

/// 默认等宽字体回退栈。
const FONT_FAMILY: &str = DEFAULT_TERMINAL_FONT_STACK;
/// 默认候选字号（逻辑像素，用于无用户指定时的自适应回退度量）。
const FONT_SIZES: [f64; 5] = [13.0, 14.0, 15.0, 16.0, 17.0];
/// 量字宽用的字符个数。
const RULER_CHARS: usize = 40;
/// 右侧留给滚动条滑块的宽度。
const SCROLLBAR_LANE: f64 = 10.0;
/// 连击判定：间隔（微秒）与位移（逻辑像素）。
const DOUBLE_CLICK_US: u64 = 500_000;
const DOUBLE_CLICK_SLACK: f64 = 4.0;
/// 滚轮一格滚三行（Windows 默认）。
const WHEEL_LINES_PER_NOTCH: isize = 3;
/// 面板拖动尺寸会连续触发 `Resized`：停稳这么多 tick 再把新行列数告诉远端。
const RESIZE_DEBOUNCE_TICKS: u64 = 2;
/// 滚动条滑块最短长度（逻辑像素），再短就抓不住了。
const MIN_THUMB: f64 = 24.0;
/// 滚动条滑块的宽度与它离画面右缘的间隙（逻辑像素；宽度与 XAML 里 `TerminalThumb` 的 `Width` 一致）。
const THUMB_WIDTH: f64 = 4.0;
const THUMB_GAP: f64 = 3.0;

/// 终端格子度量（逻辑像素）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Metrics {
    /// 字号。
    pub font_size: f64,
    /// 一列的宽度：取整数，格线落在整像素上，不同颜色的相邻文本之间不会出现缝。
    pub cell: f64,
    /// 一行的高度（整数）。
    pub line: f64,
    /// 字间距（1/1000 em）：把字体原本的字宽补足到整列宽。
    pub tracking: i32,
}

fn metrics_from_advance(font_size: f64, natural: f64) -> Option<Metrics> {
    if natural <= 0.0 {
        return None;
    }
    let cell = natural.ceil();
    Some(Metrics {
        font_size,
        cell,
        line: (font_size * 1.35).round().max(12.0),
        tracking: ((cell - natural) / font_size * 1000.0).round() as i32,
    })
}

/// 在候选字号里挑一个：字宽离上一个整数最近（补足到整列的字间距最小）的那个。
fn pick_metrics(mut advance: impl FnMut(f64) -> f64) -> Option<Metrics> {
    let mut best: Option<(f64, Metrics)> = None;
    for font_size in FONT_SIZES {
        let natural = advance(font_size);
        let Some(metrics) = metrics_from_advance(font_size, natural) else {
            continue;
        };
        let leftover = (metrics.cell - natural) / font_size;
        if leftover <= 0.03 {
            return Some(metrics);
        }
        if best.is_none_or(|(ratio, _)| leftover < ratio) {
            best = Some((leftover, metrics));
        }
    }
    best.map(|(_, metrics)| metrics)
}

/// 按指定字体栈与字号用真实 XAML 文本布局量出格子度量。
pub(crate) fn measure_metrics_for(font_family: &str, font_size: f64) -> Option<Metrics> {
    let ruler = TextBlock::new().ok()?;
    ruler
        .SetFontFamily(FontFamily::CreateInstanceWithName(HSTRING::from(font_family)).ok()?)
        .ok()?;
    let sample = "0".repeat(RULER_CHARS);
    ruler.SetText(HSTRING::from(sample.as_str())).ok()?;
    let layout: UIElement = ruler.cast().ok()?;
    let _ = ruler.SetFontSize(font_size);
    let _ = layout.Measure(Size {
        Width: f32::INFINITY,
        Height: f32::INFINITY,
    });
    let natural = layout
        .DesiredSize()
        .map(|size| f64::from(size.Width) / RULER_CHARS as f64)
        .unwrap_or(0.0);
    metrics_from_advance(font_size, natural)
}

/// 用默认等宽字体族的真实 XAML 文本布局量字宽，定下初始格子度量。
pub(crate) fn measure_metrics() -> Option<Metrics> {
    let ruler = TextBlock::new().ok()?;
    ruler
        .SetFontFamily(FontFamily::CreateInstanceWithName(HSTRING::from(FONT_FAMILY)).ok()?)
        .ok()?;
    let sample = "0".repeat(RULER_CHARS);
    ruler.SetText(HSTRING::from(sample.as_str())).ok()?;
    let layout: UIElement = ruler.cast().ok()?;
    let advance = |font_size: f64| -> f64 {
        let _ = ruler.SetFontSize(font_size);
        let _ = layout.Measure(Size {
            Width: f32::INFINITY,
            Height: f32::INFINITY,
        });
        layout
            .DesiredSize()
            .map(|size| f64::from(size.Width) / RULER_CHARS as f64)
            .unwrap_or(0.0)
    };
    pick_metrics(advance)
}

/// 滚动条滑块长度：与「一屏占总行数的比例」成正比，但不短于 [`MIN_THUMB`]。
fn thumb_length(track: f64, range: ScrollRange) -> f64 {
    let total = (range.scrollable + range.page) as f64;
    (track * range.page as f64 / total).clamp(MIN_THUMB, track)
}

/// 滚动条滑块顶端离轨道顶端的距离。
fn thumb_offset(track: f64, thumb: f64, range: ScrollRange) -> f64 {
    if range.scrollable == 0 {
        return 0.0;
    }
    (track - thumb) * range.offset as f64 / range.scrollable as f64
}

#[derive(Clone)]
struct RectEl {
    shape: Shape,
    layout: FrameworkElement,
    element: UIElement,
}

#[derive(Clone)]
struct TextEl {
    text: TextBlock,
    layout: FrameworkElement,
    element: UIElement,
}

#[derive(Default)]
struct RowPool {
    rects: Vec<RectEl>,
    texts: Vec<TextEl>,
}

impl RowPool {
    fn rect(&mut self, index: usize, canvas: &Panel) -> Result<RectEl> {
        while self.rects.len() <= index {
            let rect = Rectangle::new()?;
            let element = RectEl {
                shape: rect.cast()?,
                layout: rect.cast()?,
                element: rect.cast()?,
            };
            canvas.Children()?.Append(&element.element)?;
            self.rects.push(element);
        }
        Ok(self.rects[index].clone())
    }

    fn text(
        &mut self,
        index: usize,
        canvas: &Panel,
        font_family: &str,
        metrics: Metrics,
    ) -> Result<TextEl> {
        while self.texts.len() <= index {
            let block = TextBlock::new()?;
            block.SetFontFamily(FontFamily::CreateInstanceWithName(HSTRING::from(
                font_family,
            ))?)?;
            block.SetFontSize(metrics.font_size)?;
            block.SetCharacterSpacing(metrics.tracking)?;
            block.SetLineHeight(metrics.line)?;
            block.SetLineStackingStrategy(LineStackingStrategy::BlockLineHeight)?;
            block.SetIsTextScaleFactorEnabled(false)?;
            block.SetIsTextSelectionEnabled(false)?;
            block.SetTextWrapping(TextWrapping::NoWrap)?;
            let element = TextEl {
                text: block.clone(),
                layout: block.cast()?,
                element: block.cast()?,
            };
            element.layout.SetHeight(metrics.line)?;
            canvas.Children()?.Append(&element.element)?;
            self.texts.push(element);
        }
        Ok(self.texts[index].clone())
    }
}

/// 终端画面上可变的部分：度量、字体栈、元素池、画刷缓存与指针状态。
pub(crate) struct TerminalView {
    /// 格子度量；XAML 量不出来时为 `None`。
    pub metrics: Option<Metrics>,
    /// 当前画布使用的 XAML 字体家族栈。
    pub font_family: String,
    /// 字体或字号刚变更，下一帧需重建元素池。
    font_pool_dirty: bool,
    /// 画面的宽高（画滚动条滑块用）。
    track: Option<(f64, f64)>,
    rows: Vec<RowPool>,
    brushes: HashMap<u32, Brush>,
    last: Option<Frame>,
    cursor: Option<Cursor>,
    last_press: Option<(u64, f64, f64)>,
    clicks: u8,
    selecting: bool,
    thumb_drag: Option<f64>,
}

impl Default for TerminalView {
    fn default() -> Self {
        Self {
            metrics: None,
            font_family: FONT_FAMILY.to_string(),
            font_pool_dirty: false,
            track: None,
            rows: Vec::new(),
            brushes: HashMap::new(),
            last: None,
            cursor: None,
            last_press: None,
            clicks: 0,
            selecting: false,
            thumb_drag: None,
        }
    }
}

impl TerminalView {
    /// 下一帧全部重画（会话换了 / 画面行数变了之后）。
    pub(crate) fn invalidate(&mut self) {
        self.last = None;
    }

    /// 关闭或重建独立终端窗口时清空旧 XAML 元素池与画刷缓存，防止持有已销毁 Island 引用。
    pub(crate) fn reset_pool(&mut self) {
        self.rows.clear();
        self.brushes.clear();
        self.last = None;
        self.cursor = None;
        self.track = None;
        self.selecting = false;
        self.thumb_drag = None;
        self.font_pool_dirty = true;
    }

    /// 更新当前终端画布字体族与字号，并重新测量单元格几何。
    pub(crate) fn set_font(&mut self, font_family: &str, font_size: f64) {
        self.font_family = font_family.to_string();
        self.metrics = measure_metrics_for(font_family, font_size).or_else(measure_metrics);
        self.font_pool_dirty = true;
        self.last = None;
    }
}

fn brush(brushes: &mut HashMap<u32, Brush>, color: u32) -> Result<Brush> {
    if let Some(brush) = brushes.get(&color) {
        return Ok(brush.clone());
    }
    let brush = SolidColorBrush::CreateInstanceWithColor(windows::UI::Color {
        A: 255,
        R: (color >> 16) as u8,
        G: (color >> 8) as u8,
        B: color as u8,
    })?;
    let brush: Brush = brush.cast()?;
    brushes.insert(color, brush.clone());
    Ok(brush)
}

fn decorations(style: TextStyle) -> TextDecorations {
    let mut value = TextDecorations::None;
    if style.underline {
        value |= TextDecorations::Underline;
    }
    if style.strike {
        value |= TextDecorations::Strikethrough;
    }
    value
}

#[allow(clippy::too_many_arguments)]
fn draw_row(
    ops: &[Op],
    row: usize,
    pool: &mut RowPool,
    bg: &Panel,
    fg: &Panel,
    font_family: &str,
    metrics: Metrics,
    brushes: &mut HashMap<u32, Brush>,
) -> Result<()> {
    let top = row as f64 * metrics.line;
    let (mut rects, mut texts) = (0usize, 0usize);
    for op in ops {
        match op {
            Op::Rect { col, cols, color } => {
                let rect = pool.rect(rects, bg)?;
                rect.shape.SetFill(&brush(brushes, color.to_hex())?)?;
                Canvas::SetLeft(&rect.element, *col as f64 * metrics.cell)?;
                Canvas::SetTop(&rect.element, top)?;
                rect.layout.SetWidth(*cols as f64 * metrics.cell)?;
                rect.layout.SetHeight(metrics.line)?;
                rect.element.SetVisibility(Visibility::Visible)?;
                rects += 1;
            }
            Op::Text {
                col,
                text,
                color,
                style,
            } => {
                let block = pool.text(texts, fg, font_family, metrics)?;
                block.text.SetText(HSTRING::from(text.as_str()))?;
                block.text.SetForeground(&brush(brushes, color.to_hex())?)?;
                block.text.SetFontWeight(if style.bold {
                    FontWeights::SemiBold()?
                } else {
                    FontWeights::Normal()?
                })?;
                block.text.SetFontStyle(if style.italic {
                    FontStyle::Italic
                } else {
                    FontStyle::Normal
                })?;
                block.text.SetTextDecorations(decorations(*style))?;
                Canvas::SetLeft(&block.element, *col as f64 * metrics.cell)?;
                Canvas::SetTop(&block.element, top)?;
                block.element.SetVisibility(Visibility::Visible)?;
                texts += 1;
            }
        }
    }
    for rect in pool.rects.iter().skip(rects) {
        rect.element.SetVisibility(Visibility::Collapsed)?;
    }
    for text in pool.texts.iter().skip(texts) {
        text.element.SetVisibility(Visibility::Collapsed)?;
    }
    Ok(())
}

fn cell_at(terminal: &Terminal, metrics: Metrics, x: f64, y: f64) -> (usize, usize) {
    let (cols, rows) = terminal.size();
    let row = (y / metrics.line).floor().clamp(0.0, rows as f64 - 1.0) as usize;
    let col = (x / metrics.cell).floor().clamp(0.0, cols as f64) as usize;
    (terminal.viewport_top() + row, col)
}

fn pressed_modifiers() -> Modifiers {
    let down = |key: u16| unsafe { GetKeyState(i32::from(key)) } < 0;
    Modifiers {
        shift: down(VK_SHIFT.0),
        ctrl: down(VK_CONTROL.0),
        alt: down(VK_MENU.0),
    }
}

fn pressed_button(properties: &PointerPointProperties) -> u8 {
    let down =
        |probe: fn(&PointerPointProperties) -> Result<bool>| probe(properties).unwrap_or(false);
    if down(PointerPointProperties::IsLeftButtonPressed) {
        0
    } else if down(PointerPointProperties::IsRightButtonPressed) {
        1
    } else if down(PointerPointProperties::IsMiddleButtonPressed) {
        2
    } else {
        0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PointerTarget {
    Screen,
    Thumb,
}

fn wire_pointer(element: &UIElement, target: PointerTarget, events: Events) -> Result<()> {
    let pressed = element.clone();
    let sender = events.clone();
    let reference = element.clone();
    element.PointerPressed(PointerEventHandler::new(move |_, args| {
        if let Some(args) = args {
            let point = args.GetCurrentPoint(&reference)?;
            let position = point.Position()?;
            let (x, y) = (f64::from(position.X), f64::from(position.Y));
            let pointer = match target {
                PointerTarget::Screen => TerminalPointer::Press {
                    x,
                    y,
                    button: pressed_button(&point.Properties()?),
                    time_us: point.Timestamp()?,
                },
                PointerTarget::Thumb => TerminalPointer::Thumb { y, pressed: true },
            };
            if let Ok(id) = args.Pointer() {
                let _ = pressed.CapturePointer(&id);
            }
            args.SetHandled(true)?;
            sender.send(Event::Terminal(TerminalEvent::Pointer(pointer)));
        }
        Ok(())
    }))?;
    let sender = events.clone();
    let reference = element.clone();
    element.PointerMoved(PointerEventHandler::new(move |_, args| {
        if let Some(args) = args {
            let point = args.GetCurrentPoint(&reference)?;
            let position = point.Position()?;
            let (x, y) = (f64::from(position.X), f64::from(position.Y));
            let pointer = match target {
                PointerTarget::Screen => {
                    if point.Properties()?.IsLeftButtonPressed().unwrap_or(false) {
                        Some(TerminalPointer::Move { x, y })
                    } else {
                        None
                    }
                }
                PointerTarget::Thumb => Some(TerminalPointer::Thumb { y, pressed: false }),
            };
            if let Some(pointer) = pointer {
                sender.send(Event::Terminal(TerminalEvent::Pointer(pointer)));
            }
        }
        Ok(())
    }))?;
    let sender = events.clone();
    element.PointerReleased(PointerEventHandler::new(move |_, args| {
        if let Some(args) = args {
            args.SetHandled(true)?;
            sender.send(Event::Terminal(TerminalEvent::Pointer(
                TerminalPointer::Release,
            )));
        }
        Ok(())
    }))?;
    if target == PointerTarget::Screen {
        let sender = events;
        element.PointerWheelChanged(PointerEventHandler::new(move |_, args| {
            if let Some(args) = args {
                let delta = args
                    .GetCurrentPoint(None)?
                    .Properties()?
                    .MouseWheelDelta()?;
                args.SetHandled(true)?;
                sender.send(Event::Terminal(TerminalEvent::Pointer(
                    TerminalPointer::Wheel { delta },
                )));
            }
            Ok(())
        }))?;
    }
    Ok(())
}

/// 异步读剪贴板文本，结果附带 `(attempt_id, term_id)` 经事件通道回传防跨会话/切标签串贴。
fn read_clipboard_text(events: Events, attempt_id: u64, term_id: Option<u32>) {
    use windows::ApplicationModel::DataTransfer::Clipboard;
    use windows::Foundation::AsyncOperationCompletedHandler;

    let outcome = Clipboard::GetContent().and_then(|content| content.GetTextAsync());
    match outcome {
        Ok(operation) => {
            let _ =
                operation.SetCompleted(AsyncOperationCompletedHandler::new(move |operation, _| {
                    let result = operation.as_ref().map_or_else(
                        || Err("读取剪贴板失败".to_string()),
                        |operation| {
                            operation
                                .get()
                                .map(|text: HSTRING| text.to_string())
                                .map_err(|err| err.to_string())
                        },
                    );
                    events.send(Event::ClipboardRead {
                        attempt_id,
                        term_id,
                        result,
                    });
                    Ok(())
                }));
        }
        Err(err) => events.send(Event::ClipboardRead {
            attempt_id,
            term_id,
            result: Err(err.to_string()),
        }),
    }
}

/// 调试用：`--demo-terminal`。直接在独立远程终端窗口内演示实况终端渲染与本地回显。
#[cfg(debug_assertions)]
impl App {
    pub(crate) fn start_terminal_demo(&mut self) -> Result<()> {
        self.terminal_demo = Some(crate::biz::terminal_demo::Demo::new());
        Ok(())
    }

    fn open_terminal_demo_window(&mut self) -> Result<()> {
        self.ensure_terminal_window("终端演示")?;
        self.term.manager.view_mode = TerminalViewMode::Live;
        self.term.manager.active_term_id = Some(0);
        self.terminal.reset();
        self.terminal_demo = Some(crate::biz::terminal_demo::Demo::new());
        self.sync_terminal_window_ui()?;
        self.show_terminal_toast("调试演示：输出是脚本放的，键入会本地回显")?;
        let _ = self.focus_terminal();
        self.terminal_dirty = true;
        Ok(())
    }

    #[cfg(debug_assertions)]
    pub(crate) fn pump_terminal_demo(&mut self) -> Result<()> {
        let Some(demo) = self.terminal_demo.as_mut() else {
            return Ok(());
        };
        if self.term.host.is_none() {
            return self.open_terminal_demo_window();
        }
        if let Some(chunk) = demo.next_chunk() {
            self.terminal.feed_output(&chunk);
            self.terminal_dirty = true;
        }
        if !self.logged_in {
            self.terminal_tick()?;
        }
        Ok(())
    }
}

impl App {
    /// 独立终端窗口创建后给终端画布与 IME 接线（元素位于 `self.term.host` 根）。
    pub(crate) fn wire_terminal(&self) -> Result<()> {
        let ime: TextBox = self.term_find("TerminalIme")?;
        let ime_element: UIElement = ime.clone().cast()?;
        ime_element.PreviewKeyDown(KeyEventHandler::new({
            let events = self.sender();
            move |_, args| {
                if let Some(args) = args {
                    let code = args.Key()?.0 as u32;
                    let mods = pressed_modifiers();
                    let action = encode_key(code, mods, false);
                    if action.is_consumed() && !matches!(code, 0x10..=0x12) {
                        args.SetHandled(true)?;
                        events.send(Event::Terminal(TerminalEvent::Key {
                            code,
                            shift: mods.shift,
                            ctrl: mods.ctrl,
                            alt: mods.alt,
                        }));
                    }
                }
                Ok(())
            }
        }))?;
        ime.TextChanged(windows::UI::Xaml::Controls::TextChangedEventHandler::new({
            let events = self.sender();
            move |_, _| {
                events.send(Event::Terminal(TerminalEvent::TextCommitted));
                Ok(())
            }
        }))?;
        let composition = ime
            .TextCompositionStarted(TypedEventHandler::<
                TextBox,
                windows::UI::Xaml::Controls::TextCompositionStartedEventArgs,
            >::new({
                let events = self.sender();
                move |_, _| {
                    events.send(Event::Terminal(TerminalEvent::Composition(true)));
                    Ok(())
                }
            }))
            .and_then(|_| {
                ime.TextCompositionEnded(TypedEventHandler::<
                    TextBox,
                    windows::UI::Xaml::Controls::TextCompositionEndedEventArgs,
                >::new({
                    let events = self.sender();
                    move |_, _| {
                        events.send(Event::Terminal(TerminalEvent::Composition(false)));
                        Ok(())
                    }
                }))
            });
        if composition.is_err() {
            tracing::info!("[ui] 终端：输入法组合事件不可用（旧系统），输入按逐字上屏处理");
        }
        ime_element.GotFocus(RoutedEventHandler::new({
            let events = self.sender();
            move |_, _| {
                events.send(Event::Terminal(TerminalEvent::Focus(true)));
                Ok(())
            }
        }))?;
        ime_element.LostFocus(RoutedEventHandler::new({
            let events = self.sender();
            move |_, _| {
                events.send(Event::Terminal(TerminalEvent::Focus(false)));
                Ok(())
            }
        }))?;
        let host: UIElement = self.term_find::<Grid>("TerminalHost")?.cast()?;
        wire_pointer(&host, PointerTarget::Screen, self.sender())?;
        let host_layout: FrameworkElement = host.cast()?;
        host_layout.SizeChanged(SizeChangedEventHandler::new({
            let events = self.sender();
            move |_, _| {
                events.send(Event::Terminal(TerminalEvent::Resized));
                Ok(())
            }
        }))?;
        let thumb: UIElement = self.term_find::<Rectangle>("TerminalThumb")?.cast()?;
        wire_pointer(&thumb, PointerTarget::Thumb, self.sender())
    }

    /// 终端画布事件（UI 线程）。
    pub(crate) fn on_terminal_event(&mut self, event: TerminalEvent) -> Result<()> {
        match event {
            TerminalEvent::Key {
                code,
                shift,
                ctrl,
                alt,
            } => self.on_terminal_key(code, Modifiers { shift, ctrl, alt }),
            TerminalEvent::TextCommitted => self.on_terminal_text(),
            TerminalEvent::Composition(active) => {
                self.terminal_composing = active;
                if !active {
                    self.on_terminal_text()?;
                }
                Ok(())
            }
            TerminalEvent::Focus(focused) => {
                self.terminal_focused = focused;
                self.terminal_dirty = true;
                Ok(())
            }
            TerminalEvent::Pointer(pointer) => self.on_terminal_pointer(pointer),
            TerminalEvent::Resized => self.fit_terminal_grid(),
        }
    }

    fn on_terminal_key(&mut self, code: u32, mods: Modifiers) -> Result<()> {
        if !self.terminal_input_allowed() {
            return Ok(());
        }
        self.terminal_blink.touch(self.tick);
        match encode_key(code, mods, self.terminal.screen().application_cursor_keys()) {
            KeyAction::Send(bytes) => self.send_terminal_input(&bytes),
            KeyAction::Copy => self.copy_terminal_selection(),
            KeyAction::Paste => {
                self.request_terminal_paste();
                Ok(())
            }
            KeyAction::ScrollPage(pages) => {
                self.terminal.scroll_pages(pages);
                self.terminal_dirty = true;
                Ok(())
            }
            KeyAction::Compose | KeyAction::Ignore => Ok(()),
        }
    }

    fn on_terminal_text(&mut self) -> Result<()> {
        if self.terminal_composing {
            return Ok(());
        }
        let Some(ime) = self.term_find_opt::<TextBox>("TerminalIme") else {
            return Ok(());
        };
        let text = ime.Text().unwrap_or_default().to_string();
        if text.is_empty() {
            return Ok(());
        }
        ime.SetText(HSTRING::new())?;
        if self.terminal_input_allowed() {
            self.terminal_blink.touch(self.tick);
            self.send_terminal_input(text.as_bytes())?;
        }
        Ok(())
    }

    fn on_terminal_pointer(&mut self, pointer: TerminalPointer) -> Result<()> {
        let Some(metrics) = self.terminal_view.metrics else {
            return Ok(());
        };
        match pointer {
            TerminalPointer::Press {
                x,
                y,
                button,
                time_us,
            } => match button {
                0 => {
                    self.focus_terminal()?;
                    let clicks = match self.terminal_view.last_press {
                        Some((last_us, last_x, last_y))
                            if time_us.saturating_sub(last_us) < DOUBLE_CLICK_US
                                && (x - last_x).abs() < DOUBLE_CLICK_SLACK
                                && (y - last_y).abs() < DOUBLE_CLICK_SLACK =>
                        {
                            self.terminal_view.clicks % 3 + 1
                        }
                        _ => 1,
                    };
                    self.terminal_view.last_press = Some((time_us, x, y));
                    self.terminal_view.clicks = clicks;
                    self.terminal
                        .select_at(cell_at(&self.terminal, metrics, x, y), clicks);
                    self.terminal_view.selecting = true;
                }
                1 => {
                    self.focus_terminal()?;
                    if self.terminal.has_selection() {
                        self.copy_terminal_selection()?;
                    } else {
                        self.request_terminal_paste();
                    }
                }
                _ => {}
            },
            TerminalPointer::Move { x, y } => {
                if self.terminal_view.selecting {
                    self.terminal
                        .extend_selection(cell_at(&self.terminal, metrics, x, y));
                }
            }
            TerminalPointer::Release => {
                self.terminal_view.selecting = false;
                self.terminal_view.thumb_drag = None;
            }
            TerminalPointer::Wheel { delta } => {
                let notches = isize::from(delta as i16) / 120;
                self.terminal.scroll_by(-notches * WHEEL_LINES_PER_NOTCH);
            }
            TerminalPointer::Thumb { y, pressed } => {
                let Some(track) = self.terminal_view.track.map(|(_, height)| height) else {
                    return Ok(());
                };
                let range = self.terminal.scroll_range();
                let thumb = thumb_length(track, range);
                if pressed {
                    let offset = thumb_offset(track, thumb, range);
                    self.terminal_view.thumb_drag =
                        Some(if (offset..=offset + thumb).contains(&y) {
                            y - offset
                        } else {
                            thumb / 2.0
                        });
                }
                if let Some(grab) = self.terminal_view.thumb_drag {
                    let fraction = ((y - grab) / (track - thumb).max(1.0)).clamp(0.0, 1.0);
                    self.terminal
                        .scroll_to_offset((fraction * range.scrollable as f64).round() as usize);
                }
            }
        }
        self.terminal_dirty = true;
        Ok(())
    }

    fn terminal_shown(&self) -> bool {
        self.term.host.is_some()
            && self.term.manager.view_mode == TerminalViewMode::Live
            && !self.term.lock.is_blocking()
    }

    fn terminal_input_allowed(&self) -> bool {
        #[cfg(debug_assertions)]
        if self.terminal_demo.is_some() {
            return true;
        }
        self.term.manager.view_mode == TerminalViewMode::Live
            && self.term.manager.is_active_connected()
            && self.terminal_allowed
            && !self.term.lock.is_blocking()
            && !self.term.fonts.modal_open
            && self.term.manager.rename_target_term_id.is_none()
    }

    pub(crate) fn focus_terminal(&self) -> Result<()> {
        let Some(ime) = self.term_find_opt::<TextBox>("TerminalIme") else {
            return Ok(());
        };
        let control: Control = ime.cast()?;
        control.Focus(FocusState::Programmatic)?;
        Ok(())
    }

    /// 将字节经 `TerminalInputQueue` 分块限流发往远端终端。
    pub(crate) fn send_terminal_input(&mut self, bytes: &[u8]) -> Result<()> {
        #[cfg(debug_assertions)]
        if let Some(output) = self.terminal_demo.as_mut().map(|demo| demo.echo(bytes)) {
            self.terminal.feed_output(&output);
            self.terminal_dirty = true;
            return Ok(());
        }
        self.enqueue_terminal_input_bytes(bytes)
    }

    fn copy_terminal_selection(&mut self) -> Result<()> {
        let text = self.terminal.selected_text();
        if text.is_empty() {
            return Ok(());
        }
        copy_to_clipboard(&text);
        self.terminal.clear_selection();
        self.terminal_dirty = true;
        Ok(())
    }

    fn request_terminal_paste(&mut self) {
        if self.terminal_input_allowed() {
            read_clipboard_text(
                self.sender(),
                self.connect_attempt_id,
                self.term.manager.active_term_id,
            );
        }
    }

    /// 剪贴板文本读回来了（校验会话与活跃终端未切换后经分块输入队列粘贴）。
    pub(crate) fn on_clipboard_read(
        &mut self,
        attempt_id: u64,
        term_id: Option<u32>,
        result: std::result::Result<String, String>,
    ) -> Result<()> {
        if attempt_id != self.connect_attempt_id
            || term_id != self.term.manager.active_term_id
            || !self.terminal_input_allowed()
        {
            return Ok(());
        }
        match result {
            Ok(text) if !text.is_empty() => {
                #[cfg(debug_assertions)]
                if self.terminal_demo.is_some() {
                    let bytes = self.terminal.paste_bytes(&text);
                    return self.send_terminal_input(&bytes);
                }
                self.enqueue_terminal_paste_text(&text)
            }
            Ok(_) => Ok(()),
            Err(err) => self.show_terminal_toast(&format!("粘贴失败：{err}")),
        }
    }

    /// 由画布尺寸算出列数行数（窗口缩放或字号变化都会走到这里）。
    pub(crate) fn fit_terminal_grid(&mut self) -> Result<()> {
        let (Some(metrics), Some(host)) = (
            self.terminal_view.metrics,
            self.term_find_opt::<FrameworkElement>("TerminalHost"),
        ) else {
            return Ok(());
        };
        let width = host.ActualWidth()?;
        let height = host.ActualHeight()?;
        if width <= 0.0 || height <= 0.0 {
            return Ok(());
        }
        self.terminal_view.track = Some((width, height));
        let cols = ((width - SCROLLBAR_LANE) / metrics.cell).floor().max(1.0) as usize;
        let rows = (height / metrics.line).floor().max(1.0) as usize;
        if self.terminal.resize(cols, rows) {
            self.terminal_resize_due = Some(self.tick + RESIZE_DEBOUNCE_TICKS);
            self.terminal_dirty = true;
        }
        Ok(())
    }

    /// 把终端画面画到两层画布上（脏标志驱动；光标明暗变化时也重画）。
    pub(crate) fn render_terminal(&mut self) -> Result<()> {
        let active_connected = {
            #[cfg(debug_assertions)]
            {
                self.terminal_demo.is_some() || self.term.manager.is_active_connected()
            }
            #[cfg(not(debug_assertions))]
            {
                self.term.manager.is_active_connected()
            }
        };
        let cursor = match (active_connected, self.terminal_focused) {
            (false, _) => Cursor::Hidden,
            (true, false) => Cursor::Idle,
            (true, true) if self.terminal_blink.visible(self.tick) => Cursor::Solid,
            (true, true) => Cursor::Hidden,
        };
        if !self.terminal_dirty && self.terminal_view.cursor == Some(cursor) {
            return Ok(());
        }
        if !self.terminal_shown() {
            return Ok(());
        }
        self.terminal_dirty = false;
        self.terminal_view.cursor = Some(cursor);
        let Some(metrics) = self.terminal_view.metrics else {
            return Ok(());
        };
        let bg: Panel = self.term_find("TerminalBg")?;
        let fg: Panel = self.term_find("TerminalFg")?;
        let frame = self.terminal.frame(cursor);
        let view = &mut self.terminal_view;
        if view.font_pool_dirty || view.rows.len() != frame.rows.len() {
            bg.Children()?.Clear()?;
            fg.Children()?.Clear()?;
            view.rows = frame.rows.iter().map(|_| RowPool::default()).collect();
            view.last = None;
            view.font_pool_dirty = false;
        }
        let font_family = view.font_family.clone();
        for (index, ops) in frame.rows.iter().enumerate() {
            let unchanged = view.last.as_ref().and_then(|last| last.rows.get(index)) == Some(ops);
            if !unchanged {
                draw_row(
                    ops,
                    index,
                    &mut view.rows[index],
                    &bg,
                    &fg,
                    &font_family,
                    metrics,
                    &mut view.brushes,
                )?;
            }
        }
        view.last = Some(frame);

        self.render_terminal_thumb()?;
        if let Some((row, col)) = self.terminal.cursor_cell() {
            let ime: TextBox = self.term_find("TerminalIme")?;
            let ime: UIElement = ime.cast()?;
            Canvas::SetLeft(&ime, col as f64 * metrics.cell)?;
            Canvas::SetTop(&ime, row as f64 * metrics.line)?;
        }
        self.term_set_visible("TerminalThumb", self.terminal.scroll_range().scrollable > 0)?;
        self.term_set_visible("TerminalBehind", self.terminal.has_new_output())
    }

    fn render_terminal_thumb(&self) -> Result<()> {
        let (Some((width, track)), Some(thumb)) = (
            self.terminal_view.track,
            self.term_find_opt::<Rectangle>("TerminalThumb"),
        ) else {
            return Ok(());
        };
        let range = self.terminal.scroll_range();
        if range.scrollable == 0 {
            return Ok(());
        }
        let length = thumb_length(track, range);
        let thumb_layout: FrameworkElement = thumb.cast()?;
        let thumb_element: UIElement = thumb.cast()?;
        thumb_layout.SetHeight(length)?;
        Canvas::SetLeft(&thumb_element, width - THUMB_WIDTH - THUMB_GAP)?;
        Canvas::SetTop(&thumb_element, thumb_offset(track, length, range))?;
        Ok(())
    }

    /// 会话更新里与终端和工具权限有关的条目。
    pub(crate) fn apply_terminal_update(&mut self, update: &SessionUpdate) -> Result<()> {
        use rc_session::proto::TOOL_CHANNEL_TERMINAL;
        match update {
            SessionUpdate::TerminalLockState { .. }
            | SessionUpdate::TerminalUnlockResult { .. } => {
                self.handle_terminal_lock_update(update)?;
            }
            SessionUpdate::ToolPermissionDenied { channel, ui_error }
                if *channel == TOOL_CHANNEL_TERMINAL =>
            {
                self.terminal_allowed = false;
                let _ = self.sync_terminal_window_ui();
                return self
                    .show_terminal_toast(&format!("对方不允许使用终端：{}", ui_error.message));
            }
            SessionUpdate::ToolPermissionsUpdated(perms) => {
                self.on_tool_permissions(*perms)?;
                self.sync_terminal_allowed();
                let _ = self.sync_terminal_window_ui();
            }
            SessionUpdate::ToolPermissionDenied { channel, ui_error } => {
                self.on_tool_denied(*channel, ui_error)?;
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_size_is_picked_so_the_tracking_is_small() {
        let consolas = pick_metrics(|size| size * 0.5498).expect("量得出字宽");
        assert_eq!(
            consolas,
            Metrics {
                font_size: 14.0,
                cell: 8.0,
                line: 19.0,
                tracking: 22
            }
        );
        let cascadia = pick_metrics(|size| size * 0.6).expect("量得出字宽");
        assert_eq!(
            cascadia,
            Metrics {
                font_size: 13.0,
                cell: 8.0,
                line: 18.0,
                tracking: 15
            }
        );
        assert_eq!(pick_metrics(|_| 0.0), None);
    }

    #[test]
    fn thumb_maps_the_viewport_onto_the_track() {
        let range = ScrollRange {
            offset: 0,
            scrollable: 200,
            page: 50,
        };
        let track = 400.0;
        let thumb = thumb_length(track, range);
        assert!(
            (thumb - 80.0).abs() < 1e-9,
            "一屏占 50/250：滑块占轨道的 1/5"
        );
        assert_eq!(thumb_offset(track, thumb, range), 0.0);
        let end = ScrollRange {
            offset: 200,
            ..range
        };
        assert!((thumb_offset(track, thumb, end) - (track - thumb)).abs() < 1e-9);
        let long = ScrollRange {
            offset: 10,
            scrollable: 100_000,
            page: 50,
        };
        assert_eq!(thumb_length(track, long), MIN_THUMB);
        assert_eq!(
            thumb_offset(
                track,
                MIN_THUMB,
                ScrollRange {
                    offset: 0,
                    scrollable: 0,
                    page: 50
                }
            ),
            0.0
        );
    }

    /// 在真实 XAML 运行时里加载独立终端窗口，验证 `terminal_window.xaml` 可解析与画布元素池复用。
    #[test]
    #[ignore]
    fn terminal_canvas_smoke() {
        use crate::biz::vt::{CURSOR, DEFAULT_FG};
        use windows::UI::Xaml::Controls::Panel;
        use windows::UI::Xaml::Hosting::WindowsXamlManager;
        use windows::UI::Xaml::Markup::XamlReader;

        let hr = unsafe {
            windows::Win32::System::WinRT::RoInitialize(
                windows::Win32::System::WinRT::RO_INIT_SINGLETHREADED,
            )
        };
        assert!(hr.is_ok(), "RoInitialize: {hr:?}");
        let _manager =
            WindowsXamlManager::InitializeForCurrentThread().expect("XAML Islands 初始化");
        crate::app::install_styles().expect("合并样式字典");
        let root: FrameworkElement =
            XamlReader::Load(include_str!("../../ui/assets/terminal_window.xaml"))
                .expect("terminal_window.xaml 解析")
                .cast()
                .expect("应为 FrameworkElement");
        let bg: Panel = root
            .FindName("TerminalBg")
            .expect("TerminalBg")
            .cast()
            .expect("TerminalBg 是 Panel");
        let fg: Panel = root
            .FindName("TerminalFg")
            .expect("TerminalFg")
            .cast()
            .expect("TerminalFg 是 Panel");
        assert!(measure_metrics().is_some(), "量得出等宽字体的字宽");
        let metrics = Metrics {
            font_size: 14.0,
            cell: 8.0,
            line: 19.0,
            tracking: 30,
        };

        let ops = [
            Op::Rect {
                col: 3,
                cols: 1,
                color: CURSOR,
            },
            Op::Text {
                col: 0,
                text: "abc".to_string(),
                color: DEFAULT_FG,
                style: TextStyle::default(),
            },
        ];
        let mut pool = RowPool::default();
        let mut brushes = HashMap::new();
        draw_row(
            &ops,
            0,
            &mut pool,
            &bg,
            &fg,
            FONT_FAMILY,
            metrics,
            &mut brushes,
        )
        .expect("画第 1 行");
        assert_eq!(
            bg.Children().expect("底层画布").Size().expect("背景条数"),
            1
        );
        assert_eq!(
            fg.Children().expect("上层画布").Size().expect("文本块数"),
            1
        );
        draw_row(
            &[],
            0,
            &mut pool,
            &bg,
            &fg,
            FONT_FAMILY,
            metrics,
            &mut brushes,
        )
        .expect("清空第 1 行");
        let first = bg
            .Children()
            .and_then(|children| children.GetAt(0))
            .expect("第 1 个背景条");
        assert_eq!(first.Visibility().expect("可见性"), Visibility::Collapsed);
        assert_eq!(pool.rects.len(), 1, "元素留在池里");
    }
}
