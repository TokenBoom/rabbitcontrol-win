//! Windows 编码器硬件测试共用的内存文档、同步编码与文字区亮度读回。
use rc_capture::{CapturedFrame, FrameTexture};
use rc_d3d11::SharedDevice;
use rc_encode::{EncodedFrame, Encoder};
use rc_types::{CaptureSeq, FrameKind, Timestamp};
use windows::core::{w, Interface};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Gdi::*;

pub const W: usize = 2560;
pub const H: usize = 1440;

/// 只画内存位图，不采集真实桌面。
pub fn desktop() -> Vec<u8> {
    let mut nv12 = vec![128; W * H * 3 / 2];
    let mut bits = std::ptr::null_mut();
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: W as i32,
            biHeight: -(H as i32),
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: 32bpp 顶向下 DIB，写入后先同步 GDI 再读，恢复选择后释放句柄。
    unsafe {
        let dc = CreateCompatibleDC(None);
        assert!(!dc.is_invalid());
        let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
        assert!(!bits.is_null());
        let font = CreateFontW(
            -17,
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            1,
            0,
            0,
            4,
            0,
            w!("Microsoft YaHei UI"),
        );
        assert!(!font.is_invalid());
        let old_bmp = SelectObject(dc, bmp);
        let old_font = SelectObject(dc, font);
        assert!(PatBlt(dc, 0, 0, W as i32, H as i32, WHITENESS).as_bool());
        for (i, line) in include_str!("sample_doc.txt").lines().enumerate() {
            let units: Vec<_> = line.encode_utf16().collect();
            assert!(TextOutW(dc, 180, 150 + i as i32 * 32, &units).as_bool());
        }
        assert!(GdiFlush().as_bool());
        let rgb = std::slice::from_raw_parts(bits.cast::<u8>(), W * H * 4);
        for (y, px) in nv12.iter_mut().zip(rgb.as_chunks::<4>().0) {
            *y = 16 + (u16::from(px[1]) * 219 / 255) as u8;
        }
        SelectObject(dc, old_font);
        SelectObject(dc, old_bmp);
        let _ = DeleteObject(font);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(dc);
    }
    nv12
}

/// 只算文字区，避免全屏白底抬高 PSNR。
pub fn text_luma(dev: &SharedDevice, frame: &rc_decode::DecodedFrame) -> Vec<u8> {
    assert_eq!((frame.width, frame.height), (W as u32, H as u32));
    let FrameTexture::D3D11(raw) = frame.texture else {
        panic!("expected D3D11")
    };
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    let mut staging = None;
    let ctx = dev.context();
    let mut luma = Vec::with_capacity(800 * 900);
    // SAFETY: 解码器持有纹理直到下次解码。只在 Map / Unmap 间读取 NV12 的可见 Y 区。
    unsafe {
        let src = ID3D11Texture2D::from_raw_borrowed(&raw).unwrap();
        src.GetDesc(&mut desc);
        assert!(desc.Width >= W as u32 && desc.Height >= H as u32);
        assert_eq!(
            desc.Format,
            windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12
        );
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.BindFlags = 0;
        desc.MiscFlags = 0;
        dev.device()
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .unwrap();
        let dst = staging.unwrap();
        ctx.CopyResource(&dst, src);
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&dst, 0, D3D11_MAP_READ, 0, Some(&mut map)).unwrap();
        assert!(!map.pData.is_null() && map.RowPitch as usize >= W);
        for row in 150..1050 {
            let ptr = map
                .pData
                .cast::<u8>()
                .add(row * map.RowPitch as usize + 180);
            luma.extend_from_slice(std::slice::from_raw_parts(ptr, 800));
        }
        ctx.Unmap(&dst, 0);
    }
    luma
}

pub fn text_psnr(luma: &[u8], reference: &[u8]) -> f64 {
    assert_eq!(luma.len(), 800 * 900);
    let original = (150..1050).flat_map(|y| &reference[y * W + 180..y * W + 980]);
    let squared: u64 = luma
        .iter()
        .zip(original)
        .map(|(a, b)| u64::from(a.abs_diff(*b)).pow(2))
        .sum();
    10.0 * (255.0 * 255.0 * luma.len() as f64 / squared as f64).log10()
}

pub fn encode(enc: &mut dyn Encoder, tex: &ID3D11Texture2D, us: u32, idr: bool) -> EncodedFrame {
    let frame = CapturedFrame {
        texture: FrameTexture::D3D11(tex.as_raw()),
        timestamp: Timestamp(us),
        dirty: None,
        seq: CaptureSeq(u64::from(us)),
        is_repeat: false,
        resource_guard: None,
    };
    let output = enc
        .encode(&frame, idr, Timestamp(us.wrapping_add(200_000)))
        .unwrap();
    assert!(!output.data.is_empty());
    if idr {
        assert_eq!(output.kind, FrameKind::Idr);
    }
    output
}
