//! 稀疏更新诊断。成对使用相同采集时间戳、文字与光标，仅改变是否请求恢复 IDR。
//! 不采集桌面，不连接网络，不叠加无损补丁。用 --ignored --nocapture --test-threads=1 运行。
#![cfg(windows)]

#[path = "../../../tests/support/desktop_text.rs"]
mod desktop_text;

use std::sync::Arc;

use desktop_text::{desktop, encode, text_luma, text_psnr, H, W};
use rc_d3d11::{SharedDevice, VENDOR_INTEL, VENDOR_NVIDIA};
use rc_decode::{DecodeOutput, Decoder};
use rc_decode_mf::{MfDecoder, MfDecoderConfig};
use rc_encode::{Codec, Encoder, EncoderConfig};
use rc_encode_nvenc::NvencEncoder;
use rc_encode_vpl::VplEncoder;
use rc_encode_win::GuardedEncoder;
use rc_types::{FrameKind, Resolution, Timestamp};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

const WARMUP: usize = 12;
const FRAMES: usize = 32;

// 光标在测量区外。每个像素的参考值都不变，逐帧比较可以直接量出文字闪动。
fn temporal_rms(prev: &[u8], current: &[u8]) -> f64 {
    assert_eq!(prev.len(), current.len());
    let energy: u64 = prev
        .iter()
        .zip(current)
        .map(|(a, b)| u64::from(a.abs_diff(*b)).pow(2))
        .sum();
    (energy as f64 / current.len() as f64).sqrt()
}

struct Scene {
    image: Vec<u8>,
    blink: [ID3D11Texture2D; 2],
    decode_device: Arc<SharedDevice>,
}

impl Scene {
    fn new(device: &SharedDevice) -> Self {
        let mut image = desktop();
        assert!(image[..W * H].iter().filter(|y| **y < 100).count() > 10_000);
        let blink = [16, 235].map(|value| {
            for y in 960..980 {
                image[y * W + 1700..y * W + 1703].fill(value);
            }
            device
                .create_nv12_texture_with_data(W as u32, H as u32, &image)
                .unwrap()
        });
        Self {
            image,
            blink,
            decode_device: SharedDevice::get().unwrap(),
        }
    }

    fn measure(&self, enc: &mut dyn Encoder, cfg: EncoderConfig, step_us: u32, every: usize) {
        let mut dec = MfDecoder::new_on(
            MfDecoderConfig {
                codec: cfg.codec,
                frame_size: cfg.resolution,
                ..Default::default()
            },
            self.decode_device.clone(),
        )
        .unwrap();
        let mut prev = Vec::new();
        // 保留最后一张预热 P 帧，方便对齐每次 IDR 前后的清晰度变化。
        let mut psnr = Vec::with_capacity(FRAMES - WARMUP + 1);
        let mut peak_rms = 0.0f64;
        let mut subsequent_rms = 0.0f64;
        let mut peak_bytes = 0;
        let mut recovery_count = 0;
        for i in 0..FRAMES {
            let ts = 1_000_000 + i as u32 * step_us;
            let recovery = i >= WARMUP && every != 0 && (i - WARMUP).is_multiple_of(every);
            let idr = i == 0 || recovery;
            let encoded = encode(enc, &self.blink[i % 2], ts, idr);
            assert_eq!(
                encoded.kind,
                if idr { FrameKind::Idr } else { FrameKind::P },
                "frame {i}"
            );
            let DecodeOutput::Frame(decoded) = dec
                .decode(&encoded.data, encoded.kind, Timestamp(ts + 200_000))
                .unwrap()
            else {
                panic!("missing decoded frame {i}")
            };
            let luma = text_luma(&self.decode_device, &decoded);
            if i >= WARMUP - 1 {
                psnr.push(text_psnr(&luma, &self.image));
            }
            if i >= WARMUP {
                recovery_count += usize::from(recovery);
                peak_bytes = peak_bytes.max(encoded.data.len());
                let delta = temporal_rms(&prev, &luma);
                peak_rms = peak_rms.max(delta);
                // 另报去掉第一处 P → IDR 跳变后的峰值，区别持续闪动与一次性变糊。
                if i > WARMUP {
                    subsequent_rms = subsequent_rms.max(delta);
                }
            }
            prev = luma;
        }
        let worst_psnr = psnr[1..].iter().copied().fold(f64::INFINITY, f64::min);
        println!(
            "{:?} fps={} step_us={step_us} idrs={recovery_count} min_text_psnr_db={worst_psnr:.2} \
             peak_delta_y_rms={peak_rms:.3} subsequent_peak={subsequent_rms:.3} peak_bytes={peak_bytes} \
             psnr_from_{}_db={psnr:.2?}",
            cfg.codec, cfg.fps, WARMUP - 1
        );
    }
}

