#!/usr/bin/env python3
"""从 macOS 端的 Lucide 图标源生成 Windows 端的图标几何表。

背景：UWP 的 PathGeometry 不接受 SVG 路径文本（Figures 属性同样失败），
只有 Path.Data / PathIcon.Data 接受，所以图标几何必须内联在每个使用点。
本脚本把图标源一次性转成「XAML 路径数据 + Rust 几何表」两种产物，供界面与
运行时切换共用同一份几何。

输入（按优先级合并，后者补充前者缺的）：
- ../rabbitcontrol-macos/crates/rc-ui/ui/index.html、session.html 的 <symbol>
- ../rabbitcontrol-macos/crates/rc-ui/ui/assets/js/*.js 里内联的 ICON_SPECS
- icons-extra.json：macOS 端没有、Windows 端语义上需要补充的 Lucide 图标

产物：
- crates/rc-ui/src/ui/assets/icons.xaml —— 每张图标一个 PathIcon（缩放到 24 画布，
  按目标像素预缩放），供菜单图标（MenuFlyoutItem.Icon 只吃 IconElement）使用；
- crates/rc-ui/src/ui/icons.rs —— 全部图标的几何数据，界面与运行时切换共用。

描边图标在 XAML 里统一走 Viewbox + Canvas + Path（描边 1.5、圆头圆角），
与 SVG 逐像素一致；实心品牌标（os-windows / os-macos / os-android）走填充。
菜单图标是 PathIcon（只填充、不缩放），所以这里预先把描边轮廓展开成填充
轮廓并缩放到目标像素。
"""

from __future__ import annotations

import json
import math
import os
import re
import sys
from pathlib import Path

from svgelements import (
    SVG,
    Arc,
    Close,
    CubicBezier,
    Line,
    Move,
    Path as SvgPath,
    QuadraticBezier,
)

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
MAC_UI = ROOT.parent / "rabbitcontrol-macos" / "crates" / "rc-ui" / "ui"
EXTRA = HERE / "icons-extra.json"

OUT_XAML = ROOT / "crates" / "rc-ui" / "src" / "ui" / "assets" / "icons.xaml"
OUT_RS = ROOT / "crates" / "rc-ui" / "src" / "ui" / "icons.rs"

# 每档尺寸一个 PathIcon 样式：界面里用到的像素档位（PathIcon 只填充、不缩放，所以按档位预缩放）
SIZES = {
    "Ic9": 9,
    "Ic10": 10,
    "Ic11": 11,
    "Ic12": 12,
    "Ic13": 13,
    "Ic14": 14,
    "Ic15": 15,
    "Ic16": 16,
    "Ic18": 18,
    "Ic20": 20,
    "Ic22": 22,
    "Ic24": 24,
}
STROKE = 1.5
MENU_PX = 16


def attr_map(text: str) -> dict[str, str]:
    return dict(re.findall(r'([a-zA-Z0-9:-]+)="([^"]*)"', text))


def parse_symbols(html: str) -> dict[str, list[tuple[str, dict[str, str]]]]:
    out: dict[str, list[tuple[str, dict[str, str]]]] = {}
    for m in re.finditer(r'<symbol id="([^"]+)"[^>]*>(.*?)</symbol>', html, re.S):
        sid, body = m.group(1), m.group(2)
        items = []
        for tm in re.finditer(r"<(path|rect|circle|line|polyline|polygon)\b([^>]*?)/?>", body):
            items.append((tm.group(1), attr_map(tm.group(2))))
        if items:
            out[sid] = items
    return out


def parse_js_icons(js: str, var: str = "var ICON_SPECS") -> dict[str, list[tuple[str, dict[str, str]]]]:
    m = re.search(re.escape(var) + r"\s*=\s*(\{.*?\n\s*\});", js, re.S)
    if not m:
        return {}
    # 把 JS 对象字面量转成 JSON，跳过双引号串、单引号改双引号、键名补引号
    pat = re.compile(r'"((?:[^"\\]|\\.)*)"|\'((?:[^\'\\]|\\.)*)\'|([a-zA-Z_][a-zA-Z0-9_-]*)\s*:')

    def to_json(match: re.Match[str]) -> str:
        if match.group(1) is not None:
            return match.group(0)
        if match.group(2) is not None:
            return json.dumps(match.group(2).replace("\\'", "'"))
        return f'"{match.group(3)}":'

    data = json.loads(pat.sub(to_json, m.group(1)))
    out: dict[str, list[tuple[str, dict[str, str]]]] = {}
    for name, spec in data.items():
        shapes = spec.get("shapes", []) if isinstance(spec, dict) else spec
        items = [(tag, {str(k): str(v) for k, v in attrs.items()}) for tag, attrs in shapes]
        if items:
            out[camel_to_kebab(name)] = items
    return out


