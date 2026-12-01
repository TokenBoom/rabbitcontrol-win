//! 桌面复制的变化区域：这一帧相对上一帧，桌面上哪些地方变了。
//!
//! core 的 [`CaptureBackend`] 有两个口子承接它：
//! - [`CapturedFrame::dirty`]：给编码器看「画面变了多少」；
//! - [`CaptureBackend::last_dirty_rects`]：被控端按块静止补帧看，只重发真正变过的块
//!   （空列表在 core 里的意思是「全帧都变了」）。
//!
//! # 三种语义（与 macOS 端 `sck.rs` 的 `dirty_ratio` 一致，core v0.2.12 的采集端契约）
//!
//! | 情形 | `dirty` | `last_dirty_rects` |
//! |---|---|---|
//! | 不知道变了哪儿，或几乎整屏都变 | `None` | 空（全帧） |
//! | 知道，变了这些地方 | `Some(外接矩形)` | 逐个矩形 |
//! | 知道，但一点没变（零面积） | `Some(Rect(0, 0, 0, 0))` | 空（保守按全帧） |
//!
//! 第一行和第三行必须分开：`Some(Rect(0, 0, 0, 0))` 是「明确没变」，`None` 是「不知道」。
//! 把零变动报成 `None`，看 `dirty` 的码控会当成全屏变化把码率拉满。桌面复制把纯鼠标
//! 移动报成「无内容更新」（`AccumulatedFrames == 0`），采集端根本不出这种帧，所以零面积
//! 只在「有帧、但变化区域裁剪后为空」时出现（比如变化全落在受保护内容里）。
//!
//! 不知道变了哪儿的有三种：刚重建后的第一帧（整屏都是新的）、元数据读不出来、中途有
//! 一帧取了没交出去（下一帧的变化区域是相对那一帧的，接不上）。
//!
//! 报少了比报多了贵：少报一块，被控端会以为那一块没变过、不再给它做无损补帧。所以
//! 拿不准一律按全屏报。

use rc_types::Rect;

/// 元数据里的矩形（Win32 `RECT`：左、上、右、下，右和下不含）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawRect {
    /// 左（含）。
    pub left: i32,
    /// 上（含）。
    pub top: i32,
    /// 右（不含）。
    pub right: i32,
    /// 下（不含）。
    pub bottom: i32,
}

/// 元数据里的移动矩形：一块画面从 `source`（左上角）搬到了 `destination`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RawMove {
    /// 搬走前的左上角。
    pub source: (i32, i32),
    /// 搬到的地方。
    pub destination: RawRect,
}

/// 这一帧相对上一帧的变化区域（像素坐标；是桌面坐标还是输出坐标看是谁归并的）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Change {
    /// 不知道变了哪儿：上层按全帧处理。
    Unknown,
    /// 知道：这些区域变了（已裁剪到画面内；为空 = 一点没变）。
    Known(Vec<Rect>),
}

/// 逐个报的矩形上限。再多（多半是驱动把整屏拆成了碎片）不值得逐个算，按全屏报。
const MAX_RECTS: usize = 1024;

impl RawRect {
    /// 换成 `Rect` 并裁剪到 `frame` 内。空矩形、上下左右翻了的、完全在画面外的返回 `None`。
    pub(crate) fn to_rect(self, frame: (u32, u32)) -> Option<Rect> {
        let left = (self.left.max(0) as u32).min(frame.0);
        let top = (self.top.max(0) as u32).min(frame.1);
        let right = (self.right.max(0) as u32).min(frame.0);
        let bottom = (self.bottom.max(0) as u32).min(frame.1);
        if right <= left || bottom <= top {
            return None;
        }
        Some(Rect::new(left, top, right - left, bottom - top))
    }
}

/// 把桌面复制给的元数据归并成这一帧的变化区域（桌面像素坐标）。
///
/// - `first_frame`：刚建好 duplication 后的第一帧，整屏都是新的，按全屏算；
/// - `metadata` 为 `None`：元数据读不出来，按全屏算。
///
/// 脏矩形是重画过的地方。移动矩形是「一块画面搬了个位置」：搬走后露出来的旧画面会
/// 出现在脏矩形里，搬到的位置本身不算重画，但画面确实变了——两头都算变过。
pub(crate) fn classify(
    first_frame: bool,
    frame: (u32, u32),
    metadata: Option<(&[RawRect], &[RawMove])>,
) -> Change {
    if first_frame {
        return Change::Unknown;
    }
    let Some((dirty, moves)) = metadata else {
        return Change::Unknown;
    };
    if dirty.len() + moves.len() > MAX_RECTS {
        return Change::Unknown;
    }
    let mut rects = Vec::with_capacity(dirty.len() + moves.len() * 2);
    for rect in dirty {
        if let Some(rect) = rect.to_rect(frame) {
            rects.push(rect);
        }
    }
    for mv in moves {
        if let Some(rect) = mv.destination.to_rect(frame) {
            rects.push(rect);
        }
        // 搬走的地方：原来那块画面的大小、原来的左上角
        let width = i64::from(mv.destination.right) - i64::from(mv.destination.left);
        let height = i64::from(mv.destination.bottom) - i64::from(mv.destination.top);
        let saturate = |value: i64| value.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        let origin = RawRect {
            left: mv.source.0,
            top: mv.source.1,
            right: saturate(i64::from(mv.source.0) + width),
            bottom: saturate(i64::from(mv.source.1) + height),
        };
        if let Some(rect) = origin.to_rect(frame) {
            rects.push(rect);
        }
    }
    Change::Known(rects)
}

