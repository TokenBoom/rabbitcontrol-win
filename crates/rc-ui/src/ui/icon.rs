//! 图标运行时：按名字换 `PathIcon` 的几何。
//!
//! 界面图标都是 `PathIcon`：只填充、不缩放，缩放交给外层的 `Viewbox`。
//! 运行时换图标就是 `SetData` 同一份 24 画布轮廓；菜单图标另有一档预缩放样式。

use windows::core::{Interface, Result, HSTRING};
use windows::Foundation::Point;
use windows::UI::Xaml::{
    Controls::{IconElement, PathIcon},
    FrameworkElement,
    Media::{
        ArcSegment, BezierSegment, FillRule, Geometry, LineSegment, PathFigure, PathGeometry,
        PathSegment, QuadraticBezierSegment, SweepDirection,
    },
};

/// 路径数据里的一个图元。
#[derive(Debug, Clone, Copy, PartialEq)]
enum Seg {
    Move(f32, f32),
    Line(f32, f32),
    Cubic(f32, f32, f32, f32, f32, f32),
    Quad(f32, f32, f32, f32),
    Arc(f32, f32, f32, bool, bool, f32, f32),
    Close,
}

/// 解析路径数据（`M`/`L`/`C`/`Q`/`A`/`Z`，绝对坐标，逗号或空格分隔）。
fn parse(data: &str) -> Result<Vec<Seg>> {
    let mut out = Vec::new();
    let bytes = data.as_bytes();
    let mut at = 0;
    let mut cmd = b' ';
    let skip_ws = |mut i: usize| {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        i
    };
    let number = |i: usize| -> Result<(f32, usize)> {
        let start = i;
        let mut j = i;
        while j < bytes.len()
            && (bytes[j].is_ascii_digit()
                || bytes[j] == b'.'
                || bytes[j] == b'-'
                || bytes[j] == b'+'
                || bytes[j] == b'e'
                || bytes[j] == b'E')
        {
            j += 1;
        }
        if start == j {
            return Err(invalid(format!("路径数据里缺数字（位置 {i}）")));
        }
        let text =
            std::str::from_utf8(&bytes[start..j]).map_err(|_| invalid("路径数据不是 UTF-8"))?;
        text.parse::<f32>()
            .map(|v| (v, j))
            .map_err(|_| invalid(format!("路径数据里的数字解析失败：{text}")))
    };
    let take = |at: &mut usize, count: usize| -> Result<Vec<f32>> {
        let mut values = Vec::with_capacity(count);
        for _ in 0..count {
            *at = skip_ws(*at);
            let (v, next) = number(*at)?;
            values.push(v);
            *at = next;
        }
        Ok(values)
    };
    loop {
        at = skip_ws(at);
        let Some(&byte) = bytes.get(at) else { break };
        if byte.is_ascii_alphabetic() {
            cmd = byte;
            at += 1;
            if cmd == b'Z' {
                out.push(Seg::Close);
                continue;
            }
        }
        match cmd {
            b'M' => {
                let v = take(&mut at, 2)?;
                out.push(Seg::Move(v[0], v[1]));
                // 后续坐标按隐式 LineTo 处理
                cmd = b'L';
            }
            b'L' => {
                let v = take(&mut at, 2)?;
                out.push(Seg::Line(v[0], v[1]));
            }
            b'C' => {
                let v = take(&mut at, 6)?;
                out.push(Seg::Cubic(v[0], v[1], v[2], v[3], v[4], v[5]));
            }
            b'Q' => {
                let v = take(&mut at, 4)?;
                out.push(Seg::Quad(v[0], v[1], v[2], v[3]));
            }
            b'A' => {
                let v = take(&mut at, 7)?;
                out.push(Seg::Arc(
                    v[0],
                    v[1],
                    v[2],
                    v[3] != 0.0,
                    v[4] != 0.0,
                    v[5],
                    v[6],
                ));
            }
            other => {
                return Err(invalid(format!(
                    "路径数据里有不认的指令：{}",
                    other as char
                )))
            }
        }
    }
    Ok(out)
}

