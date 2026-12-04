#!/usr/bin/env python3
"""把界面里的 Segoe MDL2 字形图标换成 macOS 端的 Lucide 线性图标（一次性迁移脚本）。

全部换成 `PathIcon` 样式（`Ic{尺寸}.{名字}`）。`PathIcon` 只填充、不缩放，描边轮廓与预缩放
由 scripts/make-icons.py 生成；前景走 `Foreground`，会继承所在控件。

字形标签上的名字、前景、对齐、边距、可见性和 Grid 附加属性原样保留，否则布局和运行时查找会丢。

用法：python scripts/migrate-icons.py [--dry]
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# 与 make-icons.py 的 SIZES 一致：每档尺寸一个 PathIcon 样式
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
ASSETS = ROOT / "crates" / "rc-ui" / "src" / "ui" / "assets"
WIDGETS = ROOT / "crates" / "rc-ui" / "src" / "ui" / "widgets.rs"

# (码点, 元素名) → 图标名。元素名为 None 表示按码点默认语义。
# 同一个码点在不同位置语义不同（E7F4 既是「显示器」也是「我的设备」组头），所以键里带元素名。
MAP: dict[tuple[str, str | None], str] = {
    # —— 标题栏 ——
    ("E712", "P1TitleMore"): "ellipsis",
    ("E74A", None): "arrow-up-circle",
    ("E8C8", None): "copy",
    ("EA8F", None): "bell",
    ("E77B", None): "circle-user",
    ("E700", None): "menu",
    # —— 标题栏菜单 ——
    ("E72E", "MenuSecurityLock"): "lock",
    ("E713", "MenuSettings"): "settings",
    ("E895", "MenuCheckUpdate"): "rotate-cw",
    ("E8BD", "MenuFeedback"): "message-square",
    ("E946", "MenuAbout"): "info",
    ("E7E8", "MenuQuitApp"): "power",
    # —— 侧栏 ——
    ("E7F4", "SidebarDevicesToggle"): "monitor-smartphone",
    ("E716", "SidebarAssistToggle"): "users",
    ("E80A", "NavDevicesIcon"): "layout-grid",
    ("E720", "NavAssistIcon"): "handshake",
    ("E735", "NavFavoritesIcon"): "bookmark",
    # —— 横幅 ——
    ("E72E", "LockBanner"): "lock",
    ("E72C", "UpdateRestartBanner"): "refresh-cw",
    ("E711", "UpdateRestartDismissBtn"): "x",
    # —— P1 ——
    ("E7F4", "P1PreviewIcon"): "laptop",
    ("E72A", None): "arrow-right",
    ("E8B7", None): "folder-symlink",
    ("E890", None): "eye",
    ("E756", None): "square-terminal",
    ("E968", None): "unplug",
    ("E712", None): "ellipsis",
    # —— P3 ——
    ("E721", None): "search",
    ("E72C", "RefreshDevices"): "refresh-cw",
    ("E7F4", "DevicesEmpty"): "monitor-smartphone",
    # —— 协助页 ——
    ("E72C", "AssistRefreshIdBtn"): "refresh-cw",
    ("E890", "AssistCodeEyeIcon"): "eye",
    ("E72C", "AssistRotateCode"): "refresh-cw",
    ("E713", "AssistVerifySettings"): "settings",
    ("E735", "FavoritesEmpty"): "bookmark",
    # —— 弹窗 ——
    ("E711", "ModalClose"): "x",
    ("E74A", "UpdateFound"): "arrow-up-circle",
    ("E72E", "ModalLockUnlock"): "lock",
    ("E7F4", "ModalDeviceInfo"): "monitor",
    ("E774", None): "server",
    # —— 会话窗口 ——
    ("E83D", None): "shield",
    ("E710", None): "plus",
    ("E90F", None): "box",
    ("E767", "SessionMuteGlyph"): "volume-2",
    ("F0E2", None): "layout-dashboard",
    ("E740", None): "maximize",
    ("E72C", "SessionReconnect"): "refresh-cw",
    ("E7E8", "SessionDisconnect"): "log-out",
    ("E756", "ToolTabTerminal"): "terminal",
    ("E8AB", "ToolTabFiles"): "folder",
    ("E8AC", "ToolTabPortmap"): "network",
    ("E711", "TerminalClose"): "x",
    ("E710", "TerminalNew"): "plus",
    ("E898", None): "arrow-up",
    ("E896", None): "arrow-down",
    ("E756", "TerminalEmpty"): "terminal",
    ("E72E", "TerminalLock"): "lock",
    ("E90F", "SessionToolsOnlyCard"): "box",
    ("E7BA", None): "triangle-alert",
    ("E8BB", "PrivacyModalClose"): "x",
    ("E8BB", "ShortcutsModalClose"): "x",
    ("E7E8", "SessionCloseCard"): "log-out",
    # —— 行模板（widgets.rs）——
    ("E7F4", "RowOsIcon"): "laptop",
    ("E946", "RowInfoBtn"): "info",
    ("E76C", None): "chevron-right",
    ("E712", "RowMore"): "ellipsis",
    ("E8B7", "RowFilesItem"): "folder-symlink",
    ("E756", "RowTerminalItem"): "square-terminal",
    ("E968", "RowPortmapItem"): "unplug",
    ("E946", "RowInfoItem"): "info",
    ("E735", "RowFavItem"): "bookmark",
    ("E70F", "RowRenameItem"): "pencil",
    ("E706", "RowWolItem"): "power",
    ("E7E8", "RowDisconnectItem"): "unlink",
    ("E77A", "RowUnbindItem"): "unlink",
    ("E7F4", "RecentRow"): "laptop",
    ("E7F4", None): "monitor",
    ("E74D", "RowDelete"): "trash-2",
    ("E711", "RowCancel"): "x",
    ("E8AC", "RowIcon"): "network",
    ("E7F4", "RowCtrlBadge"): "monitor",
    ("E7F4", "CardOsIcon"): "laptop",
    ("E7F4", "P1ControllerRow"): "laptop",
    ("E7F4", "TabIcon"): "monitor",
    ("E711", "TabCloseBtn"): "x",
    ("E73E", "PresetCheck"): "check",
}

# 这些元素的几何由 Rust 运行时换：模板里保留名字，图标给初始值
DYNAMIC = {
    "SidebarDevicesChevron",
    "SidebarAssistChevron",
    "P3DesktopChevron",
    "P3MobileChevron",
    "P1BannerChevron",
    "BannerExpandChevron",
    "P1PreviewIcon",
    "AssistCodeEyeIcon",
    "SessionMuteGlyph",
    "SessionMaximizeGlyph",
    "RowOsIcon",
    "CardOsIcon",
    "RowIcon",
    "RowToggleIcon",
    "TabIcon",
}

# 动态图标的初始图标
DYNAMIC_INITIAL = {
    "SidebarDevicesChevron": "chevron-down",
    "SidebarAssistChevron": "chevron-down",
    "P3DesktopChevron": "chevron-down",
    "P3MobileChevron": "chevron-down",
    "P1BannerChevron": "chevron-down",
    "BannerExpandChevron": "chevron-down",
    "P1PreviewIcon": "laptop",
    "AssistCodeEyeIcon": "eye",
    "SessionMuteGlyph": "volume-2",
    "SessionMaximizeGlyph": "maximize",
    "RowOsIcon": "laptop",
    "CardOsIcon": "laptop",
    "RowIcon": "file",
    "RowToggleIcon": "pause",
    "TabIcon": "monitor",
}

# 走 PathIcon 的小图标：标题栏按钮与输入框内按钮（继承控件 Foreground，10px）
CAPTION_ICON = {
    ("E921", None): "minimize",
    ("E8BB", None): "x",
    ("E922", "SessionMaximizeGlyph"): "maximize",
    ("E711", None): "x",
    ("E7B3", None): "eye",
}

# 菜单图标（MenuFlyoutItem.Icon）一律走 PathIcon 样式
MENU_CODES = {
    "E72E", "E713", "E895", "E8BD", "E946", "E7E8",
    "E8B7", "E756", "E968", "E735", "E70F", "E706", "E77A",
}


# 字形标签上这些属性决定布局和着色，换图标时必须留下。字体相关的不留。
KEEP_ATTRS = (
    "x:Name",
    "Grid.Column",
    "Grid.Row",
    "Grid.ColumnSpan",
    "Grid.RowSpan",
    "Foreground",
    "HorizontalAlignment",
    "VerticalAlignment",
    "Margin",
    "Visibility",
    "Opacity",
)


def kept_attrs(tag: str) -> str:
    parts = []
    for attr in KEEP_ATTRS:
        found = re.search(rf'{re.escape(attr)}="[^"]*"', tag)
        if found:
            parts.append(found.group(0))
    return (" " + " ".join(parts)) if parts else ""


def stroke_icon(name: str, size: float, extra: str = "") -> str:
    """PathIcon 样式（按尺寸选档）。extra 是从原标签留下的布局属性。"""
    return f'<PathIcon{extra} Style="{{StaticResource {style_key(size)}.{name}}}"/>'


def style_key(size: float) -> str:
    """尺寸 → 样式档位（icons.xaml 里每档一个样式）。半像素向上取整。"""
    px = int(size + 0.5)
    for key, value in SIZES.items():
        if value == px:
            return key
    raise ValueError(f"没有 {px}px 的图标档位，请在 make-icons.py 的 SIZES 里补一档")


def outer_name(text: str, at: int) -> str | None:
    """向上找最近的外层控件名：FontIcon 自身没有 x:Name 时，语义挂在它所在的控件上。"""
    window = text[max(0, at - 600) : at]
    names = re.findall(r'x:Name="([^"]+)"', window)
    return names[-1] if names else None


def enclosing_tag_name(text: str, at: int) -> str | None:
    """所在 Button / ToggleButton 的 x:Name（找最近一个还没闭合的开标签）。"""
    window = text[max(0, at - 900) : at]
    opens = list(re.finditer(r"<(Button|ToggleButton)\b([^>]*)>", window))
    for m in reversed(opens):
        tag = m.group(0)
        if tag.endswith("/>"):
            continue
        name_m = re.search(r'x:Name="([^"]+)"', m.group(2))
        if name_m:
            return name_m.group(1)
    return None


def main() -> int:
    dry = "--dry" in sys.argv
    unmapped: list[str] = []
    for path in [ASSETS / "view.xaml", ASSETS / "session_window.xaml", WIDGETS]:
        text = path.read_text(encoding="utf-8")
        original = text

        # 菜单项图标：整段 <MenuFlyoutItem.Icon><FontIcon .../></MenuFlyoutItem.Icon>
        def menu_repl(m: re.Match[str]) -> str:
            tag = m.group(0)
            code_m = re.search(r'Glyph="&#x([0-9A-Fa-f]+);"', tag)
            name_m = re.search(r'x:Name="([^"]+)"', tag)
            item_name = re.findall(r'x:Name="([^"]+)"', text[: m.start()])[-1:]
            elem = name_m.group(1) if name_m else (item_name[0] if item_name else None)
            code = code_m.group(1).upper() if code_m else ""
            icon = MAP.get((code, elem)) or MAP.get((code, None))
            if not icon:
                unmapped.append(f"菜单 {code} name={elem} @ {path.name}")
                return tag
            return stroke_icon(icon, 16, kept_attrs(tag))

        text = re.sub(
            r"<MenuFlyoutItem\.Icon>\s*<FontIcon\b[^>]*?/>\s*</MenuFlyoutItem\.Icon>",
            lambda m: f"<MenuFlyoutItem.Icon>{menu_repl(m)}</MenuFlyoutItem.Icon>",
            text,
            flags=re.S,
        )

        # 其余 FontIcon。名字和布局属性留在新标签上；不把外层控件的名字抄进来。
        def repl(m: re.Match[str]) -> str:
            tag = m.group(0)
            extra = kept_attrs(tag)
            name_m = re.search(r'x:Name="([^"]+)"', tag)
            own_name = name_m.group(1) if name_m else None
            size_m = re.search(r'FontSize="([\d.]+)"', tag)
            size = float(size_m.group(1)) if size_m else 14.0
            if own_name and own_name in DYNAMIC:
                return stroke_icon(DYNAMIC_INITIAL.get(own_name, "monitor"), size, extra)
            code_m = re.search(r'Glyph="&#x([0-9A-Fa-f]+);"', tag)
            if not code_m:
                unmapped.append(f"无码点 name={own_name} @ {path.name}")
                return tag
            code = code_m.group(1).upper()
            elem = own_name or outer_name(text, m.start())
            icon = MAP.get((code, elem)) or MAP.get((code, None))
            if not icon:
                unmapped.append(f"{code} name={elem} @ {path.name}")
                return tag
            return stroke_icon(icon, size, extra)

        text = re.sub(r"<FontIcon\b[^>]*?/>", repl, text, flags=re.S)

        # Button Content="&#xE921;" 这类标题栏 / 输入框小按钮
        def content_repl(m: re.Match[str]) -> str:
            tag = m.group(0)
            code_m = re.search(r'Content="&#x([0-9A-Fa-f]+);"', tag)
            if not code_m:
                return tag
            code = code_m.group(1).upper()
            name_m = re.search(r'x:Name="([^"]+)"', tag)
            elem = name_m.group(1) if name_m else None
            if elem and elem in DYNAMIC:
                icon = DYNAMIC_INITIAL.get(elem, "maximize")
            else:
                icon = CAPTION_ICON.get((code, elem)) or CAPTION_ICON.get((code, None))
            if not icon:
                unmapped.append(f"按钮 {code} name={elem} @ {path.name}")
                return tag
            # Content 属性值里不能写裸标签，改成子元素
            body = re.sub(r'\s*Content="&#x[0-9A-Fa-f]+;"', "", tag)
            child = stroke_icon(icon, 10)
            if body.endswith("/>"):
                return body[:-2].rstrip() + f">{child}</Button>"
            return body[:-1] + f">{child}</Button>"

        text = re.sub(r"<Button\b[^>]*?Content=\"&#x[0-9A-Fa-f]+;\"[^>]*?/?>", content_repl, text)

        if text != original:
            if not dry:
                path.write_text(text, encoding="utf-8")
            print(f"{'（试跑）' if dry else '已改'} {path.relative_to(ROOT)}")
    for line in unmapped:
        print("  未映射：", line)
    print(f"未映射 {len(unmapped)} 处")
    return 0


if __name__ == "__main__":
    sys.exit(main())
