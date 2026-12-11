//! `hw-loop` 子命令：合成帧 → MF 编码 → MF 解码 → 读回校验，单独验证编解码链路。
//!
//! 不经过采集，所以锁屏 / 熄屏时也能跑。被控端「有画面但对方看不到」时用它区分
//! 「编解码器本身坏了」与「采集没出帧 / 传输有问题」：
//!
//! ```text
//! rc-cli hw-loop --width 1920 --height 1080 --fps 30 --seconds 3
//! rc-cli hw-loop --codec hevc --tier hardware     # 只测 HEVC 硬件档
//! rc-cli hw-loop --codec h264 --tier software     # 只测 H.264 软件档
//! ```
//!
//! 合成帧是一张张只有亮度变化的灰阶图（16 → 235 扫描，色度中性），每帧编完立刻解码，
//! 再把中心像素读回来和源值比对。跑到一半会向编码器要一个关键帧，验证「按需 IDR」
//! 真的生效（丢包后的恢复靠它）。
//!
//! 除了墙钟耗时还报 CPU 时间：走显卡的编解码 CPU 时间远小于墙钟时间，一眼能看出
//! 这一档是不是真的在硬件上跑。

use std::time::{Duration, Instant};

use clap::ValueEnum;
use rc_decode::{DecodeOutput, Decoder};
use rc_encode::{Codec, EncodedFrame, Encoder, EncoderConfig};
use rc_types::{FrameKind, Resolution, Timestamp};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Resource, ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

/// 码流类型（命令行用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CodecArg {
    /// H.264
    H264,
    /// HEVC（H.265）
    Hevc,
    /// AV1
    Av1,
}

impl CodecArg {
    pub(super) fn codec(self) -> Codec {
        match self {
            Self::H264 => Codec::H264,
            Self::Hevc => Codec::Hevc,
            Self::Av1 => Codec::Av1,
        }
    }
}

/// 编码档（命令行用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TierArg {
    /// 硬件在前、软件兜底（会话里的选法）
    Auto,
    /// 只要硬件编码器
    Hardware,
    /// 只要软件编码器
    Software,
}

impl TierArg {
    fn tier(self) -> rc_encode_mf::EncoderTier {
        match self {
            Self::Auto => rc_encode_mf::EncoderTier::Auto,
            Self::Hardware => rc_encode_mf::EncoderTier::Hardware,
            Self::Software => rc_encode_mf::EncoderTier::Software,
        }
    }
}

/// 解码后亮度与合成值的允许误差（有损编码 + 有限范围量化）。
const LUMA_TOLERANCE: i32 = 8;
/// 中性色度（U = V = 128）的允许误差。
const CHROMA_TOLERANCE: i32 = 6;
/// 单帧编 / 解码的超时预算。
const FRAME_DEADLINE_US: u32 = 2_000_000;

/// `hw-loop` 运行参数。
pub struct HwLoopOpts {
    /// 分辨率宽。
    pub width: u32,
    /// 分辨率高。
    pub height: u32,
    /// 帧率。
    pub fps: u32,
    /// 时长（秒）。
    pub seconds: u64,
    /// 码流类型。
    pub codec: CodecArg,
    /// 编码档。
    pub tier: TierArg,
    /// 可选编码后端覆盖。
    pub encoder: Option<super::EncoderArg>,
    /// 是否使用每帧换相的棋盘纹理。
    pub texture: bool,
}

/// 按命令行显式指定的后端选择匹配厂商的硬件 D3D11 设备（供双显卡笔记本实机基准复用）。
pub(super) fn select_benchmark_device(
    choice: rc_encode_win::EncoderBackendChoice,
) -> Result<std::sync::Arc<rc_d3d11::SharedDevice>, String> {
    let primary =
        rc_d3d11::SharedDevice::get().map_err(|err| format!("共享 D3D11 设备不可用：{err}"))?;
    let target_vendor = match choice {
        rc_encode_win::EncoderBackendChoice::Nvenc => Some(rc_d3d11::VENDOR_NVIDIA),
        rc_encode_win::EncoderBackendChoice::Vpl => Some(rc_d3d11::VENDOR_INTEL),
        rc_encode_win::EncoderBackendChoice::Amf => Some(rc_d3d11::VENDOR_AMD),
        rc_encode_win::EncoderBackendChoice::Auto
        | rc_encode_win::EncoderBackendChoice::MediaFoundation => None,
    };
    if let Some(vendor) = target_vendor {
        if primary.adapter_info().vendor_id != vendor {
            if let Ok(vendor_dev) = rc_d3d11::SharedDevice::create_for_vendor(vendor) {
                return Ok(vendor_dev);
            }
        }
    }
    Ok(primary)
}