/// 把桌面坐标的变化区域换算到输出（编码输入）尺寸。
///
/// 左、上向下取整，右、下向上取整：缩放后的区域宁可大一点，不能把边缘上的变化切掉。
pub(crate) fn to_output(change: &Change, frame: (u32, u32), output: (u32, u32)) -> Change {
    let Change::Known(rects) = change else {
        return Change::Unknown;
    };
    if frame == output {
        return Change::Known(rects.clone());
    }
    if frame.0 == 0 || frame.1 == 0 || output.0 == 0 || output.1 == 0 {
        return Change::Unknown;
    }
    Change::Known(
        rects
            .iter()
            .map(|rect| scale_rect(*rect, frame, output))
            .filter(|rect| !rect.is_empty())
            .collect(),
    )
}

/// [`to_output`] 的单矩形换算。
fn scale_rect(rect: Rect, frame: (u32, u32), output: (u32, u32)) -> Rect {
    let (frame_width, frame_height) = (u64::from(frame.0), u64::from(frame.1));
    let (output_width, output_height) = (u64::from(output.0), u64::from(output.1));
    let left = (u64::from(rect.x) * output_width / frame_width).min(output_width);
    let top = (u64::from(rect.y) * output_height / frame_height).min(output_height);
    let right = (u64::from(rect.right()) * output_width)
        .div_ceil(frame_width)
        .clamp(left, output_width);
    let bottom = (u64::from(rect.bottom()) * output_height)
        .div_ceil(frame_height)
        .clamp(top, output_height);
    Rect::new(
        left as u32,
        top as u32,
        (right - left) as u32,
        (bottom - top) as u32,
    )
}

impl Change {
    /// 给 `CapturedFrame::dirty` 的值。未知 / 全屏是 `None`；已知是所有变化区域的外接矩形，
    /// 一点没变是零面积矩形（与 `None` 严格分开，见模块文档）。
    pub(crate) fn frame_dirty(&self) -> Option<Rect> {
        let Change::Known(rects) = self else {
            return None;
        };
        let (mut left, mut top, mut right, mut bottom) = (u32::MAX, u32::MAX, 0, 0);
        for rect in rects {
            left = left.min(rect.x);
            top = top.min(rect.y);
            right = right.max(rect.right());
            bottom = bottom.max(rect.bottom());
        }
        Some(if rects.is_empty() {
            Rect::new(0, 0, 0, 0)
        } else {
            Rect::new(left, top, right - left, bottom - top)
        })
    }

