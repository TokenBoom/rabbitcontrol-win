//! CUDA → D3D11 拷贝的纯规划逻辑（不触碰 FFI，可在任意平台单测）。
//!
//! # 源布局（cuvid 输出）
//! cuvid 解出的帧是**线性设备内存**的 NV12：Y 平面 `surface_height` 行，紧接着 UV 平面
//! （交错 UV，行宽与 Y 相同，行数为一半），两平面共用同一个 `pitch`。
//! 依据：NVIDIA Video Codec SDK `NvDecoder.cpp`（`HandlePictureDisplay` / `GetFrame`）里取 UV 平面起点的写法是
//! `dpSrcFrame + pitch * ((m_nSurfaceHeight + 1) & ~1)`，其中 `m_nSurfaceHeight == ulTargetHeight`。
//! 本实现创建解码器时令 `ulTargetHeight = coded_height`，故 `surface_height = ceil_even(coded_height)`
//! （例：1080p 的 coded_height 是 1088，UV 起点在 `pitch * 1088` 而不是 `pitch * 1080`）。
//! 可见区域（`display_area`）只是在这块完整表面里的子矩形，由 `crop_left/top` 偏移得到。
//!
//! # 目的地形状（**D2b 真机高风险点**）
//! D3D11 NV12 纹理经 `cuGraphicsSubResourceGetMappedArray(arr, res, 0, 0)` 得到的 `CUarray`
//! 形状没有可确认的文档保证，实现里**首次拷贝前用 `cuArrayGetDescriptor_v2` 运行时查询**并分类：
//!
//! * [`ArrayShape::SingleTall`]：单个 1 通道 8 位数组，宽 `W`、高 `H*3/2`（Y 在上、UV 在下）；
//! * [`ArrayShape::Planar`]：数组 0 是 Y（1 通道、`W × H`），UV 在 `arrayIndex = 1` 的数组里
//!   （2 通道 8 位、`W/2 × H/2`）；
//! * 其它形状一律报错（错误文本带完整描述符，便于真机定位），**不猜测**。

/// 描述符（`CUDA_ARRAY_DESCRIPTOR` 的平台无关镜像）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArrayDesc {
    /// 宽（元素数）。
    pub width: usize,
    /// 高（行数）。
    pub height: usize,
    /// `CUarray_format`。
    pub format: u32,
    /// 通道数。
    pub channels: u32,
}

/// `CU_AD_FORMAT_UNSIGNED_INT8`。
const FORMAT_U8: u32 = 0x01;

/// 目的 CUarray 的形状。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrayShape {
    /// 单个 `W × H*3/2` 的 1 通道数组。
    SingleTall,
    /// Y / UV 分平面（UV 在 `arrayIndex = 1`）。
    Planar,
}

/// 第一步分类结果：数组 0 的描述符能否单独判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstArray {
    /// 已判定为单个高数组。
    Tall,
    /// 数组 0 只是 Y 平面，还需要查询 `arrayIndex = 1` 的描述符确认 UV。
    NeedChroma,
}

/// 用数组 0 的描述符做第一步分类。`w`/`h` 是可见画面（即环纹理）的尺寸。
pub fn classify_first(d0: &ArrayDesc, w: u32, h: u32) -> Result<FirstArray, String> {
    let (w, h) = (w as usize, h as usize);
    if d0.format != FORMAT_U8 || d0.channels != 1 || d0.width != w {
        return Err(format!(
            "D3D11 NV12 纹理映射出的 CUarray 无法识别：{d0:?}（期望 8 位 1 通道、宽 {w}）"
        ));
    }
    if d0.height == h * 3 / 2 {
        Ok(FirstArray::Tall)
    } else if d0.height == h {
        Ok(FirstArray::NeedChroma)
    } else {
        Err(format!(
            "D3D11 NV12 纹理映射出的 CUarray 高度异常：{d0:?}（期望 {h} 或 {}）",
            h * 3 / 2
        ))
    }
}

/// 第二步：校验 `arrayIndex = 1` 的 UV 数组（`W/2 × H/2`、8 位 2 通道）。
pub fn classify_chroma(d1: &ArrayDesc, w: u32, h: u32) -> Result<ArrayShape, String> {
    let (w, h) = (w as usize, h as usize);
    if d1.format == FORMAT_U8 && d1.channels == 2 && d1.width == w / 2 && d1.height == h / 2 {
        Ok(ArrayShape::Planar)
    } else {
        Err(format!(
            "D3D11 NV12 纹理的 UV 平面数组无法识别：{d1:?}（期望 8 位 2 通道 {}×{}）",
            w / 2,
            h / 2
        ))
    }
}

