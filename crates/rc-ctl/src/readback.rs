//! Windows D3D11 解码纹理同步 GPU 拷贝保留与按需 `STAGING` CPU `BGRA8` 回读。
//!
//! 生命周期与线程安全不变量：
//! - Windows 硬解器（NVDEC / oneVPL / AMF / MF）使用环形纹理池，裸 `FrameTexture::D3D11(*mut c_void)`
//!   仅在 `Renderer::present()` 同步回调期间保活且后续帧会覆写池槽位；
//! - [`retain_windows_decoded_frame`] 在 `present()` 返回前校验格式/非数组/非 MSAA，防御性确保
//!   `ID3D11Multithread` 保护开启，经 `CopySubresourceRegion` + `Flush` 同步拷贝到自有 `D3D11_USAGE_DEFAULT` 纹理中，
//!   热路径 <0.1ms 零 CPU 阻塞、彻底杜绝 UAF 与环形槽位撕裂覆写；
//! - 仅当 Agent 调用 `screenshot` / `wait` 时按需创建 `D3D11_USAGE_STAGING` 纹理映射回读为 `BgraImage`。

use std::sync::Arc;

use rc_capture::FrameTexture;
use rc_ctl_core::frame_sink::BgraImage;
use rc_ctl_core::hooks::{CpuRetainedFrame, RetainedFrame};
use rc_decode::DecodedFrame;

/// 在 `Renderer::present()` 返回前同步保留 Windows 解码帧所有权。
pub fn retain_windows_decoded_frame(
    frame: &DecodedFrame,
) -> Result<Arc<dyn RetainedFrame>, String> {
    match &frame.texture {
        FrameTexture::Cpu(_) => Ok(Arc::new(CpuRetainedFrame(frame.clone()))),
        #[cfg(windows)]
        FrameTexture::D3D11(raw) => win_d3d11::retain_d3d11_frame(*raw, frame.width, frame.height),
        #[cfg(not(windows))]
        _ => Err("当前目标平台不支持 D3D11 帧保留".to_string()),
    }
}

/// NV12 像素值范围（对应 macOS `'420v'` video range 与 `'420f'` full range）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Nv12ColorRange {
    /// BT.709 有限范围（`Y ∈ [16, 235]`、`Cb/Cr ∈ [16, 240]`，与 `rc-render-win` 码流约定及 macOS `'420v'` 一致）。
    #[default]
    Video,
    /// BT.709 全范围（`Y/Cb/Cr ∈ [0, 255]`，与 macOS `'420f'` 一致）。
    Full,
}

/// 将紧密排列的 NV12（Y 平面 `w*h` + 交错 UV 平面 `(w/2)*(h/2)*2`）按指定 BT.709 色彩范围转为紧密 `BGRA8`。
///
/// 采用与 macOS `rc-capture-macos` 完全一致的 Q10 定点系数（`[0, 255]^3` 输入在 `i32` 中严格无溢出，精度 `<= 1 LSB`）。
pub fn nv12_bt709_to_bgra8_with_range(
    y_plane: &[u8],
    uv_plane: &[u8],
    width: u32,
    height: u32,
    range: Nv12ColorRange,
) -> Result<BgraImage, String> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return Err("NV12 帧尺寸为零".to_string());
    }
    let y_need = w
        .checked_mul(h)
        .ok_or_else(|| "NV12 Y 平面尺寸溢出".to_string())?;
    let uv_w = w.div_ceil(2);
    let uv_h = h.div_ceil(2);
    let uv_row = uv_w
        .checked_mul(2)
        .ok_or_else(|| "NV12 UV 步幅溢出".to_string())?;
    let uv_need = uv_row
        .checked_mul(uv_h)
        .ok_or_else(|| "NV12 UV 平面尺寸溢出".to_string())?;
    if y_plane.len() < y_need || uv_plane.len() < uv_need {
        return Err(format!(
            "NV12 平面缓冲不足：Y={} (需 {y_need})，UV={} (需 {uv_need})",
            y_plane.len(),
            uv_plane.len()
        ));
    }
    let total = y_need
        .checked_mul(4)
        .ok_or_else(|| "BGRA 输出尺寸溢出".to_string())?;
    let mut out = vec![0u8; total];

    // Q10 BT.709 矩阵系数（与 macOS `rc-capture-macos` bit-exact 对齐）
    let (y_bias, cy, cr_r, cb_g, cr_g, cb_b) = match range {
        Nv12ColorRange::Video => (16i32, 1192i32, 1836i32, -218i32, -546i32, 2163i32),
        Nv12ColorRange::Full => (0i32, 1024i32, 1613i32, -192i32, -479i32, 1900i32),
    };

    for row in 0..h {
        let y_row_off = row * w;
        let uv_row_off = (row / 2).min(uv_h - 1) * uv_row;
        let dst_row_off = row * w * 4;
        for col in 0..w {
            let y_val = i32::from(y_plane[y_row_off + col]);
            let uv_idx = uv_row_off + ((col / 2).min(uv_w - 1) * 2);
            let cb = i32::from(uv_plane[uv_idx]) - 128;
            let cr = i32::from(uv_plane[uv_idx + 1]) - 128;

            let yy = (y_val - y_bias) * cy;
            let r = ((yy + cr * cr_r + 512) >> 10).clamp(0, 255) as u8;
            let g = ((yy + cb * cb_g + cr * cr_g + 512) >> 10).clamp(0, 255) as u8;
            let b = ((yy + cb * cb_b + 512) >> 10).clamp(0, 255) as u8;

            let dst = dst_row_off + col * 4;
            out[dst] = b;
            out[dst + 1] = g;
            out[dst + 2] = r;
            out[dst + 3] = 255;
        }
    }

    Ok(BgraImage {
        width,
        height,
        data: out,
    })
}

