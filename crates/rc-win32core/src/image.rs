//! Windows 图像编解码与系统壁纸读取（基于 WIC `IWICImagingFactory`）。
//!
//! - [`system_wallpaper_path`] 读取当前桌面壁纸文件路径；
//! - [`scale_file_to_jpeg`] 将本地图像文件按保持宽高比缩放到指定框内并编码为 JPEG；
//! - [`decode_image_to_pbgra`] 将内存中的 JPEG/PNG/BMP 字节同步解码为 `32bppPBGRA`，
//!   可直接写入 XAML `WriteableBitmap`，避免 STA UI 线程阻塞在 WinRT 异步解码流上。
//!
//! # Safety
//!
//! 本模块所有 Win32 COM / WIC 调用均在函数作用域内构造 [`WicSession`]（保证线程已初始化
//! COM 套间并严格按 `IStream` / COM 接口生命周期释放），切片读写按系统返回宽高与步幅界定。

#![allow(unsafe_code)]

use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows::core::{Interface, PCWSTR, VARIANT};
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat32bppPBGRA,
    IWICBitmapFrameDecode, IWICBitmapSource, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnLoad,
};
use windows::Win32::System::Com::StructuredStorage::{
    CreateStreamOnHGlobal, GetHGlobalFromStream, IPropertyBag2, PROPBAG2,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    STATFLAG_NONAME, STATSTG,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPI_GETDESKWALLPAPER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};

struct ComScope {
    needs_uninit: bool,
}

impl ComScope {
    fn enter() -> Option<Self> {
        // SAFETY: 进程内仅初始化当前线程 COM 套间；若已以其他套间初始化则复用现有套间。
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            return Some(Self { needs_uninit: true });
        }
        // RPC_E_CHANGED_MODE (0x80010106) 表示已在 STA 线程（例如 UI 主线程）初始化 COM
        const RPC_E_CHANGED_MODE_U32: u32 = 0x8001_0106;
        if hr.0 as u32 == RPC_E_CHANGED_MODE_U32 {
            return Some(Self {
                needs_uninit: false,
            });
        }
        None
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.needs_uninit {
            // SAFETY: 与 `enter` 成功的 `CoInitializeEx` 严格配对。
            unsafe { CoUninitialize() };
        }
    }
}

fn wic_factory() -> Option<IWICImagingFactory> {
    // SAFETY: 调用方已进入有效的 COM 套间；`CLSID_WICImagingFactory` 为系统内置 COM 类。
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }.ok()
}