/// 运行编解码回环。全部帧解码成功、亮度色度都对得上、中途要的关键帧真的来了，才算通过。
pub fn run(opts: HwLoopOpts) -> Result<(), String> {
    let HwLoopOpts {
        width,
        height,
        fps,
        seconds,
        codec,
        tier,
        encoder: encoder_arg,
        texture,
    } = opts;
    let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)?;
    if let Some(choice) = encoder_arg {
        rc_platform_win::set_encoder_backend_override(choice.choice());
    }
    rc_platform_win::register_all();
    // 仅在 Auto / MF 路径下预先探测能力（供 MF 突发上限方案使用）；显式原厂后端压测免跑 15s 全量探测。
    let active_choice = rc_platform_win::active_encoder_backend_choice();
    if matches!(
        active_choice,
        rc_encode_win::EncoderBackendChoice::Auto
            | rc_encode_win::EncoderBackendChoice::MediaFoundation
    ) {
        let _ = rc_platform_win::media_caps::probed_or_probe();
    }
    let decode_shared =
        rc_d3d11::SharedDevice::get().map_err(|err| format!("共享 D3D11 设备不可用：{err}"))?;
    let shared = select_benchmark_device(active_choice)?;
    let frames = (fps * seconds as u32).clamp(2, 600);
    println!(
        "== 编解码回环 ==\n{width}x{height} @ {fps} fps · {frames} 帧 · {:?} 8 Mbps · 编码档 {tier:?} · 后端偏好 {:?} · GPU {} (0x{:04x}:0x{:04x}) · {}",
        codec.codec(),
        active_choice,
        shared.adapter_info().description,
        shared.adapter_info().vendor_id,
        shared.adapter_info().device_id,
        if texture {
            "合成棋盘纹理帧（每帧换相，编解码都有活干）"
        } else {
            "合成灰阶帧"
        }
    );

    let enc_cfg = EncoderConfig {
        codec: codec.codec(),
        resolution: Resolution::new(width, height),
        fps,
        bitrate_bps: 8_000_000,
        ..EncoderConfig::default()
    };
    let (mut encoder, encoder_label): (Box<dyn Encoder>, &'static str) = match tier {
        TierArg::Software => {
            let enc = rc_encode_mf::MfEncoder::with_tier(enc_cfg, tier.tier())
                .map_err(|err| format!("软件编码器创建失败：{err}"))?;
            (
                Box::new(rc_encode_win::GuardedEncoder::new(enc, None)),
                "mediafoundation-sw",
            )
        }
        TierArg::Auto | TierArg::Hardware => {
            let (enc, label) = rc_platform_win::create_encoder_for_config_on_device(
                Some(std::sync::Arc::clone(&shared)),
                enc_cfg,
                rc_encode_win::SessionPriority::PrimaryDesktop,
            )
            .map_err(|err| format!("编码器创建失败：{err}"))?;
            if tier == TierArg::Hardware && label == "mediafoundation-sw" {
                return Err("指定了 --tier hardware，但当前仅创建出软件编码器".to_string());
            }
            (enc, label)
        }
    };
    let mut decoder = rc_decode_mf::new_decoder(rc_decode_mf::MfDecoderConfig {
        codec: codec.codec(),
        frame_size: Resolution::new(width, height),
        ..rc_decode_mf::MfDecoderConfig::default()
    })
    .map_err(|err| format!("解码器创建失败：{err}"))?;
    let enc_caps = encoder.capabilities();
    println!(
        "编码：{encoder_label}（{}，最大 {}×{}，流水线={}）",
        if enc_caps.hardware {
            "硬件"
        } else {
            "软件"
        },
        enc_caps.max_resolution.width,
        enc_caps.max_resolution.height,
        encoder.supports_pipelined_encode(),
    );
    println!(
        "解码：{}（注册表里标的是{}）",
        decoder.info().mft,
        if decoder.info().hardware {
            "硬件"
        } else {
            "软件"
        }
    );

    // 合成帧源：一张 NV12 纹理，CPU 侧填好灰阶后整帧上传
    let source = shared
        .create_nv12_texture(width, height)
        .map_err(|err| format!("创建合成帧纹理失败：{err}"))?;
    let source_resource: ID3D11Resource = source
        .cast()
        .map_err(|err| format!("合成帧纹理转资源失败：{err}"))?;
    let context = shared.context();
    let mut pixels = Pixels::default();

    // 跑到一半要一个关键帧
    let idr_at = frames / 2;
    let mut stats = Stats::default();
    let mut gop = rc_encode_mf::GopInspector::new(codec.codec());
    let started = Instant::now();
    for index in 0..frames {
        let luma = 16 + index * 219 / frames;
        // NV12 两个平面行距相同：Y 平面 width × height，UV 交错平面 width × height / 2
        let mut plane = vec![luma as u8; (width * height) as usize];
        plane.resize((width * height * 3 / 2) as usize, 128);
        if texture {
            fill_checkerboard(&mut plane, width, height, luma, index % 2);
        }
        unsafe {
            context.UpdateSubresource(&source_resource, 0, None, plane.as_ptr().cast(), width, 0);
            context.Flush();
        }
        // 截止时间与帧时间戳同属一个时钟域（主机时钟），与管线里的用法一致
        let frame = rc_capture::CapturedFrame {
            texture: rc_capture::FrameTexture::D3D11(Interface::as_raw(&source)),
            timestamp: Timestamp(rc_win32core::host_time_us() as u32),
            dirty: None,
            seq: rc_types::CaptureSeq(index as u64 + 1),
            is_repeat: false,
            resource_guard: None,
        };
        let deadline = Timestamp(frame.timestamp.0.wrapping_add(FRAME_DEADLINE_US));
        // 和管线里一样：想要关键帧就走 `request_idr`，下一帧不带 force 参数
        if index == idr_at {
            encoder.request_idr();
        }

        let running = Running::start();
        let encoded = encoder
            .encode(&frame, index == 0, deadline)
            .map_err(|err| format!("第 {} 帧编码失败：{err}", index + 1))?;
        stats.encode.add(running.finish());
        stats.encode.bytes += encoded.data.len();
        gop.feed(&encoded.data);

        let running = Running::start();
        let output = decoder
            .decode(&encoded.data, encoded.kind, deadline)
            .map_err(|err| format!("第 {} 帧解码失败：{err}", index + 1))?;
        stats.decode.add(running.finish());
        let decoded_frame = match output {
            DecodeOutput::Frame(frame) => frame,
            DecodeOutput::NeedKeyframe => {
                return Err(format!(
                    "第 {} 帧解码端仍在等关键帧（编码端标记关键帧 = {}）",
                    index + 1,
                    encoded.is_keyframe
                ));
            }
            DecodeOutput::Nothing => {
                return Err(format!(
                    "第 {} 帧解码端没有交出画面（{} 字节 {}）",
                    index + 1,
                    encoded.data.len(),
                    frame_kind(&encoded)
                ));
            }
        };
        stats.decoded += 1;
        stats.keyframes += u32::from(encoded.is_keyframe);
        if index == idr_at && !encoded.is_keyframe {
            return Err(format!(
                "第 {} 帧向编码器要了关键帧，出来的却是 {}（按需 IDR 没生效）",
                index + 1,
                frame_kind(&encoded)
            ));
        }
        let decoded_texture = texture_of(&decoded_frame)?;
        if index == 0 {
            // 解码器交给后面的帧尺寸必须是合成帧的尺寸。显卡驱动按 16 行对齐分配输出纹理
            // （1080p → 1920×1088），解码器要只取画面那一块——这里把纹理尺寸和帧尺寸都打出来
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { decoded_texture.GetDesc(&mut desc) };
            println!(
                "  解码输出：纹理 {}×{}，交给后面的画面 {}×{}（合成帧 {width}×{height}）",
                desc.Width, desc.Height, decoded_frame.width, decoded_frame.height
            );
            if (decoded_frame.width, decoded_frame.height) != (width, height) {
                return Err(format!(
                    "解码出来的画面是 {}×{}，不是合成帧的 {width}×{height}：对齐用的行被当成了画面，\
                     渲染器会按错误的尺寸做 letterbox",
                    decoded_frame.width, decoded_frame.height
                ));
            }
        }
        let (actual_luma, actual_chroma) = pixels.sample(&decode_shared, &decoded_texture)?;
        let luma_ok = (actual_luma as i32 - luma as i32).abs() <= LUMA_TOLERANCE;
        let chroma_ok = (actual_chroma as i32 - 128).abs() <= CHROMA_TOLERANCE;
        if index < 3 || index == idr_at {
            println!(
                "  第 {} 帧：源亮度 {luma} → {} 字节 {} → 解出 亮度 {actual_luma} 色度 {actual_chroma}",
                index + 1,
                encoded.data.len(),
                frame_kind(&encoded)
            );
        }
        if !luma_ok || !chroma_ok {
            stats.mismatches += 1;
            if stats.mismatches <= 5 {
                println!(
                    "  第 {} 帧：应为 亮度 {luma} 色度 128，解出 亮度 {actual_luma} 色度 {actual_chroma}（{}）",
                    index + 1,
                    frame_kind(&encoded)
                );
            }
        }
    }
    let elapsed = started.elapsed();
    println!(
        "编码 {frames} 帧共 {} 字节（平均 {:.0} kbps，其中关键帧 {} 帧）· 解码 {} 帧 · 像素不符 {} 帧",
        stats.encode.bytes,
        stats.encode.bytes as f64 * 8.0 / 1000.0 / elapsed.as_secs_f64().max(0.001),
        stats.keyframes,
        stats.decoded,
        stats.mismatches,
    );
    println!(
        "编码耗时：平均 {:.2} ms · 最长 {:.2} ms · CPU 平均 {:.2} ms",
        stats.encode.avg_ms(frames),
        stats.encode.max.as_secs_f64() * 1000.0,
        rc_win32core::per_call_ms(stats.encode.cpu, frames),
    );
    println!(
        "解码耗时：平均 {:.2} ms · 最长 {:.2} ms · CPU 平均 {:.2} ms{}",
        stats.decode.avg_ms(frames),
        stats.decode.max.as_secs_f64() * 1000.0,
        rc_win32core::per_call_ms(stats.decode.cpu, frames),
        verdict(&stats.decode, frames),
    );
    println!("实测 {:.1} fps", frames as f64 / elapsed.as_secs_f64());
    // GOP：按码流核一遍（有没有 B 片、前导图像、隐藏关键帧），能力探测用的同一套读法
    let gop = gop.summary();
    println!(
        "GOP 核对（按码流）：{}——{}",
        gop,
        if gop.is_closed() {
            "闭合、无重排"
        } else {
            "不是闭合 GOP 或带重排"
        }
    );
    if stats.decoded != frames {
        return Err(format!("只解出 {}/{frames} 帧", stats.decoded));
    }
    if stats.mismatches > 0 {
        return Err(format!(
            "{} 帧解出的像素与源不符（亮度误差 > {LUMA_TOLERANCE} 或色度误差 > {CHROMA_TOLERANCE}）",
            stats.mismatches
        ));
    }
    println!("通过：编解码链路正常");
    Ok(())
}