/// 将紧密排列的 NV12（Y 平面 `w*h` + 交错 UV 平面 `(w/2)*(h/2)*2`，BT.709 video range）转为紧密 `BGRA8`。
pub fn nv12_bt709_to_bgra8(
    y_plane: &[u8],
    uv_plane: &[u8],
    width: u32,
    height: u32,
) -> Result<BgraImage, String> {
    nv12_bt709_to_bgra8_with_range(y_plane, uv_plane, width, height, Nv12ColorRange::Video)
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win_d3d11 {
    use std::ffi::c_void;
    use std::sync::Arc;

    use rc_ctl_core::frame_sink::BgraImage;
    use rc_ctl_core::hooks::RetainedFrame;
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource, ID3D11Texture2D,
        D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM, DXGI_FORMAT_NV12,
        DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
    };

    use super::{nv12_bt709_to_bgra8_with_range, Nv12ColorRange};

    struct RetainedD3D11Frame {
        device: ID3D11Device,
        primary: ID3D11Texture2D,
        planar_uv: Option<ID3D11Texture2D>,
        format: DXGI_FORMAT,
        color_range: Nv12ColorRange,
        width: u32,
        height: u32,
    }

    // SAFETY: `retain_d3d11_frame` 已防御性确保 `ID3D11Multithread::SetMultithreadProtected(true)` 开启，
    // COM 接口指针（`ID3D11Device` / `ID3D11Texture2D`）支持跨线程释放与只读 staging 拷贝。
    unsafe impl Send for RetainedD3D11Frame {}
    // SAFETY: 同上；`readback_bgra` 每次仅在受多线程保护的 immediate context 上执行独立 staging 读回。
    unsafe impl Sync for RetainedD3D11Frame {}

    impl RetainedFrame for RetainedD3D11Frame {
        fn width(&self) -> u32 {
            self.width
        }

        fn height(&self) -> u32 {
            self.height
        }

        fn readback_bgra(&self) -> Result<BgraImage, String> {
            let ctx: ID3D11DeviceContext = unsafe { self.device.GetImmediateContext() }
                .map_err(|e| format!("获取 D3D11 ImmediateContext 失败: {e}"))?;
            let w = self.width as usize;
            let h = self.height as usize;

            if let Some(ref uv_tex) = self.planar_uv {
                let y = read_single_plane(&self.device, &ctx, &self.primary, w, h, 1)?;
                let uv =
                    read_single_plane(&self.device, &ctx, uv_tex, w.div_ceil(2), h.div_ceil(2), 2)?;
                return nv12_bt709_to_bgra8_with_range(
                    &y,
                    &uv,
                    self.width,
                    self.height,
                    self.color_range,
                );
            }

            match self.format {
                DXGI_FORMAT_NV12 => {
                    let (y, uv) = read_nv12_planes(&self.device, &ctx, &self.primary, w, h)?;
                    nv12_bt709_to_bgra8_with_range(
                        &y,
                        &uv,
                        self.width,
                        self.height,
                        self.color_range,
                    )
                }
                DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8X8_UNORM => {
                    let mut data = read_single_plane(&self.device, &ctx, &self.primary, w, h, 4)?;
                    if self.format == DXGI_FORMAT_B8G8R8X8_UNORM {
                        for px in data.as_chunks_mut::<4>().0 {
                            px[3] = 255;
                        }
                    }
                    Ok(BgraImage {
                        width: self.width,
                        height: self.height,
                        data,
                    })
                }
                DXGI_FORMAT_R8G8B8A8_UNORM => {
                    let mut data = read_single_plane(&self.device, &ctx, &self.primary, w, h, 4)?;
                    for px in data.as_chunks_mut::<4>().0 {
                        px.swap(0, 2);
                    }
                    Ok(BgraImage {
                        width: self.width,
                        height: self.height,
                        data,
                    })
                }
                other => Err(format!("不支持回读的 D3D11 纹理格式: {other:?}")),
            }
        }
    }

    fn is_supported_primary_format(fmt: DXGI_FORMAT) -> bool {
        matches!(
            fmt,
            DXGI_FORMAT_NV12
                | DXGI_FORMAT_R8_UNORM
                | DXGI_FORMAT_B8G8R8A8_UNORM
                | DXGI_FORMAT_B8G8R8X8_UNORM
                | DXGI_FORMAT_R8G8B8A8_UNORM
        )
    }

    pub(super) fn retain_d3d11_frame(
        raw: *mut c_void,
        width: u32,
        height: u32,
    ) -> Result<Arc<dyn RetainedFrame>, String> {
        if raw.is_null() {
            return Err("D3D11 解码纹理指针为空".to_string());
        }
        if width == 0 || height == 0 {
            return Err("D3D11 解码帧尺寸为零".to_string());
        }
        // SAFETY: 本函数仅由 `HeadlessSinkRenderer::present()` 在解码管线回调内同步调用，
        // `from_raw_borrowed` 借用解码器当前保活的 `ID3D11Texture2D*` 且不会触发 Release。
        let src_tex = unsafe { ID3D11Texture2D::from_raw_borrowed(&raw) }
            .ok_or_else(|| "D3D11 纹理指针借用失败".to_string())?;

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `src_tex` 为有效借用的 D3D11 纹理。
        unsafe { src_tex.GetDesc(&mut desc) };
        if !is_supported_primary_format(desc.Format) {
            return Err(format!("不支持保留的 D3D11 纹理格式: {:?}", desc.Format));
        }
        if desc.ArraySize != 1 || desc.SampleDesc.Count != 1 {
            return Err(format!(
                "不支持多切片或 MSAA 解码纹理（ArraySize={}, SampleCount={}）",
                desc.ArraySize, desc.SampleDesc.Count
            ));
        }
        if desc.Width < width || desc.Height < height {
            return Err(format!(
                "D3D11 纹理尺寸 {}x{} 小于帧尺寸 {width}x{height}",
                desc.Width, desc.Height
            ));
        }

        // SAFETY: `GetDevice` 返回 `+1` 引用计数的 `ID3D11Device`。
        let device: ID3D11Device = unsafe { src_tex.GetDevice() }
            .map_err(|e| format!("从解码纹理获取 D3D11 设备失败: {e}"))?;
        // 防御性确保 D3D11 多线程锁已启用（保障 `RetainedD3D11Frame: Send + Sync` 健全性）。
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            // SAFETY: `ID3D11Multithread::GetMultithreadProtected` / `SetMultithreadProtected` 线程安全。
            unsafe {
                if !mt.GetMultithreadProtected().as_bool() {
                    let _ = mt.SetMultithreadProtected(true);
                }
            }
        }
        let ctx: ID3D11DeviceContext = unsafe { device.GetImmediateContext() }
            .map_err(|e| format!("获取 D3D11 ImmediateContext 失败: {e}"))?;

        let primary = clone_texture_gpu(&device, &ctx, src_tex, &desc)?;
        let planar_uv = if desc.Format == DXGI_FORMAT_R8_UNORM {
            if let Some(uv_src) = rc_d3d11::planar_uv_of(src_tex) {
                let mut uv_desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { uv_src.GetDesc(&mut uv_desc) };
                if uv_desc.Format != DXGI_FORMAT_R8G8_UNORM
                    || uv_desc.ArraySize != 1
                    || uv_desc.SampleDesc.Count != 1
                    || uv_desc.Width < width.div_ceil(2)
                    || uv_desc.Height < height.div_ceil(2)
                {
                    return Err(format!(
                        "分平面 UV 纹理属性无效: {:?} {}x{} (ArraySize={}, SampleCount={})",
                        uv_desc.Format,
                        uv_desc.Width,
                        uv_desc.Height,
                        uv_desc.ArraySize,
                        uv_desc.SampleDesc.Count
                    ));
                }
                Some(clone_texture_gpu(&device, &ctx, &uv_src, &uv_desc)?)
            } else {
                return Err("R8_UNORM 解码纹理缺少关联的 NVDEC UV 平面".to_string());
            }
        } else {
            None
        };

        // 无头模式下无 SwapChain::Present 刷新队列，主动非阻塞 Flush 确保 GPU 拷贝在解码环回绕前提交。
        // SAFETY: `ctx` 为有效 ImmediateContext。
        unsafe { ctx.Flush() };

        Ok(Arc::new(RetainedD3D11Frame {
            device,
            primary,
            planar_uv,
            format: desc.Format,
            color_range: Nv12ColorRange::Video,
            width,
            height,
        }))
    }

    fn clone_texture_gpu(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        src_desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<ID3D11Texture2D, String> {
        let copy_desc = D3D11_TEXTURE2D_DESC {
            Width: src_desc.Width,
            Height: src_desc.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: src_desc.Format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut dst = None;
        // SAFETY: 栈上 `copy_desc` 与输出槽 `&mut dst` 均有效。
        unsafe { device.CreateTexture2D(&copy_desc, None, Some(&mut dst)) }
            .map_err(|e| format!("创建私有 D3D11 保留纹理失败: {e}"))?;
        let dst = dst.ok_or_else(|| "D3D11 保留纹理未返回".to_string())?;
        let src_res: ID3D11Resource = src.cast().map_err(|e| format!("源纹理转资源失败: {e}"))?;
        let dst_res: ID3D11Resource = dst.cast().map_err(|e| format!("目标纹理转资源失败: {e}"))?;
        // SAFETY: 已在入口校验 `ArraySize == 1` 且 `SampleCount == 1`，子资源 0 拷贝安全匹配。
        unsafe {
            ctx.CopySubresourceRegion(&dst_res, 0, 0, 0, 0, &src_res, 0, None);
        }
        Ok(dst)
    }

    fn create_staging(
        device: &ID3D11Device,
        format: DXGI_FORMAT,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D, String> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging = None;
        // SAFETY: 栈上 `desc` 与输出槽 `&mut staging` 均有效。
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging)) }
            .map_err(|e| format!("创建 D3D11 Staging 纹理失败: {e}"))?;
        staging.ok_or_else(|| "D3D11 Staging 纹理未返回".to_string())
    }

    fn read_single_plane(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        tex: &ID3D11Texture2D,
        cols: usize,
        rows: usize,
        bpp: usize,
    ) -> Result<Vec<u8>, String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut desc) };
        if (desc.Width as usize) < cols || (desc.Height as usize) < rows {
            return Err("D3D11 保留平面尺寸小于请求裁切尺寸".to_string());
        }
        let row_bytes = cols
            .checked_mul(bpp)
            .ok_or_else(|| "回读行字节溢出".to_string())?;
        let total = row_bytes
            .checked_mul(rows)
            .ok_or_else(|| "回读平面总字节溢出".to_string())?;
        let staging = create_staging(device, desc.Format, desc.Width, desc.Height)?;
        let src_res: ID3D11Resource = tex.cast().map_err(|e| format!("源纹理转资源失败: {e}"))?;
        let dst_res: ID3D11Resource = staging
            .cast()
            .map_err(|e| format!("Staging 转资源失败: {e}"))?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging` 为 CPU 只读纹理；映射后严格在 `rows <= desc.Height` 与 `row_bytes <= RowPitch`
        // 范围内逐行拷贝，并在任何路径返回前配对 `Unmap`。
        unsafe {
            ctx.CopyResource(&dst_res, &src_res);
            ctx.Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("D3D11 Staging Map 失败: {e}"))?;
            let pitch = mapped.RowPitch as usize;
            if mapped.pData.is_null() || pitch < row_bytes || pitch.checked_mul(rows).is_none() {
                ctx.Unmap(&dst_res, 0);
                return Err("D3D11 Staging 映射指针或步幅无效".to_string());
            }
            let base = mapped.pData as *const u8;
            let mut out = Vec::with_capacity(total);
            for row in 0..rows {
                out.extend_from_slice(std::slice::from_raw_parts(base.add(row * pitch), row_bytes));
            }
            ctx.Unmap(&dst_res, 0);
            Ok(out)
        }
    }

    fn read_nv12_planes(
        device: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        tex: &ID3D11Texture2D,
        w: usize,
        h: usize,
    ) -> Result<(Vec<u8>, Vec<u8>), String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut desc) };
        let th = desc.Height as usize;
        if (desc.Width as usize) < w || th < h || !th.is_multiple_of(2) {
            return Err(format!(
                "D3D11 NV12 保留纹理尺寸非法（{}x{}，需 >= {w}x{h} 且高为偶数）",
                desc.Width, desc.Height
            ));
        }
        let uv_rows = h.div_ceil(2);
        if uv_rows > th / 2 {
            return Err("D3D11 NV12 UV 平面行数超出纹理高度".to_string());
        }
        let uv_row_bytes = w
            .div_ceil(2)
            .checked_mul(2)
            .ok_or_else(|| "NV12 UV 行宽溢出".to_string())?;
        let y_total = w
            .checked_mul(h)
            .ok_or_else(|| "NV12 Y 平面尺寸溢出".to_string())?;
        let uv_total = uv_row_bytes
            .checked_mul(uv_rows)
            .ok_or_else(|| "NV12 UV 平面尺寸溢出".to_string())?;
        let total_rows = th
            .checked_add(uv_rows)
            .ok_or_else(|| "NV12 总行数溢出".to_string())?;

        let staging = create_staging(device, desc.Format, desc.Width, desc.Height)?;
        let src_res: ID3D11Resource = tex.cast().map_err(|e| format!("源纹理转资源失败: {e}"))?;
        let dst_res: ID3D11Resource = staging
            .cast()
            .map_err(|e| format!("Staging 转资源失败: {e}"))?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: NV12 Staging 映射后前 `th` 行为 Y 平面，紧随其后 `th/2` 行为交错 UV 平面，
        // 两者行步幅均为 `RowPitch`；严格校验 `pitch * (th + uv_rows)` 不溢出且 `pitch >= w.max(uv_row_bytes)`，并配对 `Unmap`。
        unsafe {
            ctx.CopyResource(&dst_res, &src_res);
            ctx.Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("D3D11 NV12 Staging Map 失败: {e}"))?;
            let pitch = mapped.RowPitch as usize;
            let uv_offset = pitch.checked_mul(th);
            let total_mapped = pitch.checked_mul(total_rows);
            if mapped.pData.is_null()
                || pitch < w
                || pitch < uv_row_bytes
                || uv_offset.is_none()
                || total_mapped.is_none()
            {
                ctx.Unmap(&dst_res, 0);
                return Err("D3D11 NV12 Staging 映射指针或步幅无效".to_string());
            }
            let base = mapped.pData as *const u8;
            let mut y = Vec::with_capacity(y_total);
            for row in 0..h {
                y.extend_from_slice(std::slice::from_raw_parts(base.add(row * pitch), w));
            }
            let uv_base = base.add(uv_offset.unwrap_or(0));
            let mut uv = Vec::with_capacity(uv_total);
            for row in 0..uv_rows {
                uv.extend_from_slice(std::slice::from_raw_parts(
                    uv_base.add(row * pitch),
                    uv_row_bytes,
                ));
            }
            ctx.Unmap(&dst_res, 0);
            Ok((y, uv))
        }
    }
}
