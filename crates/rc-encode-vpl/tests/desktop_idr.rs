//! 真机回归：用生产包装 `GuardedEncoder<VplEncoder>` 编码、MF 解码 1440p 中文文档，
//! 验证稀疏更新间的恢复关键帧清晰度、跨端码流卫兵兼容性、弱网 2/4 Mbps 门控及持续滚动码率。
//!
//! 交叉构建：
//! `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc cargo test --release --target x86_64-pc-windows-gnu -p rc-encode-vpl --test desktop_idr --no-run`
//! 在 Windows 测试机上运行生成的测试程序，参数为 `--ignored --test-threads=1 --nocapture`。
#![cfg(windows)]

use rc_capture::{CapturedFrame, FrameTexture};
use rc_d3d11::{SharedDevice, VENDOR_INTEL};
use rc_decode::{DecodeOutput, Decoder};
use rc_decode_mf::{MfDecoder, MfDecoderConfig};
use rc_encode::{Codec, EncodedFrame, Encoder, EncoderConfig};
use rc_encode_vpl::VplEncoder;
use rc_encode_win::GuardedEncoder;
use rc_types::{CaptureSeq, FrameKind, Resolution, Timestamp};
use windows::core::{w, Interface};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Gdi::*;

const W: usize = 2560;
const H: usize = 1440;

/// 只画内存位图，不采集真实桌面。使用本 crate 自持中文样文，无跨 crate 路径耦合。
fn desktop() -> Vec<u8> {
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
        for (i, line) in include_str!("content/sample_doc.txt").lines().enumerate() {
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
fn text_psnr(dev: &SharedDevice, frame: &rc_decode::DecodedFrame, reference: &[u8]) -> f64 {
    assert_eq!((frame.width, frame.height), (W as u32, H as u32));
    let FrameTexture::D3D11(raw) = frame.texture else {
        panic!("expected D3D11")
    };
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    let mut staging = None;
    let ctx = dev.context();
    let mut squared = 0u64;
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
            let actual = std::slice::from_raw_parts(ptr, 800);
            for (a, b) in actual.iter().zip(&reference[row * W + 180..]) {
                squared += u64::from(a.abs_diff(*b)).pow(2);
            }
        }
        ctx.Unmap(&dst, 0);
    }
    10.0 * (255.0 * 255.0 * 800.0 * 900.0 / squared as f64).log10()
}

fn guarded_encoder(dev: &std::sync::Arc<SharedDevice>, codec: Codec) -> GuardedEncoder<VplEncoder> {
    let cfg = EncoderConfig {
        codec,
        resolution: Resolution::new(W as u32, H as u32),
        fps: 120,
        bitrate_bps: 14_000_000,
        ..Default::default()
    };
    GuardedEncoder::new(VplEncoder::new(dev.clone(), cfg).unwrap(), None)
}