fn compare(vendor: u32, make: impl Fn(Arc<SharedDevice>, EncoderConfig) -> Box<dyn Encoder>) {
    let dev = SharedDevice::create_for_vendor(vendor).unwrap();
    let scene = Scene::new(&dev);
    println!("{}", dev.adapter_info().description);
    for codec in [Codec::H264, Codec::Hevc] {
        for fps in [165, 30] {
            let cfg = EncoderConfig {
                codec,
                resolution: Resolution::new(W as u32, H as u32),
                fps,
                bitrate_bps: 30_000_000,
                ..Default::default()
            };
            // 约 6 fps 与 2 fps 各有不请求恢复的同节拍对照，另测 500 ms 连续恢复。
            for (step, every) in [
                (166_666, 0),
                (166_666, 6),
                (500_000, 0),
                (500_000, 2),
                (500_000, 1),
            ] {
                let mut enc = make(dev.clone(), cfg);
                scene.measure(enc.as_mut(), cfg, step, every);
            }
        }
    }
}

#[test]
#[ignore = "requires NVIDIA NVENC H.264/HEVC and MF decode"]
fn nvenc_text_flicker() {
    compare(VENDOR_NVIDIA, |dev, cfg| {
        Box::new(GuardedEncoder::new(
            NvencEncoder::try_new_with_device(dev, cfg).unwrap(),
            None,
        ))
    });
}

#[test]
#[ignore = "requires Intel oneVPL H.264/HEVC and MF decode"]
fn onevpl_text_flicker() {
    compare(VENDOR_INTEL, |dev, cfg| {
        Box::new(GuardedEncoder::new(
            VplEncoder::new(dev, cfg).unwrap(),
            None,
        ))
    });
}

fn extract_annexb_param_sets(codec: Codec, data: &[u8]) -> Vec<Vec<u8>> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if i + 4 <= data.len() && data[i..i + 4] == [0, 0, 0, 1] {
            starts.push((i, i + 4));
            i += 4;
        } else if data[i..i + 3] == [0, 0, 1] {
            starts.push((i, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (idx, &(_, body_start)) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).map_or(data.len(), |&(s, _)| s);
        if body_start >= end {
            continue;
        }
        let nal = &data[body_start..end];
        let keep = match codec {
            Codec::H264 => matches!(nal[0] & 0x1f, 7 | 8),
            Codec::Hevc => matches!((nal[0] >> 1) & 0x3f, 32..=34),
            Codec::Av1 => false,
        };
        if keep {
            out.push(nal.to_vec());
        }
    }
    out
}