def camel_to_kebab(name: str) -> str:
    """JS 侧的驼峰键名统一成短横线（arrowLeft → arrow-left），与 sprite 侧同名图标合并。"""
    return re.sub(r"(?<!^)(?=[A-Z])", "-", name).lower()


def parse_svg_file(path: Path) -> list[tuple[str, dict[str, str]]]:
    """官方 Lucide SVG → 图元列表（属性一律取字符串，缺省补 0）。"""
    svg = SVG.parse(str(path))
    items = []
    for el in svg.elements():
        tag = el.values.get("tag")
        if tag not in ("path", "rect", "circle", "line", "polyline", "polygon"):
            continue
        v = el.values
        a: dict[str, str] = {}
        if tag == "path":
            if not v.get("d"):
                continue
            a["d"] = v["d"]
        elif tag == "rect":
            a = {
                "x": str(v.get("x", 0)),
                "y": str(v.get("y", 0)),
                "width": str(v.get("width", 0)),
                "height": str(v.get("height", 0)),
            }
            if v.get("rx"):
                a["rx"] = str(v["rx"])
            if v.get("ry"):
                a["ry"] = str(v["ry"])
        elif tag == "circle":
            a = {
                "cx": str(v.get("cx", 0)),
                "cy": str(v.get("cy", 0)),
                "r": str(v.get("r", 0)),
            }
        elif tag == "line":
            a = {
                "x1": str(v.get("x1", 0)),
                "y1": str(v.get("y1", 0)),
                "x2": str(v.get("x2", 0)),
                "y2": str(v.get("y2", 0)),
            }
        else:
            pts = v.get("points")
            if not pts:
                continue
            a = {"points": " ".join(f"{p.x:g} {p.y:g}" for p in pts)}
        items.append((tag, a))
    return items


# ---------- SVG 图元 → 统一的「线段/贝塞尔」描述 ----------

def rect_to_d(a: dict[str, str]) -> str:
    x = float(a.get("x", 0))
    y = float(a.get("y", 0))
    w = float(a["width"])
    h = float(a["height"])
    rx = a.get("rx")
    ry = a.get("ry")
    rx = float(rx) if rx else (float(ry) if ry else 0.0)
    ry = float(ry) if ry else (float(rx) if rx else 0.0)
    rx = min(rx, w / 2)
    ry = min(ry, h / 2)
    if rx <= 0 or ry <= 0:
        return f"M{x:g} {y:g}h{w:g}v{h:g}H{x:g}z"
    return (
        f"M{x + rx:g} {y:g}"
        f"h{w - 2 * rx:g}a{rx:g} {ry:g} 0 0 1 {rx:g} {ry:g}"
        f"v{h - 2 * ry:g}a{rx:g} {ry:g} 0 0 1 {-rx:g} {ry:g}"
        f"h{-(w - 2 * rx):g}a{rx:g} {ry:g} 0 0 1 {-rx:g} {-ry:g}"
        f"v{-(h - 2 * ry):g}a{rx:g} {ry:g} 0 0 1 {rx:g} {-ry:g}z"
    )


def circle_to_d(a: dict[str, str]) -> str:
    cx = float(a.get("cx", 0))
    cy = float(a.get("cy", 0))
    r = float(a["r"])
    return (
        f"M{cx - r:g} {cy:g}a{r:g} {r:g} 0 1 0 {2 * r:g} 0"
        f"a{r:g} {r:g} 0 1 0 {-2 * r:g} 0z"
    )


def line_to_d(a: dict[str, str]) -> str:
    return f"M{float(a.get('x1', 0)):g} {float(a.get('y1', 0)):g}L{float(a.get('x2', 0)):g} {float(a.get('y2', 0)):g}"


def points_to_d(a: dict[str, str], close: bool) -> str:
    nums = [float(v) for v in re.split(r"[\s,]+", a["points"].strip()) if v]
    pts = list(zip(nums[0::2], nums[1::2]))
    if not pts:
        return ""
    d = f"M{pts[0][0]:g} {pts[0][1]:g}"
    for x, y in pts[1:]:
        d += f"L{x:g} {y:g}"
    if close:
        d += "z"
    return d