/// 按线程 CPU 时间与墙钟时间的关系，说一句这一段活像不像真在显卡上跑（判定见
/// [`rc_win32core::ThreadWork::runs_off_cpu`]）。
fn verdict(phase: &Phase, frames: u32) -> &'static str {
    let work = rc_win32core::ThreadWork {
        calls: frames,
        wall: phase.wall,
        cpu: phase.cpu,
    };
    if work.runs_off_cpu() {
        "（线程大部分时间在等：像是在硬件上跑）"
    } else {
        "（线程一直在忙：像是在 CPU 上跑）"
    }
}

#[derive(Default)]
struct Stats {
    encode: Phase,
    decode: Phase,
    decoded: u32,
    keyframes: u32,
    mismatches: u32,
}

#[derive(Default)]
struct Phase {
    wall: Duration,
    cpu: Duration,
    max: Duration,
    bytes: usize,
}

impl Phase {
    fn add(&mut self, timed: Timed) {
        self.wall += timed.wall;
        self.cpu += timed.cpu;
        self.max = self.max.max(timed.wall);
    }

    fn avg_ms(&self, frames: u32) -> f64 {
        rc_win32core::per_call_ms(self.wall, frames)
    }
}

/// 一段活的墙钟时间与 CPU 时间。
#[derive(Default, Clone, Copy)]
struct Timed {
    wall: Duration,
    cpu: Duration,
}