/// 读取当前 Windows 桌面壁纸源文件路径；纯色背景或未设置时返回 `None`。
pub fn system_wallpaper_path() -> Option<PathBuf> {
    let mut buf = vec![0u16; 1024];
    // SAFETY: 传入有效缓冲区指针及其 UTF-16 字符容量，`SPI_GETDESKWALLPAPER` 写入 NUL 结尾路径。
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETDESKWALLPAPER,
            buf.len() as u32,
            Some(buf.as_mut_ptr().cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    if ok.is_err() {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    if end == 0 {
        return None;
    }
    let path = PathBuf::from(OsString::from(String::from_utf16_lossy(&buf[..end])));
    path.is_file().then_some(path)
}

/// 等比计算落入 `(max_width, max_height)` 内的目标尺寸（不放大原图）。
pub fn fit_within_bounds(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> Option<(u32, u32)> {
    if src_w == 0 || src_h == 0 || max_w == 0 || max_h == 0 {
        return None;
    }
    if src_w <= max_w && src_h <= max_h {
        return Some((src_w, src_h));
    }
    let scale = (f64::from(max_w) / f64::from(src_w)).min(f64::from(max_h) / f64::from(src_h));
    let dst_w = (f64::from(src_w) * scale).round().max(1.0) as u32;
    let dst_h = (f64::from(src_h) * scale).round().max(1.0) as u32;
    Some((dst_w.min(max_w), dst_h.min(max_h)))
}

fn source_to_scaled_jpeg(
    factory: &IWICImagingFactory,
    frame: &IWICBitmapFrameDecode,
    max_w: u32,
    max_h: u32,
    quality: Option<f32>,
) -> Option<Vec<u8>> {
    let (mut src_w, mut src_h) = (0u32, 0u32);
    // SAFETY: 输出指针指向有效局部变量。
    unsafe { frame.GetSize(&mut src_w, &mut src_h) }.ok()?;
    let (dst_w, dst_h) = fit_within_bounds(src_w, src_h, max_w, max_h)?;

    let scaler = unsafe { factory.CreateBitmapScaler() }.ok()?;
    // SAFETY: `frame` 实现 `IWICBitmapSource`，Fant 插值缩放质量平滑且无副作用。
    unsafe {
        scaler.Initialize(
            &frame.cast::<IWICBitmapSource>().ok()?,
            dst_w,
            dst_h,
            WICBitmapInterpolationModeFant,
        )
    }
    .ok()?;

    // SAFETY: 由系统分配并托管底层 `HGLOBAL`，最后随 `IStream` 一并释放。
    let stream = unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) }.ok()?;
    let encoder =
        unsafe { factory.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null()) }.ok()?;
    unsafe {
        encoder.Initialize(
            &stream,
            windows::Win32::Graphics::Imaging::WICBitmapEncoderNoCache,
        )
    }
    .ok()?;

    let mut frame_encode = None;
    let mut prop_bag: Option<IPropertyBag2> = None;
    let prop_bag_ptr = if quality.is_some() {
        &mut prop_bag as *mut Option<IPropertyBag2>
    } else {
        std::ptr::null_mut()
    };
    unsafe { encoder.CreateNewFrame(&mut frame_encode, prop_bag_ptr) }.ok()?;
    let frame_encode = frame_encode?;
    if let (Some(q), Some(bag)) = (quality, prop_bag.as_ref()) {
        let mut name: Vec<u16> = "ImageQuality"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let prop = PROPBAG2 {
            pstrName: windows::core::PWSTR(name.as_mut_ptr()),
            ..Default::default()
        };
        let value = VARIANT::from(q.clamp(0.1, 1.0));
        // SAFETY: `prop` 指向有效 UTF-16 属性名，`value` 为 VT_R4 浮点质量，调用返回后即可安全释放。
        let _ = unsafe { bag.Write(1, &prop, &value) };
        unsafe { frame_encode.Initialize(bag) }.ok()?;
    } else {
        unsafe { frame_encode.Initialize(None) }.ok()?;
    }
    unsafe { frame_encode.SetSize(dst_w, dst_h) }.ok()?;
    let scaled_source: IWICBitmapSource = scaler.cast().ok()?;
    unsafe { frame_encode.WriteSource(&scaled_source, std::ptr::null()) }.ok()?;
    unsafe { frame_encode.Commit() }.ok()?;
    unsafe { encoder.Commit() }.ok()?;

    let mut stat = STATSTG::default();
    unsafe { stream.Stat(&mut stat, STATFLAG_NONAME) }.ok()?;
    let len = usize::try_from(stat.cbSize).ok()?;
    if len == 0 {
        return None;
    }
    let hglobal = unsafe { GetHGlobalFromStream(&stream) }.ok()?;
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `GlobalLock` 在成功时锁定不少于 `stat.cbSize` 字节的缓冲区。
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len).to_vec() };
    let _ = unsafe { GlobalUnlock(hglobal) };
    Some(bytes)
}