fn encode(
    enc: &mut GuardedEncoder<VplEncoder>,
    tex: &ID3D11Texture2D,
    us: u32,
    idr: bool,
) -> EncodedFrame {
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

fn sparse_desktop(codec: Codec) {
    let dev = SharedDevice::create_for_vendor(VENDOR_INTEL).unwrap();
    println!("{}", dev.adapter_info().description);
    let mut enc = guarded_encoder(&dev, codec);
    let mut dec = MfDecoder::new(MfDecoderConfig {
        codec,
        frame_size: Resolution::new(W as u32, H as u32),
        ..Default::default()
    })
    .unwrap();
    println!("{:?}", dec.info());
    let out_dev = SharedDevice::get().unwrap();
    let mut image = desktop();
    assert!(image[..W * H].iter().filter(|y| **y < 100).count() > 10_000);
    let mut min = f64::INFINITY;
    let mut max_bytes = 0;
    let max_cap = match codec {
        Codec::Hevc => 224_000,
        Codec::H264 => 160_000,
        Codec::Av1 => 224_000,
    };
    // 先让参考帧收敛，再每秒请求一次 IDR，同时核验 GuardedEncoder 下 IDR 及紧随 P 帧零拦截。
    for i in 0..32u32 {
        for y in 960..980 {
            image[y * W + 1700..y * W + 1703].fill(if i % 2 == 0 { 16 } else { 235 });
        }
        let tex = dev
            .create_nv12_texture_with_data(W as u32, H as u32, &image)
            .unwrap();
        let ts = 1_000_000 + i * 500_000;
        let idr = i == 0 || i >= 12 && i % 2 == 0;
        let encoded = encode(&mut enc, &tex, ts, idr);
        let DecodeOutput::Frame(decoded) = dec
            .decode(&encoded.data, encoded.kind, Timestamp(ts + 200_000))
            .unwrap()
        else {
            panic!("missing output {i}")
        };
        let psnr = text_psnr(&out_dev, &decoded, &image);
        max_bytes = max_bytes.max(encoded.data.len());
        if idr {
            println!("{i:02} IDR bytes={} text={psnr:.2} dB", encoded.data.len());
            if i >= 12 {
                min = min.min(psnr);
            }
        } else {
            assert_eq!(encoded.kind, FrameKind::P);
        }
    }
    println!("{codec:?} recovery_min={min:.2} dB peak_bytes={max_bytes}");
    assert!(min >= 35.0, "minimum IDR text PSNR {min:.2} dB");
    assert!(
        max_bytes <= max_cap,
        "sparse desktop burst {max_bytes} > {max_cap}"
    );
}

#[test]
#[ignore = "requires Intel oneVPL HEVC encode and MF HEVC decode"]
fn hevc_desktop_text_survives_recovery_idrs() {
    sparse_desktop(Codec::Hevc);
}

#[test]
#[ignore = "requires Intel oneVPL H.264 encode and MF H.264 decode"]
fn avc_desktop_text_survives_recovery_idrs() {
    sparse_desktop(Codec::H264);
}

#[test]
#[ignore = "requires Intel oneVPL hardware"]
fn rate_cuts_and_continuous_motion_stay_bounded() {
    let dev = SharedDevice::create_for_vendor(VENDOR_INTEL).unwrap();
    let mut doc = desktop();
    let mut make_tex = |value| {
        for y in 960..980 {
            doc[y * W + 1700..y * W + 1703].fill(value);
        }
        dev.create_nv12_texture_with_data(W as u32, H as u32, &doc)
            .unwrap()
    };
    let blink = [make_tex(16), make_tex(235)];
    // 文档每帧滚动 17px，滚过 7 帧后反向。
    let scroll: Vec<_> = (0..8)
        .map(|_| {
            doc[..W * H].rotate_left(17 * W);
            dev.create_nv12_texture_with_data(W as u32, H as u32, &doc)
                .unwrap()
        })
        .collect();
    for codec in [Codec::Hevc, Codec::H264] {
        let mut enc = guarded_encoder(&dev, codec);
        let mut ts = 1_000_000u32;
        encode(&mut enc, &blink[0], ts, true);
        // 建连时 14 Mbps，降到 2 / 4 Mbps 后分别测试 250ms 与 1000ms 两种关键帧节拍，
        // 确保弱网门控在长间隔下也能守住目标码率与单帧突发上限。
        for bps in [2_000_000u32, 4_000_000] {
            enc.set_bitrate_manual(bps).unwrap();
            for (step_us, count, secs) in [(250_000u32, 20usize, 5usize), (1_000_000, 6, 6)] {
                let mut bytes = 0;
                let mut peak = 0;
                for i in 0..count {
                    ts = ts.wrapping_add(step_us);
                    let len = encode(&mut enc, &blink[(i + 1) % 2], ts, true).data.len();
                    bytes += len;
                    peak = peak.max(len);
                }
                println!(
                    "{codec:?} rate={bps} step_ms={} actual_bps={} peak_bytes={peak}",
                    step_us / 1_000,
                    bytes * 8 / secs
                );
                assert!(bytes * 8 <= bps as usize * secs);
                // 弱网门控开启后单帧不得把 14 Mbps 初始 VBV 砸进低码率链路。
                assert!(
                    peak <= 64_000,
                    "{codec:?} rate={bps} step_ms={} peak_bytes={peak} exceeded weak-net cap",
                    step_us / 1_000
                );
            }
        }
        enc.set_bitrate_manual(14_000_000).unwrap();
        // 两秒逻辑时间内提交 240 幅文档滚动，允许初始 VBV 的一次性余量。
        let vbv_headroom = match codec {
            Codec::Hevc => 224_000,
            Codec::H264 => 160_000,
            Codec::Av1 => 224_000,
        };
        let mut bytes = 0;
        let mut peak = 0;
        for i in 0usize..240 {
            ts = ts.wrapping_add(8_333);
            let out = encode(&mut enc, &scroll[(i % 14).abs_diff(7)], ts, i == 0);
            if i > 0 {
                assert_eq!(out.kind, FrameKind::P);
            }
            bytes += out.data.len();
            peak = peak.max(out.data.len());
        }
        println!("{codec:?} motion_bps={} peak_bytes={peak}", bytes * 8 / 2);
        assert!(bytes <= 14_000_000 * 2 / 8 + vbv_headroom);
    }
}
