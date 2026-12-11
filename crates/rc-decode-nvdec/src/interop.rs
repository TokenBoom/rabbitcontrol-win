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
//! # 目的地形状
//! 环纹理是 Y/UV 分平面纹理对（见 `rc_d3d11::PlanarTextureRing`）：Y = `R8_UNORM`（W×H），
//! UV = `R8G8_UNORM`（W/2×H/2）。各自注册后，`cuGraphicsSubResourceGetMappedArray(arr, res, 0, 0)`
//! 得到的数组应分别是 (W,H,1 通道,8 位) 与 (W/2,H/2,2 通道,8 位)；首次使用时用
//! `cuArrayGetDescriptor_v2` 校验（[`check_plane_desc`]），不符直接报错，**不猜测**。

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

/// 目的平面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plane {
    /// Y 平面（`R8_UNORM` 纹理）。
    Y,
    /// 交错 UV 平面（`R8G8_UNORM` 纹理）。
    Uv,
}

/// 目的平面纹理映射出的 `CUarray` 应有的描述符；`w`/`h` 是可见画面（Y 纹理）尺寸。
pub fn expected_desc(plane: Plane, w: u32, h: u32) -> ArrayDesc {
    match plane {
        Plane::Y => ArrayDesc {
            width: w as usize,
            height: h as usize,
            format: FORMAT_U8,
            channels: 1,
        },
        Plane::Uv => ArrayDesc {
            width: (w / 2) as usize,
            height: (h / 2) as usize,
            format: FORMAT_U8,
            channels: 2,
        },
    }
}

/// 校验目的数组描述符；不符返回带完整描述符的错误文本。
pub fn check_plane_desc(plane: Plane, actual: &ArrayDesc, w: u32, h: u32) -> Result<(), String> {
    let want = expected_desc(plane, w, h);
    if *actual == want {
        Ok(())
    } else {
        Err(format!(
            "NVDEC 不支持：D3D11 {plane:?} 平面纹理映射出的 CUarray 描述符为 {actual:?}，期望 {want:?}"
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

/// 一次 `cuMemcpy2DAsync`（设备线性内存 → CUarray，目的起始行恒为 0）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyOp {
    /// 目的平面。
    pub plane: Plane,
    /// 源字节偏移（相对 `cuvidMapVideoFrame64` 返回的设备指针）。
    pub src_offset: u64,
    /// 每行拷贝字节数。
    pub width_bytes: usize,
    /// 行数。
    pub rows: usize,
}

/// `ceil_even`：奇数向上取偶（NV12 表面行数总是偶数）。
pub const fn ceil_even(v: u32) -> u32 {
    (v + 1) & !1
}

/// 生成拷贝计划：Y 一次 + UV 一次。参数非法（奇数尺寸/裁剪、可见区域越界、行距不足）返回错误。
pub fn plan_copies(src: &SourceLayout) -> Result<[CopyOp; 2], String> {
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

    // Y：可见高行；UV：可见高/2 行，字节宽 = 可见宽（W/2 个 UV 对 × 2 字节）。
    Ok([
        CopyOp {
            plane: Plane::Y,
            src_offset: luma_offset,
            width_bytes: w,
            rows: h,
        },
        CopyOp {
            plane: Plane::Uv,
            src_offset: chroma_offset,
            width_bytes: w,
            rows: h / 2,
        },
    ])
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