fn invalid(message: impl Into<String>) -> windows::core::Error {
    windows::core::Error::new(
        windows::Win32::Foundation::E_INVALIDARG,
        HSTRING::from(message.into()),
    )
}

/// 手工搭一个图标的 `PathGeometry`。`px` 是目标槽位边长，24 画布坐标按这个比例缩放。
fn geometry_px(name: &str, px: f32) -> Result<Geometry> {
    let data =
        super::icons::geometry(name).ok_or_else(|| invalid(format!("图标表里没有 {name}")))?;
    build(data, px / 24.0)
}

#[cfg(test)]
pub fn geometry(name: &str) -> Result<Geometry> {
    geometry_px(name, 24.0)
}

fn build(data: &str, scale: f32) -> Result<Geometry> {
    let segments = parse(data)?;
    let geometry = PathGeometry::new()?;
    // 描边展开后的轮廓靠奇偶填充留出中空，实心品牌标同样适用
    geometry.SetFillRule(FillRule::EvenOdd)?;
    let figures = geometry.Figures()?;
    let mut current: Option<PathFigure> = None;
    for seg in segments {
        match seg {
            Seg::Move(x, y) => {
                if let Some(figure) = current.take() {
                    figures.Append(&figure)?;
                }
                let figure = PathFigure::new()?;
                figure.SetStartPoint(Point {
                    X: x * scale,
                    Y: y * scale,
                })?;
                current = Some(figure);
            }
            Seg::Close => {
                if let Some(figure) = &current {
                    figure.SetIsClosed(true)?;
                }
            }
            other => {
                let Some(figure) = &current else {
                    return Err(invalid("路径数据在第一个 M 之前就有线段"));
                };
                figure.Segments()?.Append(&segment(other, scale)?)?;
            }
        }
    }
    if let Some(figure) = current.take() {
        figures.Append(&figure)?;
    }
    geometry.cast::<Geometry>()
}

fn segment(seg: Seg, scale: f32) -> Result<PathSegment> {
    Ok(match seg {
        Seg::Line(x, y) => {
            let s = LineSegment::new()?;
            s.SetPoint(Point {
                X: x * scale,
                Y: y * scale,
            })?;
            s.cast::<PathSegment>()?
        }
        Seg::Cubic(x1, y1, x2, y2, x3, y3) => {
            let s = BezierSegment::new()?;
            s.SetPoint1(Point {
                X: x1 * scale,
                Y: y1 * scale,
            })?;
            s.SetPoint2(Point {
                X: x2 * scale,
                Y: y2 * scale,
            })?;
            s.SetPoint3(Point {
                X: x3 * scale,
                Y: y3 * scale,
            })?;
            s.cast::<PathSegment>()?
        }
        Seg::Quad(x1, y1, x2, y2) => {
            let s = QuadraticBezierSegment::new()?;
            s.SetPoint1(Point {
                X: x1 * scale,
                Y: y1 * scale,
            })?;
            s.SetPoint2(Point {
                X: x2 * scale,
                Y: y2 * scale,
            })?;
            s.cast::<PathSegment>()?
        }
        Seg::Arc(rx, ry, rotation, large, sweep, x, y) => {
            let s = ArcSegment::new()?;
            s.SetSize(windows::Foundation::Size {
                Width: rx * scale,
                Height: ry * scale,
            })?;
            s.SetRotationAngle(rotation as f64)?;
            s.SetIsLargeArc(large)?;
            s.SetSweepDirection(if sweep {
                SweepDirection::Clockwise
            } else {
                SweepDirection::Counterclockwise
            })?;
            s.SetPoint(Point {
                X: x * scale,
                Y: y * scale,
            })?;
            s.cast::<PathSegment>()?
        }
        Seg::Move(..) | Seg::Close => return Err(invalid("M / Z 不是线段")),
    })
}

/// Viewbox 里的 PathIcon，或元素本身就是 PathIcon。
fn find_icon(element: &FrameworkElement) -> Option<PathIcon> {
    if let Ok(icon) = element.clone().cast() {
        return Some(icon);
    }
    let viewbox: windows::UI::Xaml::Controls::Viewbox = element.clone().cast().ok()?;
    viewbox.Child().ok()?.cast().ok()
}

