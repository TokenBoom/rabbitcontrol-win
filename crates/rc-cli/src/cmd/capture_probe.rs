//! `capture-probe` 子命令：单独验证 DXGI 桌面复制能不能产出画面帧（不经过会话管线）。
//!
//! 会话里「没有画面」时用它区分两种情况：采集本身就不出帧（这里帧数为 0），还是采集正常、
//! 问题出在管线 / 编码 / 传输。
//!
//! 顺带把每一帧的变化区域（桌面复制的元数据）打出来：未知 / 全屏、已知、明确零变化各多少帧。
//! 这是被动观测——它只读屏幕自己发生的变化，不发任何输入；探测期间请像平时一样用电脑。

use std::time::{Duration, Instant};

use rc_capture::CaptureBackend;
use rc_capture_win::{new_backend, DxgiConfig};

/// 运行采集探测。`settle_s`：创建 duplication 之后、开始取帧之前先静置的秒数
/// （用来验证「首帧是不是只在创建后立刻去取才拿得到」）。`display`：显示器 ID
/// （0 = 主显示器），多显示器切屏后采的就是这个 ID 对应的输出。`cursor`：把系统指针画进
/// 画面（控制端选「使用被控端鼠标」时的样子），桌面不动、只动鼠标也该出帧。
pub fn run(duration_s: u64, settle_s: u64, display: u32, cursor: bool) -> Result<(), String> {
    let mut backend = new_backend(DxgiConfig {
        display,
        fps: 60,
        resolution: None,
        origin_us: None,
        shows_cursor: cursor,
    })
    .map_err(|err| format!("DXGI 采集初始化失败：{err}"))?;
    let which = if display == 0 {
        "主显示器".to_string()
    } else {
        format!("显示器 {display}")
    };
    println!(
        "== DXGI 采集探测 ==\n{which} · 时长 {duration_s} s（期间请让屏幕内容有变化）{}",
        if cursor { " · 指针画进画面" } else { "" }
    );
    if cursor {
        println!("桌面不动、只动鼠标：移动的时候该一直出「小范围变化」的帧，停下就不出了");
    }
    if settle_s > 0 {
        println!("duplication 已创建，静置 {settle_s} s 后再开始取帧 …");
        std::thread::sleep(Duration::from_secs(settle_s));
    }
    let deadline = Instant::now() + Duration::from_secs(duration_s);
    let (mut frames, mut idle, mut first_frame_ms) = (0u32, 0u32, 0u32);
    // 变化区域的统计：未知 / 全屏、已知（记最大的一帧占画面的比例）、明确零变化
    let (mut unknown, mut known, mut zero) = (0u32, 0u32, 0u32);
    let mut largest_ratio: f64 = 0.0;
    // 已知里只动了不到 0.5% 画面的：多半是只有指针动了
    let mut tiny = 0u32;
    let (width, height) = {
        let resolution = backend.display_info().resolution;
        (u64::from(resolution.width), u64::from(resolution.height))
    };
    let started = Instant::now();
    while Instant::now() < deadline {
        match backend.next_frame(Duration::from_millis(100)) {
            Ok(Some(frame)) => {
                if frames == 0 {
                    first_frame_ms = started.elapsed().as_millis() as u32;
                }
                frames += 1;
                let rects = backend.last_dirty_rects();
                match frame.dirty {
                    None => unknown += 1,
                    Some(rect) if rect.is_empty() => zero += 1,
                    Some(rect) => {
                        known += 1;
                        let ratio = rect.area() as f64 / (width * height).max(1) as f64;
                        largest_ratio = largest_ratio.max(ratio);
                        if ratio < 0.005 {
                            tiny += 1;
                        }
                    }
                }
                if frames <= 12 {
                    let note = match frame.dirty {
                        None => "未知 / 全屏".to_string(),
                        Some(rect) if rect.is_empty() => "明确零变化".to_string(),
                        Some(rect) => format!(
                            "外接 {:>4}×{:<4} 在 ({:>4},{:>4})，占画面 {:>5.2}%",
                            rect.width,
                            rect.height,
                            rect.x,
                            rect.y,
                            rect.area() as f64 / (width * height).max(1) as f64 * 100.0
                        ),
                    };
                    println!(
                        "  帧 {:>3}：{note}，逐个矩形 {} 个",
                        frame.seq.0,
                        rects.len()
                    );
                }
            }
            Ok(None) => idle += 1,
            Err(err) => return Err(format!("采集出错：{err}")),
        }
        if backend.poll_invalidation().is_some() {
            return Err("采集中途失效（锁屏 / 分辨率变化 / 桌面切换）".to_string());
        }
    }
    println!("帧数：{frames}（空转 {idle} 次，首帧在 {first_frame_ms} ms）");
    println!(
        "变化区域：未知 / 全屏 {unknown} 帧，已知 {known} 帧（最大的占画面 {:.2}%），明确零变化 {zero} 帧{}",
        largest_ratio * 100.0,
        if cursor {
            format!("；其中小范围变化（多半是只有指针动了）{tiny} 帧")
        } else {
            String::new()
        }
    );
    if frames == 0 {
        return Err("探测期间没有采到任何画面更新".to_string());
    }
    Ok(())
}
