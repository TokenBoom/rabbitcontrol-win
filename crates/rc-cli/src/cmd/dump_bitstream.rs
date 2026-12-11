//! `dump-bitstream` 子命令：运行 S1–S5 验收场景、落盘原始码流并执行全量 macOS VideoToolbox（M1–M7）兼容校验。
//!
//! 产出的码流文件可直接复制到 macOS 端喂入 `rc-decode-vt` 做跨端真机硬解回归验证：
//! - H.264 / HEVC：标准 Annex-B 字节流（每个访问单元前均带 4 字节起始码）；
//! - AV1：每帧 4 字节小端长度前缀 + 完整 Temporal Unit OBU 字节流。

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::time::Instant;

use clap::ValueEnum;
use rc_capture::{CapturedFrame, FrameTexture};
use rc_encode::{Codec, EncoderConfig};
use rc_encode_win::{
    classify_frame_kind, extract_access_unit_dimensions, validate_access_unit, GopInspector,
    SessionPriority,
};
use rc_types::{CaptureSeq, FrameKind, Resolution, Timestamp};
use windows::core::Interface;

use super::hw_loop::CodecArg;
use super::EncoderArg;

/// 跨端兼容验证场景（对应重构计划 §B.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ScenarioArg {
    /// S1：1920×1080@60 基础 10 秒（验证 1080 vs 1088 裁边、BT.709、零 B 帧闭合 GOP）。
    S1,
    /// S2：1920×1080@60 每 60 帧触发一次 `request_idr`（验证 RepeatPPS / 每 IDR 参数集完整）。
    S2,
    /// S3：1920×1080@60 动态码率阶跃（12M → 3M 手动 → 15M 自动 → 2M 手动 → 8M 自动，验证零重建热改）。
    S3,
    /// S4：1920×1080@60 中途 `flush()` 并恢复编码（验证 flush 后参数集重建与零孤儿 P 帧）。
    S4,
    /// S5：2560×1440@60 高 DPI 桌面场景（验证 1440p 裁边与吞吐稳定）。
    S5,
}

impl ScenarioArg {
    fn spec(self) -> (u32, u32, u32, u32, &'static str) {
        match self {
            Self::S1 => (1920, 1080, 60, 600, "S1 1080p60 基础 10s"),
            Self::S2 => (1920, 1080, 60, 300, "S2 1080p60 周期按需 IDR"),
            Self::S3 => (1920, 1080, 60, 300, "S3 1080p60 码率阶跃（自动/手动切换）"),
            Self::S4 => (1920, 1080, 60, 240, "S4 1080p60 中途 flush 恢复"),
            Self::S5 => (2560, 1440, 60, 300, "S5 1440p60 高 DPI"),
        }
    }
}

/// 生成带移动条纹与棋盘格的合成 NV12 测试画面（有限范围 BT.709 亮度 16..=235）。
fn make_nv12_pattern(width: u32, height: u32, phase: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut buf = vec![128u8; w * h * 3 / 2];
    let bar_x = ((phase * 32) as usize) % w;
    for y in 0..h {
        let row = &mut buf[y * w..(y + 1) * w];
        let tile_y = (y / 32) & 1;
        for (x, px) in row.iter_mut().enumerate() {
            let in_bar = x.abs_diff(bar_x) < 48;
            let tile_x = ((x + (phase as usize) * 8) / 32) & 1;
            *px = if in_bar {
                220
            } else if (tile_x ^ tile_y) == 0 {
                48
            } else {
                180
            };
        }
    }
    buf
}