/// 将指定本地图像文件等比缩放到 `(max_w, max_h)` 内并编码为 JPEG 字节。
pub fn scale_file_to_jpeg(path: &Path, max_w: u32, max_h: u32) -> Option<Vec<u8>> {
    if max_w == 0 || max_h == 0 || !path.is_file() {
        return None;
    }
    let _com = ComScope::enter()?;
    let factory = wic_factory()?;
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` 为 NUL 结尾 UTF-16 文件路径，只读解码。
    let decoder = unsafe {
        factory.CreateDecoderFromFilename(
            PCWSTR(wide.as_ptr()),
            None,
            windows::Win32::Foundation::GENERIC_READ,
            WICDecodeMetadataCacheOnLoad,
        )
    }
    .ok()?;
    let frame = unsafe { decoder.GetFrame(0) }.ok()?;
    source_to_scaled_jpeg(&factory, &frame, max_w, max_h, None)
}

/// 将本地图像文件等比缩放并按质量/尺寸梯度压缩为严格不超过 `max_bytes` 字节的 JPEG。
///
/// 对齐 macOS `compressImageFileToDataUrl`（1280×720 起始，质量 `0.78 -> 0.28` 递减；若高熵图仍超限则再降
/// 分辨率档位重试），确保 Base64 封装进 `DisplayControlMsg::SetPrivacyMode` 后永不超 256 KiB 控制帧上限。
pub fn scale_file_to_bounded_jpeg(
    path: &Path,
    max_w: u32,
    max_h: u32,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    if max_w == 0 || max_h == 0 || max_bytes == 0 || !path.is_file() {
        return None;
    }
    let _com = ComScope::enter()?;
    let factory = wic_factory()?;
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `wide` 为 NUL 结尾 UTF-16 文件路径，只读解码。
    let decoder = unsafe {
        factory.CreateDecoderFromFilename(
            PCWSTR(wide.as_ptr()),
            None,
            windows::Win32::Foundation::GENERIC_READ,
            WICDecodeMetadataCacheOnLoad,
        )
    }
    .ok()?;
    let frame = unsafe { decoder.GetFrame(0) }.ok()?;

    const QUALITIES: [f32; 6] = [0.78, 0.68, 0.58, 0.48, 0.38, 0.28];
    let dim_tiers = [
        (max_w, max_h),
        ((max_w * 3 / 4).max(320), (max_h * 3 / 4).max(180)),
        ((max_w / 2).max(320), (max_h / 2).max(180)),
    ];
    for &(tw, th) in &dim_tiers {
        for &q in &QUALITIES {
            if let Some(jpeg) = source_to_scaled_jpeg(&factory, &frame, tw, th, Some(q)) {
                if jpeg.len() <= max_bytes {
                    return Some(jpeg);
                }
            }
        }
    }
    None
}

/// 将内存图像字节（JPEG/PNG/BMP 等）同步解码为预乘 `32bppPBGRA` 像素。
pub fn decode_image_to_pbgra(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if bytes.is_empty() || bytes.len() > u32::MAX as usize {
        return None;
    }
    let _com = ComScope::enter()?;
    let factory = wic_factory()?;
    let wic_stream = unsafe { factory.CreateStream() }.ok()?;
    // SAFETY: `wic_stream` 只读借用 `bytes` 完成解码并立即在同一函数末尾释放。
    unsafe {
        wic_stream.InitializeFromMemory(bytes).ok()?;
    }
    let decoder = unsafe {
        factory.CreateDecoderFromStream(&wic_stream, std::ptr::null(), WICDecodeMetadataCacheOnLoad)
    }
    .ok()?;
    let frame = unsafe { decoder.GetFrame(0) }.ok()?;
    let (mut w, mut h) = (0u32, 0u32);
    unsafe { frame.GetSize(&mut w, &mut h) }.ok()?;
    if w == 0 || h == 0 || w > 8192 || h > 8192 {
        return None;
    }
    let converter = unsafe { factory.CreateFormatConverter() }.ok()?;
    let src: IWICBitmapSource = frame.cast().ok()?;
    // SAFETY: 转换为 `GUID_WICPixelFormat32bppPBGRA`，与 XAML `WriteableBitmap` 内存布局一致。
    unsafe {
        converter.Initialize(
            &src,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
    }
    .ok()?;
    let stride = w.checked_mul(4)?;
    let total = usize::try_from(stride.checked_mul(h)?).ok()?;
    let mut out = vec![0u8; total];
    let converted: IWICBitmapSource = converter.cast().ok()?;
    // SAFETY: `out` 长度严格等于 `stride * h`，覆盖整张图像。
    unsafe { converted.CopyPixels(std::ptr::null(), stride, &mut out) }.ok()?;
    Some((w, h, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_fit_preserves_aspect_without_upscaling() {
        assert_eq!(fit_within_bounds(320, 180, 640, 400), Some((320, 180)));
        assert_eq!(fit_within_bounds(1920, 1080, 640, 400), Some((640, 360)));
        assert_eq!(fit_within_bounds(1000, 2000, 640, 400), Some((200, 400)));
        assert_eq!(fit_within_bounds(0, 100, 640, 400), None);
    }

    #[test]
    fn decode_image_rejects_empty_or_garbage_bytes() {
        assert!(decode_image_to_pbgra(&[]).is_none());
        assert!(decode_image_to_pbgra(b"not-an-image").is_none());
    }

    #[test]
    fn bmp_roundtrip_decodes_to_premultiplied_bgra() {
        // 最小 2x1 32bpp BI_RGB BMP 文件头 + 像素（蓝 + 红）
        let mut bmp = Vec::new();
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&(54u32 + 8).to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&1i32.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&32u16.to_le_bytes());
        bmp.extend_from_slice(&[0u8; 24]);
        bmp.extend_from_slice(&[255, 0, 0, 255, 0, 0, 255, 255]);

        let (w, h, px) = decode_image_to_pbgra(&bmp).expect("应成功解码最小 BMP");
        assert_eq!((w, h), (2, 1));
        assert_eq!(px, vec![255, 0, 0, 255, 0, 0, 255, 255]);
    }
}