def items_to_paths(items: list[tuple[str, dict[str, str]]]) -> list[str]:
    """图元 → SVG 路径数据（24×24 画布）。"""
    out = []
    for tag, a in items:
        if tag == "path":
            if a.get("d"):
                out.append(a["d"])
        elif tag == "rect":
            out.append(rect_to_d(a))
        elif tag == "circle":
            out.append(circle_to_d(a))
        elif tag == "line":
            out.append(line_to_d(a))
        elif tag == "polyline":
            out.append(points_to_d(a, False))
        elif tag == "polygon":
            out.append(points_to_d(a, True))
    return [d for d in out if d]


def _emit_path(p: SvgPath, scale: float = 1.0, dx: float = 0.0, dy: float = 0.0) -> str:
    """按平移后缩放的参数输出路径数据，避免缩放误伤弧线标志位。"""
    tx = lambda x: fmt((x + dx) * scale)
    ty = lambda y: fmt((y + dy) * scale)
    parts = []
    for seg in p:
        if isinstance(seg, Move):
            parts.append(f"M{tx(seg.end.x)} {ty(seg.end.y)}")
        elif isinstance(seg, Line):
            parts.append(f"L{tx(seg.end.x)} {ty(seg.end.y)}")
        elif isinstance(seg, Close):
            parts.append("Z")
        elif isinstance(seg, CubicBezier):
            parts.append(
                f"C{tx(seg.control1.x)} {ty(seg.control1.y)} "
                f"{tx(seg.control2.x)} {ty(seg.control2.y)} "
                f"{tx(seg.end.x)} {ty(seg.end.y)}"
            )
        elif isinstance(seg, QuadraticBezier):
            parts.append(
                f"Q{tx(seg.control.x)} {ty(seg.control.y)} {tx(seg.end.x)} {ty(seg.end.y)}"
            )
        elif isinstance(seg, Arc):
            # XAML 路径 A 指令格式：A rx ry rotation large-arc-flag sweep-flag x y
            parts.append(
                "A"
                + " ".join(
                    (
                        fmt(seg.rx * scale),
                        fmt(seg.ry * scale),
                        fmt(seg.get_rotation()),
                        "1" if abs(seg.sweep) > math.pi else "0",
                        "1" if seg.sweep > 0 else "0",
                        tx(seg.end.x),
                        ty(seg.end.y),
                    )
                )
            )
    return "".join(parts)


def normalize(d: str) -> str:
    """路径数据规范化：绝对坐标、紧凑分隔，供 XAML 直接消费。"""
    p = SvgPath(d)
    p.reify()
    return _emit_path(p)


def bbox_of(d: str) -> tuple[float, float, float, float]:
    p = SvgPath(d)
    p.reify()
    xs, ys = [], []
    for seg in p:
        for pt in seg:
            if pt is not None:
                xs.append(pt.x)
                ys.append(pt.y)
    if not xs:
        return (0, 0, 0, 0)
    return (min(xs), min(ys), max(xs), max(ys))


# ---------- 描边 → 填充轮廓（菜单图标用） ----------

def flatten(d: str, steps: int = 48) -> list[list[tuple[float, float]]]:
    """把路径按采样点展开成折线序列（每段一串点，闭合段首尾相接）。"""
    p = SvgPath(d)
    p.reify()
    polys: list[list[tuple[float, float]]] = []
    cur: list[tuple[float, float]] = []
    for seg in p:
        if isinstance(seg, Move):
            if len(cur) > 1:
                polys.append(cur)
            cur = [(seg.end.x, seg.end.y)]
            continue
        if isinstance(seg, Close):
            if len(cur) > 1:
                polys.append(cur)
            cur = []
            continue
        try:
            length = seg.length()
        except Exception:
            length = 10.0
        n = max(2, min(steps, int(length * 4) + 2))
        for i in range(1, n + 1):
            pt = seg.point(i / n)
            cur.append((pt.x, pt.y))
    if len(cur) > 1:
        polys.append(cur)
    return polys


def offset_polygon(points: list[tuple[float, float]], dist: float) -> list[list[tuple[float, float]]]:
    """折线两侧各偏移 dist（圆头用圆弧近似），返回闭合轮廓。"""
    out = []
    n = len(points)
    left: list[tuple[float, float]] = []
    right: list[tuple[float, float]] = []
    for i in range(n):
        x, y = points[i]
        if i == 0:
            dx, dy = points[1][0] - x, points[1][1] - y
        elif i == n - 1:
            dx, dy = x - points[i - 1][0], y - points[i - 1][1]
        else:
            dx, dy = points[i + 1][0] - points[i - 1][0], points[i + 1][1] - points[i - 1][1]
        norm = math.hypot(dx, dy) or 1.0
        nx, ny = -dy / norm, dx / norm
        left.append((x + nx * dist, y + ny * dist))
        right.append((x - nx * dist, y - ny * dist))
    out.append(left + right[::-1])
    return out


