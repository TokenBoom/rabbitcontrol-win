//! 界面走查用的调试入口。只在调试构建里生效，正式构建里全部是空实现。
//!
//! - `RC_UI_FAKE_DPI`（如 `96` / `144` / `192`）：按指定的缩放比例判断「工作区装不装得下」；
//! - `RC_UI_FAKE_WORK_AREA`（如 `1366x728`，物理像素）：把工作区当成指定大小。
//!
//! 两个一起用，就能在一台机器上验证任意「分辨率 × 缩放」组合下的布局：小屏适配系数
//! 是按「工作区 ÷ 缩放」算出来的，和真机上完全一样；画面本身仍按本机的真实缩放渲染。
//!
//! - `RC_UI_PREVIEW_STATE`（文件路径）：界面每隔一小会儿读一次这个文件，每行一条命令。
//!   这套界面框架不受理投递的鼠标消息，走查时又不能动真实的指针，所以悬停、按下这些
//!   状态只能让控件直接进入对应的视觉状态——看到的就是真实悬停时的样子（同一个状态、
//!   同一份模板），只是触发方式不同。命令：
//!
//!   ```text
//!   state  <元素名> <视觉状态>   进入指定状态并定格（PointerOver / Pressed / Disabled …）
//!   state! <元素名> <视觉状态>   同上，但带转场动画（用来核对从一个状态回到另一个状态的过程）
//!   row    <序号> hover|normal   设备列表里第几行的悬停 / 平时
//!   hover  in|out                假装指针进了 / 离开了会话舞台（舞台上的系统光标据此接管）
//!   cursor default|hidden|shape  会话舞台的系统光标按指定策略设：系统默认 / 藏起来 / 演示用的远端形状
//!   reset                       以上全部恢复
//!   ```
//!
//! 以 `#` 开头的行是注释。

use std::path::PathBuf;
use std::sync::OnceLock;

struct Hooks {
    fake_dpi: Option<u32>,
    fake_work_area: Option<(i32, i32, i32, i32)>,
    preview_file: Option<PathBuf>,
}

static HOOKS: OnceLock<Hooks> = OnceLock::new();

fn hooks() -> &'static Hooks {
    HOOKS.get_or_init(|| {
        let fake_dpi = std::env::var("RC_UI_FAKE_DPI")
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
            .filter(|dpi| (48..=768).contains(dpi));
        // 只接受 "左,上,右,下" 或 "宽x高" 两种写法
        let fake_work_area = std::env::var("RC_UI_FAKE_WORK_AREA").ok().and_then(|text| {
            let text = text.trim();
            let rect = if let Some((w, h)) = text.split_once(['x', 'X', '*']) {
                Some((0, 0, w.trim().parse().ok()?, h.trim().parse().ok()?))
            } else {
                let parts: Vec<i32> = text
                    .split(',')
                    .map(|part| part.trim().parse::<i32>())
                    .collect::<Result<_, _>>()
                    .ok()?;
                match parts.as_slice() {
                    [left, top, right, bottom] => Some((*left, *top, *right, *bottom)),
                    _ => None,
                }
            };
            rect.filter(|(left, top, right, bottom)| right > left && bottom > top)
        });
        let preview_file = std::env::var_os("RC_UI_PREVIEW_STATE")
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty());
        Hooks {
            fake_dpi,
            fake_work_area,
            preview_file,
        }
    })
}

/// 走查时假定的缩放比例（96 = 100%，192 = 200%）；没设置就是真实值。
pub fn fake_dpi() -> Option<u32> {
    if cfg!(debug_assertions) {
        hooks().fake_dpi
    } else {
        None
    }
}

/// 走查时假定的显示器工作区（物理像素，`左, 上, 右, 下`）；没设置就是真实值。
pub fn fake_work_area() -> Option<(i32, i32, i32, i32)> {
    if cfg!(debug_assertions) {
        hooks().fake_work_area
    } else {
        None
    }
}

/// 视觉状态预览命令文件；没设置就不做预览。
pub fn preview_file() -> Option<&'static PathBuf> {
    if cfg!(debug_assertions) {
        hooks().preview_file.as_ref()
    } else {
        None
    }
}
