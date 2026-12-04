//! 调试构建专用的视觉状态预览（命令格式与环境变量见 `crate::ui::debug_hooks`）。
//!
//! 这套界面框架不受理投递的鼠标消息，走查时又不能动真实的指针，所以悬停、按下这些状态
//! 只能让控件直接进入对应的视觉状态——看到的就是真实悬停时的样子（同一个状态、同一份模板），
//! 只是触发方式不同。只在调试构建里编译进去。

use windows::UI::Xaml::{
    Controls::Primitives::ToggleButton,
    Controls::{Control, StackPanel},
    FrameworkElement,
};

use windows::core::Interface;

use super::App;

impl App {
    /// 每个 tick 看一眼命令文件（只是查一下修改时间），变了就按新内容重放一遍。
    /// 登录页上也要能用，所以不看 `App::tick`（没登录时它不走）。
    pub(crate) fn pump_preview(&mut self) {
        let Some(path) = crate::ui::debug_hooks::preview_file() else {
            return;
        };
        let Ok(metadata) = std::fs::metadata(path) else {
            return;
        };
        let stamp = metadata.modified().ok();
        if stamp == self.preview_stamp {
            return;
        }
        self.preview_stamp = stamp;
        self.reset_preview();
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        // PowerShell 5.1 写的 UTF-8 文件带 BOM：不剥掉的话第一个命令名前面多一个看不见的字符
        for line in text.trim_start_matches('\u{feff}').lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Err(err) = self.run_preview(line) {
                tracing::debug!("[preview] {line} 失败：{err}");
            }
        }
    }

    fn run_preview(&mut self, line: &str) -> windows::core::Result<()> {
        let mut words = line.split_whitespace();
        let command = words.next().unwrap_or("");
        match command {
            "state" | "state!" => {
                let (Some(id), Some(state)) = (words.next(), words.next()) else {
                    return Ok(());
                };
                let control: Control = self.find(id)?;
                // 记下它原来的样子，reset 的时候照着恢复
                let checked = control.cast::<ToggleButton>().ok().and_then(|toggle| {
                    toggle
                        .IsChecked()
                        .ok()
                        .and_then(|checked| checked.Value().ok())
                });
                if !Self::preview_state(&control, state, command == "state!") {
                    tracing::debug!("[preview] {id} 没有名为 {state} 的视觉状态");
                }
                self.preview_states
                    .push((id.to_string(), control.IsEnabled()?, checked));
            }
            "row" => {
                let index: usize = words.next().and_then(|w| w.parse().ok()).unwrap_or(0);
                let hovered = words.next() != Some("normal");
                let row = self.preview_row(index)?;
                crate::ui::widgets::set_row_hover(&row, hovered)?;
                self.preview_rows.push(index);
            }
            "reset" => self.reset_preview(),
            // 舞台上的系统光标：假装指针进了 / 出了舞台（`hover in` / `hover out`），按指定策略
            // 设（`cursor default` / `cursor hidden` / `cursor shape`）。走查会话窗口接管光标
            // 用：系统不给投递的指针消息发光标消息，只能这样对着窗口过程验
            "hover" => crate::ui::cursor::set_hovering(words.next() != Some("out")),
            "cursor" => match words.next() {
                Some("hidden") => {
                    crate::ui::cursor::set_policy(crate::biz::session::CursorPolicy::Hidden)
                }
                Some("shape") => {
                    let cursor = Self::demo_cursor();
                    crate::ui::cursor::remember_shape(&cursor);
                    crate::ui::cursor::set_policy(crate::biz::session::CursorPolicy::RemoteShape {
                        shape_id: cursor.shape_id,
                        scale_pct: cursor.scale_pct,
                    });
                }
                _ => crate::ui::cursor::set_policy(crate::biz::session::CursorPolicy::Default),
            },
            // 按名字播一段动效（走查用：核对动效播出来是什么样）
            "sb" => {
                if let Some(name) = words.next() {
                    self.play_named(name);
                }
            }
            _ => tracing::debug!("[preview] 不认识的命令：{line}"),
        }
        Ok(())
    }

    fn preview_row(&self, index: usize) -> windows::core::Result<FrameworkElement> {
        let mut cursor = index;
        for panel_name in ["P3DesktopList", "P3MobileList"] {
            if let Some(host) = self.find_opt::<StackPanel>(panel_name) {
                let children = super::panel_children(&host)?;
                let len = children.Size()? as usize;
                if cursor < len {
                    return children.GetAt(cursor as u32)?.cast();
                }
                cursor -= len;
            }
        }
        let host: StackPanel = self.find("DeviceListHost")?;
        let children = super::panel_children(&host)?;
        children.GetAt(index as u32)?.cast()
    }

    /// 演示用的远端光标形状：16×16 的洋红十字，中间一个透明点。只为看清「换成了远端的形状」。
    fn demo_cursor() -> crate::biz::session::RemoteCursor {
        const SIZE: u32 = 16;
        let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
        for y in 0..SIZE {
            for x in 0..SIZE {
                let on_cross = (4..12).contains(&x) || (4..12).contains(&y);
                let transparent = (7..9).contains(&x) && (7..9).contains(&y);
                rgba.extend_from_slice(if transparent {
                    &[0, 0, 0, 0]
                } else if on_cross {
                    &[255, 0, 255, 255]
                } else {
                    &[0, 0, 0, 0]
                });
            }
        }
        let image = crate::biz::session::RemoteCursor {
            visible: true,
            has_custom_shape: true,
            shape_id: 0,
            width: SIZE,
            height: SIZE,
            hotspot_x: 0,
            hotspot_y: 0,
            scale_pct: 0,
            rgba_b64: Some(rc_client_core::display_ctrl::base64_encode(&rgba)),
        };
        // 标识按像素算，和被控端报的口径一致
        crate::biz::session::RemoteCursor {
            shape_id: image.image().map_or(0, |image| image.shape_id()),
            ..image
        }
    }

    /// 把预览改过的控件和列表行恢复成真实状态。
    fn reset_preview(&mut self) {
        for (id, enabled, checked) in std::mem::take(&mut self.preview_states) {
            let Some(control) = self.find_opt::<Control>(&id) else {
                continue;
            };
            let state = match (!enabled, checked) {
                (true, _) => "Disabled",
                (false, Some(true)) => "Checked",
                _ => "Normal",
            };
            Self::preview_state(&control, state, false);
        }
        let rows: Vec<usize> = std::mem::take(&mut self.preview_rows);
        for index in rows {
            if let Ok(row) = self.preview_row(index) {
                let _ = crate::ui::widgets::set_row_hover(&row, false);
            }
        }
    }
}