def stroke_to_fill(ds: list[str], half: float) -> str:
    """描边路径 → 填充轮廓路径（多条子路径合并）。"""
    from shapely.geometry import LineString
    from shapely.ops import unary_union

    geoms = []
    for d in ds:
        for poly in flatten(d):
            if len(poly) < 2:
                continue
            geoms.append(LineString(poly).buffer(half, cap_style=1, join_style=1, resolution=4))
    if not geoms:
        return ""
    merged = unary_union(geoms)
    parts = []

    def ring_to_d(ring) -> str:
        # 抽稀：顶点密到 0.02 单位以内没有视觉差别，去掉能省掉九成数据
        coords = simplify(list(ring.coords), 0.02)
        if len(coords) < 3:
            return ""
        d = f"M{fmt(coords[0][0])} {fmt(coords[0][1])}"
        for x, y in coords[1:]:
            d += f"L{fmt(x)} {fmt(y)}"
        return d + "Z"

    polys = []
    if merged.geom_type == "Polygon":
        polys = [merged]
    elif merged.geom_type in ("MultiPolygon", "GeometryCollection"):
        polys = [g for g in merged.geoms if g.geom_type == "Polygon"]
    for poly in polys:
        parts.append(ring_to_d(poly.exterior))
        for interior in poly.interiors:
            parts.append(ring_to_d(interior))
    return "".join(parts)


def simplify(coords: list[tuple[float, float]], tol: float) -> list[tuple[float, float]]:
    """Douglas-Peucker 抽稀（闭合环：首尾各保留）。"""
    pts = [(float(x), float(y)) for x, y in coords]
    if len(pts) <= 4:
        return pts
    keep = [False] * len(pts)
    keep[0] = keep[-1] = True

    def dp(a: int, b: int) -> None:
        if b <= a + 1:
            return
        ax, ay = pts[a]
        bx, by = pts[b]
        dx, dy = bx - ax, by - ay
        norm = math.hypot(dx, dy)
        best, best_i = 0.0, -1
        for i in range(a + 1, b):
            px, py = pts[i]
            if norm == 0:
                dist = math.hypot(px - ax, py - ay)
            else:
                dist = abs(dy * px - dx * py + bx * ay - by * ax) / norm
            if dist > best:
                best, best_i = dist, i
        if best > tol and best_i > 0:
            keep[best_i] = True
            dp(a, best_i)
            dp(best_i, b)

    dp(0, len(pts) - 1)
    return [p for p, k in zip(pts, keep) if k]


def center_in_canvas(d: str, size: float = 24.0) -> str:
    """将路径外接矩形平移到指定画布中心（用于本身不居中的实心品牌标）。"""
    p = SvgPath(d)
    p.reify()
    xmin, ymin, xmax, ymax = p.bbox()
    dx = size / 2.0 - (xmin + xmax) / 2.0
    dy = size / 2.0 - (ymin + ymax) / 2.0
    if abs(dx) < 1e-3 and abs(dy) < 1e-3:
        return d
    return _emit_path(p, dx=dx, dy=dy)


def scale_d(d: str, k: float) -> str:
    """按比例缩放路径坐标（实心图标含弧线指令，避免直接正则改写标志位）。"""
    p = SvgPath(d)
    p.reify()
    return _emit_path(p, scale=k)


def fmt(v: float) -> str:
    s = f"{v:.3f}".rstrip("0").rstrip(".")
    return s if s not in ("-0", "") else "0"


# ---------- 主流程 ----------

def collect_sources() -> tuple[dict[str, list[tuple[str, dict[str, str]]]], set[str]]:
    src: dict[str, list[tuple[str, dict[str, str]]]] = {}
    filled: set[str] = set()
    for name in ("index.html", "session.html"):
        p = MAC_UI / name
        if p.exists():
            for sid, items in parse_symbols(p.read_text(encoding="utf-8")).items():
                key = sid[2:] if sid.startswith("i-") else sid
                src.setdefault(key, items)
    js_dir = MAC_UI / "assets" / "js"
    for fn in ("overlay.js", "transfer-render.js", "portmap.js"):
        p = js_dir / fn
        if p.exists():
            for key, items in parse_js_icons(p.read_text(encoding="utf-8")).items():
                if len(key) > 1:
                    src.setdefault(key, items)
    if EXTRA.exists():
        extra = json.loads(EXTRA.read_text(encoding="utf-8"))
        for key, spec in extra.items():
            if key.startswith("_") or key in src:
                continue
            if "file" in spec:
                p = HERE / spec["file"]
                if p.exists():
                    src[key] = parse_svg_file(p)
            elif "shapes" in spec:
                src[key] = [(s[0], s[1]) for s in spec["shapes"]]
            if spec.get("filled"):
                filled.add(key)
    # macOS 侧三个系统品牌标本身就是 fill="currentColor" 的实心路径
    for key in ("os-macos", "os-windows", "os-android"):
        if key in src:
            filled.add(key)
    return src, filled