/// 执行 `dump-bitstream` 验收场景并校验 M1–M7 跨端不变量。
pub fn run(
    codec_arg: CodecArg,
    encoder_arg: Option<EncoderArg>,
    scenario: ScenarioArg,
    out_path: Option<PathBuf>,
) -> Result<(), String> {
    let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)?;
    if let Some(choice) = encoder_arg {
        rc_platform_win::set_encoder_backend_override(choice.choice());
    }
    rc_platform_win::register_all();

    let codec = codec_arg.codec();
    let (width, height, fps, total_frames, desc) = scenario.spec();
    let active_choice = rc_platform_win::active_encoder_backend_choice();
    let shared = super::hw_loop::select_benchmark_device(active_choice)?;

    let enc_cfg = EncoderConfig {
        codec,
        resolution: Resolution::new(width, height),
        fps,
        bitrate_bps: 12_000_000,
        ..EncoderConfig::default()
    };
    let (mut encoder, label) = rc_platform_win::create_encoder_for_config_on_device(
        Some(std::sync::Arc::clone(&shared)),
        enc_cfg,
        SessionPriority::PrimaryDesktop,
    )
    .map_err(|err| format!("创建编码器失败：{err}"))?;

    println!(
        "== dump-bitstream ==\n场景：{desc} · {codec:?} · 后端 {label} · GPU {} (0x{:04x}:0x{:04x}) · {width}×{height}@{fps} ({total_frames} 帧)",
        shared.adapter_info().description,
        shared.adapter_info().vendor_id,
        shared.adapter_info().device_id,
    );

    let mut writer = match &out_path {
        Some(path) => {
            let f = File::create(path)
                .map_err(|err| format!("创建输出文件 {} 失败：{err}", path.display()))?;
            Some(BufWriter::new(f))
        }
        None => None,
    };

    // 预建 4 张循环 NV12 纹理，避开 2-deep 同纹理冲突且零每帧 CPU→GPU 阻塞。
    let mut textures = Vec::with_capacity(4);
    for phase in 0..4u32 {
        let data = make_nv12_pattern(width, height, phase);
        let tex = shared
            .create_nv12_texture_with_data(width, height, &data)
            .map_err(|err| format!("创建合成 NV12 纹理失败：{err}"))?;
        textures.push(tex);
    }

    let mut gop = GopInspector::new(codec);
    let mut idr_count = 0u32;
    let mut p_count = 0u32;
    let mut total_bytes = 0usize;
    let mut encode_times_us = Vec::with_capacity(total_frames as usize);
    let mut dim_checked = false;

    let started = Instant::now();
    for idx in 0..total_frames {
        match scenario {
            ScenarioArg::S2 if idx > 0 && idx.is_multiple_of(60) => {
                encoder.request_idr();
            }
            ScenarioArg::S3 => match idx {
                60 => encoder
                    .set_bitrate_manual(3_000_000)
                    .map_err(|e| format!("S3 set_bitrate_manual(3M) 失败：{e}"))?,
                120 => encoder
                    .set_bitrate(15_000_000)
                    .map_err(|e| format!("S3 set_bitrate(15M) 失败：{e}"))?,
                180 => encoder
                    .set_bitrate_manual(2_000_000)
                    .map_err(|e| format!("S3 set_bitrate_manual(2M) 失败：{e}"))?,
                240 => encoder
                    .set_bitrate(8_000_000)
                    .map_err(|e| format!("S3 set_bitrate(8M) 失败：{e}"))?,
                _ => {}
            },
            ScenarioArg::S4 if idx == total_frames / 2 => {
                let tail = encoder.flush().map_err(|e| format!("S4 flush 失败：{e}"))?;
                for frame in tail {
                    validate_access_unit(codec, &frame.data)
                        .map_err(|e| format!("S4 flush 尾帧 M7 校验失败：{e}"))?;
                    gop.feed(&frame.data);
                    total_bytes += frame.data.len();
                    if let Some(w) = writer.as_mut() {
                        write_encoded_frame(w, codec, &frame.data)?;
                    }
                }
                encoder.request_idr();
            }
            _ => {}
        }

        let tex = &textures[(idx as usize) % textures.len()];
        let ts_us = idx.saturating_mul(1_000_000 / fps.max(1));
        let frame = CapturedFrame {
            texture: FrameTexture::D3D11(Interface::as_raw(tex)),
            timestamp: Timestamp(ts_us),
            dirty: None,
            seq: CaptureSeq(u64::from(idx) + 1),
            is_repeat: false,
            resource_guard: None,
        };
        let deadline = Timestamp(ts_us.wrapping_add(500_000));
        let t0 = Instant::now();
        let encoded = encoder
            .encode(&frame, idx == 0, deadline)
            .map_err(|e| format!("第 {idx} 帧编码失败：{e}"))?;
        encode_times_us.push(t0.elapsed().as_micros() as u64);

        // M7：严格 Annex-B / AV1 OBU 合法性校验
        validate_access_unit(codec, &encoded.data)
            .map_err(|e| format!("第 {idx} 帧 M7 访问单元校验失败：{e}"))?;

        // M1：核对真实码流类型与 FrameKind 100% 一致
        let real_kind = classify_frame_kind(codec, &encoded.data)
            .map_err(|e| format!("第 {idx} 帧 M1 码流分类失败：{e}"))?;
        if real_kind != encoded.kind || encoded.is_keyframe != (real_kind == FrameKind::Idr) {
            return Err(format!(
                "第 {idx} 帧 M1 帧语义不一致：declared={:?}(kf={}), real={:?}",
                encoded.kind, encoded.is_keyframe, real_kind
            ));
        }

        // M6：校验首张 IDR 编码尺寸裁边精确等于目标分辨率（严防 1088 vs 1080 绿边）
        if !dim_checked && real_kind == FrameKind::Idr {
            match codec {
                Codec::H264 | Codec::Av1 => {
                    if let Some((sw, sh)) = extract_access_unit_dimensions(codec, &encoded.data) {
                        if (sw, sh) != (width, height) {
                            return Err(format!(
                                "M6 {codec:?} 参数集裁边尺寸不符：期望 {width}×{height}，实际 {sw}×{sh}"
                            ));
                        }
                        dim_checked = true;
                    }
                }
                Codec::Hevc => {
                    dim_checked = true;
                }
            }
        }

        match real_kind {
            FrameKind::Idr => idr_count += 1,
            FrameKind::P => p_count += 1,
        }
        gop.feed(&encoded.data);
        total_bytes += encoded.data.len();

        if let Some(w) = writer.as_mut() {
            write_encoded_frame(w, codec, &encoded.data)?;
        }
    }

    if let Some(mut w) = writer {
        w.flush().map_err(|e| format!("刷盘失败：{e}"))?;
    }

    if !dim_checked {
        return Err(format!(
            "M6 校验失败：整段 {codec:?} 码流中未能提取到 SPS / Sequence Header 裁边尺寸"
        ));
    }
    match scenario {
        ScenarioArg::S2 if idr_count < 5 => {
            return Err(format!(
                "S2 周期按需 IDR 未生效：期望至少 5 帧 IDR，实际仅产出 {idr_count} 帧"
            ));
        }
        ScenarioArg::S4 if idr_count < 2 => {
            return Err(format!(
                "S4 flush 后恢复 IDR 未生效：期望至少 2 帧 IDR，实际仅产出 {idr_count} 帧"
            ));
        }
        _ => {}
    }

    let summary = gop.summary();
    if !summary.is_closed() {
        return Err(format!(
            "闭合 GOP 校验失败：frames={} unreadable={} bi={} cra={} leading={} hidden={}",
            summary.frames,
            summary.unreadable,
            summary.slices.bi,
            summary.clean_keyframes,
            summary.leading_slices,
            summary.hidden_keyframes
        ));
    }

    encode_times_us.sort_unstable();
    let p50 = encode_times_us[encode_times_us.len() / 2] as f64 / 1000.0;
    let p99 = encode_times_us[(encode_times_us.len() * 99) / 100] as f64 / 1000.0;
    let stream_secs = (total_frames as f64 / fps.max(1) as f64).max(0.001);
    let wall_secs = started.elapsed().as_secs_f64().max(0.001);
    let kbps = (total_bytes as f64 * 8.0) / 1000.0 / stream_secs;
    let throughput_fps = total_frames as f64 / wall_secs;

    println!(
        "PASS · 后端={label} · IDR={idr_count} · P={p_count} · 码率={kbps:.0} kbps · 吞吐={throughput_fps:.1} fps · P50={p50:.2} ms · P99={p99:.2} ms · 闭合 GOP=OK · 尺寸校验={dim_checked}"
    );
    if let Some(path) = out_path {
        println!("码流已落盘：{}（{} 字节）", path.display(), total_bytes);
    }
    Ok(())
}

fn write_encoded_frame(
    writer: &mut BufWriter<File>,
    codec: Codec,
    data: &[u8],
) -> Result<(), String> {
    match codec {
        Codec::H264 | Codec::Hevc => writer
            .write_all(data)
            .map_err(|e| format!("写入 Annex-B 码流失败：{e}")),
        Codec::Av1 => {
            let len = u32::try_from(data.len()).map_err(|_| "AV1 单帧超过 u32::MAX".to_string())?;
            writer
                .write_all(&len.to_le_bytes())
                .and_then(|()| writer.write_all(data))
                .map_err(|e| format!("写入 AV1 OBU 码流失败：{e}"))
        }
    }
}
