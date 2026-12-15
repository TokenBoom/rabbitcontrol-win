//! 真机回归：用生产包装 `GuardedEncoder<VplEncoder>` 编码、MF 解码 1440p 中文文档，
//! 验证稀疏更新间的恢复关键帧清晰度、跨端码流卫兵兼容性、弱网 2/4 Mbps 门控及持续滚动码率。
//!
//! 交叉构建：
//! `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc cargo test --release --target x86_64-pc-windows-gnu -p rc-encode-vpl --test desktop_idr --no-run`
//! 在 Windows 测试机上运行生成的测试程序，参数为 `--ignored --test-threads=1 --nocapture`。
#![cfg(windows)]

#[path = "../../../tests/support/desktop_text.rs"]
mod desktop_text;
use desktop_text::{desktop, encode, text_luma, text_psnr, H, W};
use rc_d3d11::{SharedDevice, VENDOR_INTEL};
use rc_decode::{DecodeOutput, Decoder};
use rc_decode_mf::{MfDecoder, MfDecoderConfig};
use rc_encode::{Codec, Encoder, EncoderConfig};
use rc_encode_vpl::VplEncoder;
use rc_encode_win::GuardedEncoder;
use rc_types::{FrameKind, Resolution, Timestamp};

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

fn sparse_desktop(codec: Codec) {
    let dev = SharedDevice::create_for_vendor(VENDOR_INTEL).unwrap();
    println!("{}", dev.adapter_info().description);
    let mut enc = guarded_encoder(&dev, codec);
    let out_dev = SharedDevice::get().unwrap();
    let mut dec = MfDecoder::new_on(
        MfDecoderConfig {
            codec,
            frame_size: Resolution::new(W as u32, H as u32),
            ..Default::default()
        },
        out_dev.clone(),
    )
    .unwrap();
    println!("{:?}", dec.info());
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
        let psnr = text_psnr(&text_luma(&out_dev, &decoded), &image);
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