    /// 给 `CaptureBackend::last_dirty_rects` 的值。未知按空列表报——core 把空列表定义为
    /// 「全帧都变了」；已知但一点没变也按空列表报（保守）：core 那边没有「零变化」的
    /// 表示法，非空的零面积矩形列表碰巧不标任何块，但那是它实现上的巧合，不去依赖。
    pub(crate) fn rects(&self) -> &[Rect] {
        match self {
            Change::Unknown => &[],
            Change::Known(rects) => rects,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{classify, to_output, Change, RawMove, RawRect};

    const HD: (u32, u32) = (1920, 1080);

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RawRect {
        RawRect {
            left,
            top,
            right,
            bottom,
        }
    }

    fn known(change: &Change) -> Vec<rc_types::Rect> {
        match change {
            Change::Known(rects) => rects.clone(),
            Change::Unknown => panic!("应该是已知区域"),
        }
    }

    #[test]
    fn first_frame_and_unreadable_metadata_are_unknown() {
        // 刚重建：整屏都是新的，不逐个报
        assert_eq!(
            classify(true, HD, Some((&[rect(0, 0, 10, 10)], &[]))),
            Change::Unknown
        );
        // 元数据读不出来
        assert_eq!(classify(false, HD, None), Change::Unknown);
        // 两种未知都上报成全帧
        let unknown = Change::Unknown;
        assert_eq!(unknown.frame_dirty(), None);
        assert!(unknown.rects().is_empty());
    }

    #[test]
    fn no_change_is_an_explicit_zero_rect_not_unknown() {
        // 有帧、但没有重画也没有移动：明确「一点没变」
        let change = classify(false, HD, Some((&[], &[])));
        assert_eq!(change.frame_dirty(), Some(rc_types::Rect::new(0, 0, 0, 0)));
        // 变化全落在画面外（裁剪后为空）也是「一点没变」
        let outside = classify(false, HD, Some((&[rect(5000, 5000, 5010, 5010)], &[])));
        assert_eq!(outside.frame_dirty(), Some(rc_types::Rect::new(0, 0, 0, 0)));
        // 零面积对 last_dirty_rects 保守按全帧报
        assert!(change.rects().is_empty());
    }

    #[test]
    fn dirty_rects_are_clipped_and_empty_or_flipped_ones_are_dropped() {
        let change = classify(
            false,
            HD,
            Some((
                &[
                    rect(100, 200, 300, 350),
                    rect(1900, 1000, 2500, 1300), // 伸出画面：裁到 1920×1080
                    rect(10, 10, 10, 50),         // 零宽：丢
                    rect(50, 60, 40, 30),         // 翻了：丢
                    rect(-20, -20, 30, 30),       // 负坐标：裁到 0
                ],
                &[],
            )),
        );
        assert_eq!(
            known(&change),
            vec![
                rc_types::Rect::new(100, 200, 200, 150),
                rc_types::Rect::new(1900, 1000, 20, 80),
                rc_types::Rect::new(0, 0, 30, 30),
            ]
        );
        // 外接矩形盖住全部变化
        assert_eq!(
            change.frame_dirty(),
            Some(rc_types::Rect::new(0, 0, 1920, 1080))
        );
    }

    #[test]
    fn a_move_counts_on_both_ends() {
        // 一块 400×300 的画面从 (100, 100) 搬到 (600, 400)
        let change = classify(
            false,
            HD,
            Some((
                &[rect(100, 100, 500, 400)], // 搬走后露出来的旧画面
                &[RawMove {
                    source: (100, 100),
                    destination: rect(600, 400, 1000, 700),
                }],
            )),
        );
        assert_eq!(
            known(&change),
            vec![
                rc_types::Rect::new(100, 100, 400, 300), // 脏矩形
                rc_types::Rect::new(600, 400, 400, 300), // 搬到的地方
                rc_types::Rect::new(100, 100, 400, 300), // 搬走的地方（与脏矩形重合，多报不算错）
            ]
        );
        // 面积占比给码控：两头合计 240000 px，占 1920×1080 的 11.6%，远不到全屏
        let dirty = change.frame_dirty().expect("已知");
        assert_eq!(dirty.x, 100);
        assert_eq!(dirty.right(), 1000);
        assert_eq!(dirty.bottom(), 700);
    }

    #[test]
    fn absurdly_many_rects_fall_back_to_full_frame() {
        let rects = vec![rect(0, 0, 4, 4); super::MAX_RECTS + 1];
        assert_eq!(classify(false, HD, Some((&rects, &[]))), Change::Unknown);
        let rects = vec![rect(0, 0, 4, 4); super::MAX_RECTS];
        assert_eq!(
            classify(false, HD, Some((&rects, &[]))).rects().len(),
            super::MAX_RECTS
        );
    }

    #[test]
    fn scaling_rounds_outward_so_edge_changes_are_kept() {
        let hd_change = classify(false, HD, Some((&[rect(101, 51, 301, 351)], &[])));
        // 缩到 1280×720：左上向下取整（101×2/3 = 67.3 → 67）、右下向上取整（301×2/3 = 200.7 → 201）
        let scaled = to_output(&hd_change, HD, (1280, 720));
        assert_eq!(known(&scaled), vec![rc_types::Rect::new(67, 34, 134, 200)]);
        // 不缩放（输出就是桌面尺寸）：原样
        assert_eq!(to_output(&hd_change, HD, HD), hd_change);
        // 4K → 1080p
        let change = classify(false, (3840, 2160), Some((&[rect(1, 1, 3839, 2159)], &[])));
        assert_eq!(
            known(&to_output(&change, (3840, 2160), (1920, 1080))),
            vec![rc_types::Rect::new(0, 0, 1920, 1080)]
        );
        // 未知区域怎么换算都是未知
        assert_eq!(
            to_output(&Change::Unknown, HD, (1280, 720)),
            Change::Unknown
        );
    }

    #[test]
    fn scaled_change_never_grows_beyond_the_output() {
        // 输出比桌面小、右下角的变化：向上取整后不能越界
        let change = classify(
            false,
            (1919, 1079),
            Some((&[rect(1910, 1070, 1919, 1079)], &[])),
        );
        let scaled = known(&to_output(&change, (1919, 1079), (1280, 720)));
        assert_eq!(scaled.len(), 1);
        assert!(scaled[0].right() <= 1280 && scaled[0].bottom() <= 720);
        assert!(!scaled[0].is_empty());
    }
}