#[test]
#[ignore = "requires NVIDIA NVENC H.264/HEVC and MF decode"]
fn nvenc_sparse_recovery_preserves_parameter_sets_and_bounds_motion_and_weak_net() {
    let dev = SharedDevice::create_for_vendor(VENDOR_NVIDIA).unwrap();
    let scene = Scene::new(&dev);
    println!("{}", dev.adapter_info().description);

    // 1) 1440p@165fps, 30 Mbps：核验 166ms / 500ms 稀疏恢复 IDR 清晰度、峰值及参数集逐字节零变更。
    for codec in [Codec::H264, Codec::Hevc] {
        let cfg = EncoderConfig {
            codec,
            resolution: Resolution::new(W as u32, H as u32),
            fps: 165,
            bitrate_bps: 30_000_000,
            ..Default::default()
        };
        let cap_bytes = match codec {
            Codec::H264 => 160_000,
            Codec::Hevc => 224_000,
            Codec::Av1 => 224_000,
        };
        for (step_us, every) in [(166_666u32, 6usize), (500_000, 2)] {
            let mut enc = GuardedEncoder::new(
                NvencEncoder::try_new_with_device(dev.clone(), cfg).unwrap(),
                None,
            );
            let mut dec = MfDecoder::new_on(
                MfDecoderConfig {
                    codec,
                    frame_size: cfg.resolution,
                    ..Default::default()
                },
                scene.decode_device.clone(),
            )
            .unwrap();
            let mut init_ps: Option<Vec<Vec<u8>>> = None;
            let mut min_psnr = f64::INFINITY;
            let mut peak_bytes = 0usize;
            for i in 0..FRAMES {
                let ts = 1_000_000 + i as u32 * step_us;
                let recovery = i >= WARMUP && (i - WARMUP).is_multiple_of(every);
                let idr = i == 0 || recovery;
                let encoded = encode(&mut enc, &scene.blink[i % 2], ts, idr);
                assert_eq!(
                    encoded.kind,
                    if idr { FrameKind::Idr } else { FrameKind::P }
                );
                if idr {
                    let ps = extract_annexb_param_sets(codec, &encoded.data);
                    assert!(!ps.is_empty(), "{codec:?} IDR 必须内联参数集");
                    if let Some(ref expected) = init_ps {
                        assert_eq!(
                            &ps, expected,
                            "{codec:?} step={step_us} frame={i} 稀疏恢复 IDR 绝不可改写 SPS/VPS/PPS"
                        );
                    } else {
                        init_ps = Some(ps);
                    }
                }
                let DecodeOutput::Frame(decoded) = dec
                    .decode(&encoded.data, encoded.kind, Timestamp(ts + 200_000))
                    .unwrap()
                else {
                    panic!("missing decoded frame {i}")
                };
                if i >= WARMUP {
                    let psnr = text_psnr(&text_luma(&scene.decode_device, &decoded), &scene.image);
                    min_psnr = min_psnr.min(psnr);
                    peak_bytes = peak_bytes.max(encoded.data.len());
                }
            }
            println!(
                "GATE {codec:?} 165fps step={step_us} min_psnr={min_psnr:.2} dB peak_bytes={peak_bytes} param_sets_unchanged=true"
            );
            assert!(
                min_psnr >= 35.0,
                "{codec:?} step={step_us} min_psnr={min_psnr:.2} < 35 dB"
            );
            assert!(
                peak_bytes <= cap_bytes,
                "{codec:?} step={step_us} peak_bytes={peak_bytes} > {cap_bytes}"
            );
        }
    }

    // 2) 弱网 2/4 Mbps 门控 + 稀疏恢复后切入 240 帧 165fps 动态滚屏（核验自动切回单帧 VBV）。
    let mut doc = desktop();
    let scroll: Vec<_> = (0..8)
        .map(|_| {
            doc[..W * H].rotate_left(17 * W);
            dev.create_nv12_texture_with_data(W as u32, H as u32, &doc)
                .unwrap()
        })
        .collect();
    for codec in [Codec::H264, Codec::Hevc] {
        let cfg = EncoderConfig {
            codec,
            resolution: Resolution::new(W as u32, H as u32),
            fps: 165,
            bitrate_bps: 30_000_000,
            ..Default::default()
        };
        let mut enc = GuardedEncoder::new(
            NvencEncoder::try_new_with_device(dev.clone(), cfg).unwrap(),
            None,
        );
        let mut ts = 1_000_000u32;
        encode(&mut enc, &scene.blink[0], ts, true);

        // 先触发一次稀疏恢复进入大 VBV，随后立即切入 240 帧 165fps 滚屏验证单帧 VBV 恢复与码率有界。
        ts = ts.wrapping_add(500_000);
        let sparse_idr = encode(&mut enc, &scene.blink[1], ts, true);
        assert_eq!(sparse_idr.kind, FrameKind::Idr);

        let mut motion_bytes = 0usize;
        let mut motion_peak = 0usize;
        let mut steady_motion_peak = 0usize;
        for i in 0usize..240 {
            ts = ts.wrapping_add(6_060);
            let out = encode(&mut enc, &scroll[(i % 14).abs_diff(7)], ts, false);
            assert_eq!(out.kind, FrameKind::P);
            motion_bytes += out.data.len();
            motion_peak = motion_peak.max(out.data.len());
            if i >= 10 {
                steady_motion_peak = steady_motion_peak.max(out.data.len());
            }
        }
        let motion_secs = 240.0 * 6_060.0 / 1_000_000.0;
        let motion_bps = (motion_bytes as f64 * 8.0 / motion_secs) as u64;
        println!(
            "MOTION {codec:?} 165fps motion_bps={motion_bps} peak_bytes={motion_peak} steady_peak={steady_motion_peak}"
        );
        assert!(
            motion_bps <= 34_000_000,
            "{codec:?} 165fps motion_bps={motion_bps} exceeded budget"
        );
        assert!(
            steady_motion_peak <= 64_000,
            "{codec:?} 165fps steady_motion_peak={steady_motion_peak} exceeded single-frame VBV bound"
        );

        // 弱网 2/4 Mbps 门控：禁用稀疏大 VBV，单帧峰值 <= 64 KB，平均码率严守目标。
        for bps in [2_000_000u32, 4_000_000] {
            enc.set_bitrate_manual(bps).unwrap();
            for (step_us, count, secs) in [(250_000u32, 20usize, 5usize), (1_000_000, 6, 6)] {
                let mut bytes = 0usize;
                let mut peak = 0usize;
                for i in 0..count {
                    ts = ts.wrapping_add(step_us);
                    let len = encode(&mut enc, &scene.blink[(i + 1) % 2], ts, true)
                        .data
                        .len();
                    bytes += len;
                    peak = peak.max(len);
                }
                println!(
                    "WEAK {codec:?} rate={bps} step_ms={} actual_bps={} peak_bytes={peak}",
                    step_us / 1_000,
                    bytes * 8 / secs
                );
                assert!(bytes * 8 <= bps as usize * secs);
                assert!(peak <= 64_000, "{codec:?} rate={bps} weak-net peak={peak}");
            }
        }
    }
}