def main() -> int:
    src, filled = collect_sources()
    if not src:
        print("没有找到任何图标源", file=sys.stderr)
        return 1

    print(f"图标源 {len(src)} 个（实心 {len(filled)} 个）")

    # 1) 几何表：24 画布的填充轮廓。PathIcon 只填充不描边，描边在这里展开一次，
    #    之后所有尺寸都靠 Viewbox 缩放同一份数据。
    rust_lines = []
    outlines: dict[str, str] = {}
    for key in sorted(src):
        ds = [normalize(d) for d in items_to_paths(src[key])]
        ds = [d for d in ds if d]
        if not ds:
            continue
        outline = " ".join(ds) if key in filled else stroke_to_fill(ds, STROKE / 2)
        if key == "os-macos" and outline:
            outline = center_in_canvas(outline)
        if not outline:
            print(f"  跳过 {key}：描边展开为空", file=sys.stderr)
            continue
        outlines[key] = outline
        rust_lines.append(f'    ("{key}", "{outline}"),')
    OUT_RS.write_text(
        "//! 图标几何表（24×24 画布的填充轮廓，由 scripts/make-icons.py 从 macOS 端图标源生成）。\n"
        "//!\n"
        "//! 描边已展开成填充轮廓：PathIcon 只填充不描边，缩放交给外层的 Viewbox。\n"
        "//! 界面静态图标与运行时切换共用这一份数据，改图标只改脚本的输入。\n\n"
        "/// 图标名 → 24×24 画布的路径数据（空格分隔的多段子路径）。\n"
        "pub const ICONS: &[(&str, &str)] = &[\n"
        + "\n".join(rust_lines)
        + "\n];\n\n"
        "/// 取一个图标的几何；名字不在表里返回 `None`。\n"
        "pub fn geometry(name: &str) -> Option<&'static str> {\n"
        "    ICONS\n"
        "        .iter()\n"
        "        .find(|(key, _)| *key == name)\n"
        "        .map(|(_, data)| *data)\n"
        "}\n\n"
        "/// 全部图标名（测试用：核对界面引用的图标都在表里）。\n"
        "#[cfg(test)]\n"
        "pub fn names() -> impl Iterator<Item = &'static str> {\n"
        "    ICONS.iter().map(|(key, _)| *key)\n"
        "}\n",
        encoding="utf-8",
    )
    print(f"写出 {OUT_RS.relative_to(ROOT)}（{len(rust_lines)} 条）")

    # 2) 图标字典：每张图标只存一份 24 画布轮廓。
    #    普通图标：Viewbox 包 PathIcon，缩放交给 Viewbox，前景继承所在控件。
    #    菜单图标：只能放 PathIcon 且不缩放，单独存一档 16px 的。
    xaml_lines = [f'  <x:String x:Key="Geo.{key}">{outlines[key]}</x:String>' for key in sorted(outlines)]
    for key in sorted(outlines):
        scaled = scale_d(outlines[key], MENU_PX / 24.0)
        xaml_lines.append(
            f'  <Style x:Key="IcMenu.{key}" TargetType="PathIcon">'
            f'<Setter Property="Data" Value="{scaled}"/>'
            f'<Setter Property="Width" Value="{MENU_PX}"/>'
            f'<Setter Property="Height" Value="{MENU_PX}"/>'
            f"</Style>"
        )
    OUT_XAML.write_text(
        '<ResourceDictionary\n'
        '    xmlns="http://schemas.microsoft.com/winfx/2006/xaml/presentation"\n'
        '    xmlns:x="http://schemas.microsoft.com/winfx/2006/xaml">\n'
        "  <!-- 由 scripts/make-icons.py 生成，不要手改。\n"
        "       Geo.*    24 画布填充轮廓，Viewbox 负责缩放；\n"
        "       IcMenu.* 菜单图标（只能放 PathIcon），预缩放到 16px。 -->\n"
        + "\n".join(xaml_lines)
        + "\n</ResourceDictionary>\n",
        encoding="utf-8",
    )
    print(f"写出 {OUT_XAML.relative_to(ROOT)}（{len(xaml_lines)} 条）")
    return 0


if __name__ == "__main__":
    sys.exit(main())