/// 给一段活计时：进入时记下线程 CPU 时间，`finish` 时再读一次相减。
struct Running {
    wall: Instant,
    cpu: Duration,
}

impl Running {
    fn start() -> Self {
        Self {
            wall: Instant::now(),
            cpu: rc_win32core::thread_cpu_time(),
        }
    }

    fn finish(self) -> Timed {
        Timed {
            wall: self.wall.elapsed(),
            cpu: rc_win32core::thread_cpu_time().saturating_sub(self.cpu),
        }
    }
}

/// 亮度平面铺 8×8 棋盘：亮块是 `luma`、暗块是 `luma + 40`，`phase` 逐帧换相，于是每一帧
/// 每个 8×8 块的内容都和上一帧不同——编解码器没法靠「跳过」糊弄，量出来的是真开销。
/// 画面正中一块 16×16 恒为 `luma`（读回校验取样正中那个像素；整块稳定，有损编码也压得准）。
fn fill_checkerboard(plane: &mut [u8], width: u32, height: u32, luma: u32, phase: u32) {
    let (w, h) = (width as usize, height as usize);
    let (probe_x, probe_y) = (w / 2, h / 2);
    for y in 0..h {
        for x in 0..w {
            let in_probe_block = x.abs_diff(probe_x) < 16 && y.abs_diff(probe_y) < 16;
            let dark = !in_probe_block && (x / 8 + y / 8 + phase as usize) % 2 == 1;
            plane[y * w + x] = if dark {
                (luma + 40).min(235) as u8
            } else {
                luma as u8
            };
        }
    }
}