/// 换几何：Viewbox 里的 PathIcon 保持 24 画布，缩放由 Viewbox 负责。
fn apply_geometry(element: &FrameworkElement, name: &str) -> Result<()> {
    match find_icon(element) {
        Some(icon) => icon.SetData(&geometry_px(name, 24.0)?),
        None => Err(invalid(format!("元素 {element:?} 里没有图标"))),
    }
}

/// 换一个图标。
pub fn set_icon(root: &FrameworkElement, element: &str, name: &str) -> Result<()> {
    let found: FrameworkElement = root.FindName(element)?.cast()?;
    apply_geometry(&found, name)
}

/// 在多个根里找 `element` 并换图标（主窗口与会话窗口是两棵树）。
pub fn set_icon_in(roots: &[&FrameworkElement], element: &str, name: &str) -> Result<()> {
    let found = roots
        .iter()
        .find_map(|root| root.FindName(element).ok())
        .ok_or_else(|| invalid(format!("找不到图标元素 {element}")))?;
    apply_geometry(&found.cast()?, name)
}

/// 改一个图标元素的前景。
pub fn set_foreground_on(element: &FrameworkElement, hex: &str) -> Result<()> {
    let icon = find_icon(element).ok_or_else(|| invalid("元素里没有图标"))?;
    icon.cast::<IconElement>()?
        .SetForeground(&crate::ui::widgets::solid_brush(hex)?)
}
/// 按名字取图标元素并改它的前景。
pub fn set_foreground(root: &FrameworkElement, element: &str, hex: &str) -> Result<()> {
    let found: FrameworkElement = root.FindName(element)?.cast()?;
    set_foreground_on(&found, hex)
}

/// 按 `x:Key` 从应用级资源里取一个样式。
pub fn lookup_style(key: &str) -> Result<windows::UI::Xaml::Style> {
    let app = windows::UI::Xaml::Application::Current()?;
    let key = windows::Foundation::PropertyValue::CreateString(HSTRING::from(key))?;
    app.Resources()?.Lookup(&key)?.cast()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_parses() {
        for name in super::super::icons::names() {
            let data = super::super::icons::geometry(name).expect("表里有");
            let segments = parse(data).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(
                segments.iter().any(|s| matches!(s, Seg::Move(..))),
                "{name} 没有起点"
            );
        }
    }

    #[test]
    fn parses_the_commands_it_claims_to() {
        let segs = parse("M4 3L20 3C21 4 22 5 23 6Q24 25 26 27A2 2 0 1 0 10 20Z").expect("解析");
        assert_eq!(segs.len(), 6);
        assert_eq!(segs[0], Seg::Move(4.0, 3.0));
        assert_eq!(segs[1], Seg::Line(20.0, 3.0));
        assert_eq!(segs[2], Seg::Cubic(21.0, 4.0, 22.0, 5.0, 23.0, 6.0));
        assert_eq!(segs[3], Seg::Quad(24.0, 25.0, 26.0, 27.0));
        assert_eq!(segs[4], Seg::Arc(2.0, 2.0, 0.0, true, false, 10.0, 20.0));
        assert_eq!(segs[5], Seg::Close);
    }

    #[test]
    fn implicit_line_after_move() {
        let segs = parse("M1 2 3 4 5 6").expect("解析");
        assert_eq!(
            segs,
            [
                Seg::Move(1.0, 2.0),
                Seg::Line(3.0, 4.0),
                Seg::Line(5.0, 6.0)
            ]
        );
    }

    #[test]
    fn negative_and_scientific_numbers() {
        let segs = parse("M-1.5 -2e1L.5 3").expect("解析");
        assert_eq!(segs, [Seg::Move(-1.5, -20.0), Seg::Line(0.5, 3.0)]);
    }

    #[test]
    fn rejects_unknown_commands_and_garbage() {
        assert!(parse("M1 2X3 4").is_err());
        assert!(parse("M1").is_err());
        assert!(parse("").is_ok(), "空数据是合法的空路径");
    }

    #[test]
    fn unknown_icon_has_empty_geometry() {
        assert!(super::super::icons::geometry("no-such-icon").is_none());
        assert!(geometry("no-such-icon").is_err());
    }
}