/// cuvid 输出表面的布局。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceLayout {
    /// `cuvidMapVideoFrame64` 返回的行距（字节）。
    pub pitch: usize,
    /// 表面总行数（Y 平面行数）= `ceil_even(ulTargetHeight)`，也是 UV 平面起点的行偏移。
    pub surface_height: u32,
    /// 可见区域左上角（偶数）。
    pub crop_left: u32,
    /// 同上。
    pub crop_top: u32,
    /// 可见宽（偶数）= 环纹理宽。
    pub width: u32,
    /// 可见高（偶数）= 环纹理高。
    pub height: u32,
}

/// 目的数组选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DstArray {
    /// `arrayIndex = 0` 的数组。
    Index0,
    /// `arrayIndex = 1` 的数组（仅 [`ArrayShape::Planar`] 的 UV）。
    Index1,
}

/// 一次 `cuMemcpy2DAsync`（设备线性内存 → CUarray）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyOp {
    /// 源字节偏移（相对 `cuvidMapVideoFrame64` 返回的设备指针）。
    pub src_offset: u64,
    /// 目的数组。
    pub dst: DstArray,
    /// 目的起始行。
    pub dst_y: usize,
    /// 每行拷贝字节数。
    pub width_bytes: usize,
    /// 行数。
    pub rows: usize,
}

/// `ceil_even`：奇数向上取偶（NV12 表面行数总是偶数）。
pub const fn ceil_even(v: u32) -> u32 {
    (v + 1) & !1
}

/// 生成拷贝计划。参数非法（奇数尺寸/裁剪、可见区域越界、行距不足）返回错误。
pub fn plan_copies(shape: ArrayShape, src: &SourceLayout) -> Result<Vec<CopyOp>, String> {
    let SourceLayout {
        pitch,
        surface_height,
        crop_left,
        crop_top,
        width,
        height,
    } = *src;
    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
        return Err(format!("NV12 可见尺寸必须为非零偶数：{width}x{height}"));
    }
    if crop_left % 2 != 0 || crop_top % 2 != 0 || surface_height % 2 != 0 {
        return Err("NV12 裁剪起点/表面高度必须为偶数".into());
    }
    if crop_left as u64 + width as u64 > pitch as u64 {
        return Err(format!(
            "可见区域越过行距：left {crop_left} + width {width} > pitch {pitch}"
        ));
    }
    if crop_top as u64 + height as u64 > surface_height as u64 {
        return Err(format!(
            "可见区域越过表面：top {crop_top} + height {height} > surface_height {surface_height}"
        ));
    }
    let pitch64 = pitch as u64;
    let (w, h) = (width as usize, height as usize);
    let luma_offset = crop_top as u64 * pitch64 + crop_left as u64;
    let chroma_offset =
        surface_height as u64 * pitch64 + (crop_top as u64 / 2) * pitch64 + crop_left as u64;

    // 可见区域恰好铺满表面且目的是单个高数组：Y 后紧跟 UV，一次拷贝 H*3/2 行。
    let contiguous = crop_left == 0 && crop_top == 0 && height == surface_height;
    if shape == ArrayShape::SingleTall && contiguous {
        return Ok(vec![CopyOp {
            src_offset: 0,
            dst: DstArray::Index0,
            dst_y: 0,
            width_bytes: w,
            rows: h * 3 / 2,
        }]);
    }
    let luma = CopyOp {
        src_offset: luma_offset,
        dst: DstArray::Index0,
        dst_y: 0,
        width_bytes: w,
        rows: h,
    };
    let chroma = match shape {
        ArrayShape::SingleTall => CopyOp {
            src_offset: chroma_offset,
            dst: DstArray::Index0,
            dst_y: h,
            width_bytes: w,
            rows: h / 2,
        },
        ArrayShape::Planar => CopyOp {
            src_offset: chroma_offset,
            dst: DstArray::Index1,
            dst_y: 0,
            width_bytes: w,
            rows: h / 2,
        },
    };
    Ok(vec![luma, chroma])
}

/// 把 `display_area` 换算成偶数对齐的可见区域 `(left, top, width, height)`。
///
/// 起点向下取偶、宽高向下取偶（NV12 纹理要求偶数）；越界或为空返回错误。
pub fn visible_rect(
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    coded_w: u32,
    coded_h: u32,
) -> Result<(u32, u32, u32, u32), String> {
    if left < 0 || top < 0 || right <= left || bottom <= top {
        return Err(format!(
            "display_area 非法：({left},{top})-({right},{bottom})"
        ));
    }
    let (l, t) = ((left as u32) & !1, (top as u32) & !1);
    let w = ((right as u32).saturating_sub(l)) & !1;
    let h = ((bottom as u32).saturating_sub(t)) & !1;
    if w == 0 || h == 0 || l + w > coded_w || t + h > ceil_even(coded_h) {
        return Err(format!(
            "display_area 越界：({left},{top})-({right},{bottom}) 超出 {coded_w}x{coded_h}"
        ));
    }
    Ok((l, t, w, h))
}

#[cfg(test)]
#[path = "interop_tests.rs"]
mod tests;