fn frame_kind(frame: &EncodedFrame) -> &'static str {
    match frame.kind {
        FrameKind::Idr => "IDR",
        FrameKind::P => "P 帧",
    }
}

/// 取解码帧的纹理（借用，不接管引用计数）。
fn texture_of(frame: &rc_decode::DecodedFrame) -> Result<ID3D11Texture2D, String> {
    let rc_capture::FrameTexture::D3D11(raw) = frame.texture else {
        return Err("解码帧不是 D3D11 纹理".to_string());
    };
    // 解码器的纹理环持有纹理，这里 Clone 一份引用只是为了读回期间保活
    let borrowed =
        unsafe { ID3D11Texture2D::from_raw_borrowed(&raw) }.ok_or("解码帧纹理指针为空")?;
    Ok(borrowed.clone())
}

/// NV12 纹理像素读回：经一块暂存纹理拷回 CPU，取指定位置的亮度与 U。
#[derive(Default)]
struct Pixels {
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

impl Pixels {
    /// 取纹理中心像素的（亮度，U）。
    fn sample(
        &mut self,
        shared: &rc_d3d11::SharedDevice,
        texture: &ID3D11Texture2D,
    ) -> Result<(u8, u8), String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let (width, height) = (desc.Width, desc.Height);
        let context = shared.context();
        let staging = match &self.staging {
            Some((staging, w, h)) if (*w, *h) == (width, height) => staging.clone(),
            _ => {
                let mut staging = None;
                unsafe {
                    shared.device().CreateTexture2D(
                        &D3D11_TEXTURE2D_DESC {
                            Width: width,
                            Height: height,
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: DXGI_FORMAT_NV12,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            Usage: D3D11_USAGE_STAGING,
                            BindFlags: 0,
                            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                            MiscFlags: 0,
                        },
                        None,
                        Some(&mut staging),
                    )
                }
                .map_err(|err| format!("创建读回暂存纹理失败：{err}"))?;
                let staging = staging.ok_or("读回暂存纹理未返回")?;
                self.staging = Some((staging.clone(), width, height));
                staging
            }
        };
        let source: ID3D11Resource = texture
            .cast()
            .map_err(|err| format!("源纹理转资源失败：{err}"))?;
        let target: ID3D11Resource = staging
            .cast()
            .map_err(|err| format!("暂存纹理转资源失败：{err}"))?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            context.CopyResource(&target, &source);
            context
                .Map(&target, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|err| format!("读回映射失败：{err}"))?;
            let valid = !mapped.pData.is_null() && mapped.RowPitch as usize >= width as usize;
            let sample = if !valid {
                context.Unmap(&target, 0);
                return Err(format!(
                    "读回映射无效：指针空 {} · 行距 {}（宽 {width}）",
                    mapped.pData.is_null(),
                    mapped.RowPitch
                ));
            } else {
                let base = mapped.pData as *const u8;
                let pitch = mapped.RowPitch as usize;
                let (x, y) = ((width / 2) as usize, (height / 2) as usize);
                // NV12：Y 平面在前，UV 交错平面紧随其后（行距相同），U 在偶数字节
                let luma = *base.add(y * pitch + x);
                let chroma = *base.add(pitch * height as usize + y / 2 * pitch + (x & !1));
                (luma, chroma)
            };
            context.Unmap(&target, 0);
            Ok(sample)
        }
    }
}
