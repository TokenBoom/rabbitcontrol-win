//! `decode-selftest` 子命令：真机解码自检与 NVDEC / oneVPL / AMF / MF A-B 对照。
//!
//! ```text
//! rc-cli decode-selftest                                   # hevc 1080p 300 帧；both 按主设备厂商选 nvdec/vpl/amf + mf
//! rc-cli decode-selftest --codec hevc --backend vpl        # 只测 Intel oneVPL
//! rc-cli decode-selftest --codec hevc --backend amf        # 只测 AMD AMF
//! rc-cli decode-selftest --codec h264 --backend nvdec --json out.json
//! rc-cli decode-selftest --codec hevc --backend all        # 依次测 nvdec / vpl / amf / mf 并输出对照表
//! rc-cli decode-selftest --resize 1280x720                 # 中途换分辨率（重新送 IDR）
//! rc-cli decode-selftest --no-readback --backend both      # 纯测速：跳过 CPU 读回与 PSNR，用 Event Query 测公平 GPU 就绪耗时
//! RUST_LOG=info rc-cli decode-selftest --backend nvdec     # 能看到 NVDEC 的 CUarray 形状日志
//! ```
//!
//! 流程：用现有 Windows 硬件编码后端把**合成运动画面**编成码流（首帧 IDR，其后全 P，无 B / 重排），
//! **只编一次**，再把同一份码流分别喂给选定的解码后端（直接构造解码器，不经工厂偏好）。
//! 每帧把解码输出经暂存纹理读回，与合成的原始 NV12 计算 PSNR，并核对「第 k 个输出最接近第 k 个输入」。
//! 失败（PSNR 不达标 / 顺序错 / 无输出 / 丢帧）退出码非 0。纯逻辑见 `decode_selftest_logic.rs`。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use clap::ValueEnum;
use rc_decode::{DecodeOutput, Decoder};
use rc_encode::EncoderConfig;
use rc_types::{FrameKind, Resolution, Timestamp};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Resource, ID3D11Texture2D, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};

use super::decode_selftest_backends::{creation_failure_is_fatal, make_decoder, DiagnosticDevices};
use super::decode_selftest_gpu::{verify_renderer_srvs, GpuReadyWaiter};
use super::decode_selftest_logic::{
    evaluate_report, is_explicit_single_backend, match_window, mean, percentiles, pick_best, psnr,
    select_backend_names, synth_nv12, synth_uv, synth_y, BackendReport, BackendSelection,
    EvalRules, FullReport,
};
use super::hw_loop::{select_benchmark_device, texture_of, CodecArg};
use super::EncoderArg;

/// 待测解码后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum BackendArg {
    /// 只测 NVIDIA NVDEC。
    Nvdec,
    /// 只测 Intel oneVPL / QuickSync。
    Vpl,
    /// 只测 AMD AMF。
    Amf,
    /// 只测 Media Foundation。
    Mf,
    /// 测主共享设备对应的原厂解码器 + MF（NVIDIA→nvdec+mf / Intel→vpl+mf / AMD→amf+mf / 其余→nvdec+mf）。
    Both,
    /// 全部测试（nvdec、vpl、amf、mf）并输出对照表；缺失对应厂商的后端记为跳过。
    All,
}

impl BackendArg {
    fn selection(self) -> BackendSelection {
        match self {
            Self::Nvdec => BackendSelection::Nvdec,
            Self::Vpl => BackendSelection::Vpl,
            Self::Amf => BackendSelection::Amf,
            Self::Mf => BackendSelection::Mf,
            Self::Both => BackendSelection::Both,
            Self::All => BackendSelection::All,
        }
    }
}

/// `decode-selftest` 运行参数。
pub struct SelftestOpts {
    /// 码流类型。
    pub codec: CodecArg,
    /// 起始分辨率。
    pub size: (u32, u32),
    /// 起始档帧数。
    pub frames: u32,
    /// 待测后端。
    pub backend: BackendArg,
    /// JSON 输出路径。
    pub json: Option<PathBuf>,
    /// Y 平面 PSNR 门槛（dB）。
    pub min_psnr: f64,
    /// UV 平面 PSNR 门槛（dB）。
    pub min_psnr_uv: f64,
    /// 中途换成的分辨率（重新送 IDR）。
    pub resize: Option<(u32, u32)>,
    /// 编码后端覆盖。
    pub encoder: Option<EncoderArg>,
    /// 首帧未立即产出时按失败处理（默认只报告）。
    pub strict_latency: bool,
    /// 纯测速模式：跳过 CPU staging 回读与 PSNR，改用 D3D11 Event Query 测量公平 GPU 就绪耗时。
    pub no_readback: bool,
}

/// 序号匹配窗口半径（输出 k 与输入 k±2 比对）。
const MATCH_RADIUS: usize = 2;
/// 参考帧环容量（须大于 `2 * MATCH_RADIUS + 1`）。
const RING_CAP: usize = 8;
/// 单帧编码截止预算（µs）。
const FRAME_DEADLINE_US: u32 = 2_000_000;
/// resize 后第二档的最少帧数。
const MIN_RESIZE_FRAMES: u32 = 30;
/// 排空时最多额外取几次。
const DRAIN_MAX: usize = 4;

/// 一个已编码的码流包及其画面信息。
struct Packet {
    data: Vec<u8>,
    kind: FrameKind,
    width: u32,
    height: u32,
    /// 全局输入序号（跨 resize 连续）。
    index: u32,
}

/// 参考帧环里的一帧原始数据。
struct RefFrame {
    index: u32,
    width: u32,
    height: u32,
    y: Vec<u8>,
    uv: Vec<u8>,
}

/// 运行自检；全部（被选中的）后端通过返回成功退出码。
pub fn run(opts: SelftestOpts) -> Result<ExitCode, String> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .try_init();
    let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)?;
    if let Some(choice) = opts.encoder {
        rc_platform_win::set_encoder_backend_override(choice.choice());
    }
    rc_platform_win::register_all();
    let encode_dev = select_benchmark_device(rc_platform_win::active_encoder_backend_choice())?;
    let decode_dev =
        rc_d3d11::SharedDevice::get().map_err(|err| format!("共享 D3D11 设备不可用：{err}"))?;
    let info = decode_dev.adapter_info();
    let mode_desc = if opts.no_readback {
        "纯测速模式（--no-readback，跳过 CPU 回读与 PSNR，采集 GPU Event Query 就绪耗时）"
            .to_string()
    } else {
        format!(
            "PSNR 门槛 Y {:.1} / UV {:.1} dB",
            opts.min_psnr, opts.min_psnr_uv
        )
    };
    println!(
        "== 解码自检 ==\n{:?} {}x{} · {} 帧{} · 解码 GPU {} (0x{:04x}:0x{:04x}) · {mode_desc}",
        opts.codec.codec(),
        opts.size.0,
        opts.size.1,
        opts.frames,
        opts.resize
            .map_or(String::new(), |(w, h)| format!(" → resize {w}x{h}")),
        info.description,
        info.vendor_id,
        info.device_id,
    );

    let (packets, encoder_label) = encode_all(&opts, &encode_dev)?;
    println!("已编码 {} 个包（编码器 {encoder_label}）", packets.len());

    let mut report = FullReport {
        codec: format!("{:?}", opts.codec.codec()).to_lowercase(),
        size: opts.size,
        frames: opts.frames,
        resize: opts.resize,
        min_psnr: opts.min_psnr,
        min_psnr_uv: opts.min_psnr_uv,
        encoder: encoder_label.to_string(),
        no_readback: opts.no_readback,
        backends: Vec::new(),
    };
    let selection = opts.backend.selection();
    let explicit = is_explicit_single_backend(selection);
    let names = select_backend_names(selection, info.vendor_id);
    if opts.backend == BackendArg::Both {
        println!(
            "后端选择 both（主共享设备 vendor 0x{:04x} → {}）",
            info.vendor_id,
            names.join(" + ")
        );
    } else {
        println!("待测解码后端：{}", names.join(" + "));
    }
    let diag_devices = DiagnosticDevices::prepare(names, &decode_dev);
    for name in names {
        let dev = diag_devices.device_for(name, &decode_dev);
        report
            .backends
            .push(run_backend(name, &packets, &opts, dev));
    }

    println!("\n{}", report.to_table());
    if let Some(path) = &opts.json {
        std::fs::write(path, report.to_json())
            .map_err(|err| format!("写 JSON {} 失败：{err}", path.display()))?;
        println!("JSON 已写入 {}", path.display());
    }
    // both / all 模式下缺失厂商的后端只算跳过（但至少要有一个后端实测通过）；显式单后端则按失败。
    let any_failed = report
        .backends
        .iter()
        .any(|b| b.skipped.is_none() && !b.passed() || (explicit && b.skipped.is_some()));
    let none_ran = report.backends.iter().all(|b| b.skipped.is_some());
    if any_failed || none_ran {
        println!("自检失败");
        return Ok(ExitCode::FAILURE);
    }
    println!("自检通过");
    Ok(ExitCode::SUCCESS)
}

/// 编码全部阶段，返回码流包列表与编码器标签。
fn encode_all(
    opts: &SelftestOpts,
    shared: &Arc<rc_d3d11::SharedDevice>,
) -> Result<(Vec<Packet>, &'static str), String> {
    let mut phases = vec![(opts.size, opts.frames.max(2))];
    if let Some(size) = opts.resize {
        phases.push((size, (opts.frames / 2).max(MIN_RESIZE_FRAMES)));
    }
    let mut packets = Vec::new();
    let mut label = "";
    for (size, count) in phases {
        label = encode_phase(opts, shared, size, count, &mut packets)?;
    }
    Ok((packets, label))
}

fn encode_phase(
    opts: &SelftestOpts,
    shared: &Arc<rc_d3d11::SharedDevice>,
    (width, height): (u32, u32),
    count: u32,
    packets: &mut Vec<Packet>,
) -> Result<&'static str, String> {
    let codec = opts.codec.codec();
    // 码率随面积缩放（1080p ≈ 20 Mbps），保证画质足够让 PSNR 门槛有意义。
    let bitrate =
        (u64::from(width) * u64::from(height) * 20_000_000 / (1920 * 1080)).max(6_000_000);
    let cfg = EncoderConfig {
        codec,
        resolution: Resolution::new(width, height),
        fps: 60,
        bitrate_bps: bitrate.min(u64::from(u32::MAX)) as u32,
        ..EncoderConfig::default()
    };
    let (mut encoder, label) = rc_platform_win::create_encoder_for_config_on_device(
        Some(Arc::clone(shared)),
        cfg,
        rc_encode_win::SessionPriority::PrimaryDesktop,
    )
    .map_err(|err| format!("编码器创建失败（{width}x{height}）：{err}"))?;
    println!(
        "编码阶段 {width}x{height} · {count} 帧 · {label} · {} kbps",
        bitrate / 1000
    );
    let source = shared
        .create_nv12_texture(width, height)
        .map_err(|err| format!("创建合成帧纹理失败：{err}"))?;
    let resource: ID3D11Resource = source
        .cast()
        .map_err(|err| format!("合成帧纹理转资源失败：{err}"))?;
    let context = shared.context();
    let first_index = packets.len() as u32;
    let mut gop = rc_encode_mf::GopInspector::new(codec);
    for i in 0..count {
        let nv12 = synth_nv12(width, height, first_index + i);
        unsafe {
            context.UpdateSubresource(&resource, 0, None, nv12.as_ptr().cast(), width, 0);
            context.Flush();
        }
        let frame = rc_capture::CapturedFrame {
            texture: rc_capture::FrameTexture::D3D11(Interface::as_raw(&source)),
            timestamp: Timestamp(rc_win32core::host_time_us() as u32),
            dirty: None,
            seq: rc_types::CaptureSeq(u64::from(first_index + i) + 1),
            is_repeat: false,
            resource_guard: None,
        };
        let deadline = Timestamp(frame.timestamp.0.wrapping_add(FRAME_DEADLINE_US));
        let encoded = encoder
            .encode(&frame, i == 0, deadline)
            .map_err(|err| format!("第 {} 帧编码失败：{err}", first_index + i + 1))?;
        if i == 0 && encoded.kind != FrameKind::Idr {
            return Err(format!("阶段首帧不是 IDR（{width}x{height}）"));
        }
        gop.feed(&encoded.data);
        packets.push(Packet {
            data: encoded.data,
            kind: encoded.kind,
            width,
            height,
            index: first_index + i,
        });
    }
    let summary = gop.summary();
    println!("  GOP 核对：{summary}");
    if !summary.is_closed() {
        return Err(format!(
            "码流不是闭合 GOP 或带重排（{summary}），无法做顺序校验"
        ));
    }
    Ok(label)
}

/// 把码流喂给一个后端并收集统计。
fn run_backend(
    name: &str,
    packets: &[Packet],
    opts: &SelftestOpts,
    dev: &Arc<rc_d3d11::SharedDevice>,
) -> BackendReport {
    let mut report = BackendReport {
        name: name.to_string(),
        psnr_min: f64::INFINITY,
        uv_psnr_min: f64::INFINITY,
        ..BackendReport::default()
    };
    let (mut decoder, detail) = match make_decoder(name, opts.codec.codec(), opts.size, dev) {
        Ok(v) => v,
        Err(reason) => {
            // 适配器匹配对应原厂且运行时可用却创建失败 = 真故障，不能当“跳过”。
            let vendor = dev.adapter_info().vendor_id;
            if creation_failure_is_fatal(name, vendor) {
                report.failures.push(reason);
            } else {
                report.skipped = Some(reason);
            }
            return report;
        }
    };
    report.detail = detail;
    println!("\n解码后端 {name}：{}", report.detail);
    let resize_start = packets
        .iter()
        .position(|p| (p.width, p.height) != opts.size)
        .unwrap_or(usize::MAX);
    if let Err(msg) = feed_all(&mut *decoder, packets, resize_start, dev, opts, &mut report) {
        report.failures.push(msg);
    }
    finish_report(&mut report, opts);
    report
}

/// 一次运行中逐帧累积的状态（参考帧环、读回缓冲、PSNR 累加、渲染器 SRV 校验状态）。
#[derive(Default)]
struct Sink {
    ring: VecDeque<RefFrame>,
    readback: Readback,
    psnr_sum: f64,
    psnr_n: u32,
    uv_sum: f64,
    uv_n: u32,
    srv_checked_initial: bool,
    srv_checked_resize: bool,
}

impl Sink {
    /// 处理一个解码输出：按输出序号核对尺寸、在首帧及 resize 首帧执行渲染器 SRV 校验；
    /// 非 `--no-readback` 模式下读回像素并核对顺序与 PSNR。`fed` 为此刻已送入的输入数。
    #[allow(clippy::too_many_arguments)]
    fn on_frame(
        &mut self,
        frame: &rc_decode::DecodedFrame,
        fed: usize,
        packets: &[Packet],
        resize_start: usize,
        dev: &Arc<rc_d3d11::SharedDevice>,
        no_readback: bool,
        report: &mut BackendReport,
    ) -> Result<(), String> {
        let expected = report.outputs as usize;
        report.outputs += 1;
        if expected >= resize_start {
            report.outputs_after_resize += 1;
        }
        let Some(expected_packet) = packets.get(expected) else {
            report.order_errors += 1;
            return Ok(());
        };
        if (frame.width, frame.height) != (expected_packet.width, expected_packet.height) {
            report.size_errors += 1;
            if report.size_errors <= 3 {
                println!(
                    "  第 {} 个输出尺寸 {}x{}，期望 {}x{}",
                    expected + 1,
                    frame.width,
                    frame.height,
                    expected_packet.width,
                    expected_packet.height
                );
            }
            return Ok(());
        }
        let texture = texture_of(frame)?;
        // 首帧及 resize 后的首个输出帧：真实在 dev.device() 上按 rc-render-win 路径校验双 SRV 创建。
        let (check_srv, phase_label) = if expected < resize_start && !self.srv_checked_initial {
            self.srv_checked_initial = true;
            (true, "首帧")
        } else if expected >= resize_start && !self.srv_checked_resize {
            self.srv_checked_resize = true;
            (true, "resize 后首帧")
        } else {
            (false, "")
        };
        if check_srv {
            if let Err(err) = verify_renderer_srvs(dev, &texture) {
                report.srv_errors += 1;
                report.failures.push(format!("{phase_label}{err}"));
            }
        }
        if no_readback {
            return Ok(());
        }
        let (y, uv) = self
            .readback
            .read_nv12(dev, &texture, frame.width, frame.height)?;
        let window = match_window(expected, fed, MATCH_RADIUS);
        let candidates: Vec<(usize, f64)> = self
            .ring
            .iter()
            .filter(|r| window.contains(&(r.index as usize)))
            .filter(|r| (r.width, r.height) == (frame.width, frame.height))
            .map(|r| (r.index as usize, psnr(&y, &r.y)))
            .collect();
        let best = pick_best(expected, &candidates);
        if best != Some(expected) {
            report.order_errors += 1;
            if report.order_errors <= 5 {
                println!(
                    "  第 {} 个输出更像输入 {:?}（顺序不一致）",
                    expected + 1,
                    best
                );
            }
        }
        if let Some(&(_, p)) = candidates.iter().find(|c| c.0 == expected) {
            report.psnr_min = report.psnr_min.min(p);
            self.psnr_sum += p;
            self.psnr_n += 1;
        }
        if let Some(r) = self.ring.iter().find(|r| r.index as usize == expected) {
            let p = psnr(&uv, &r.uv);
            report.uv_psnr_min = report.uv_psnr_min.min(p);
            self.uv_sum += p;
            self.uv_n += 1;
        }
        Ok(())
    }
}

fn feed_all(
    decoder: &mut dyn Decoder,
    packets: &[Packet],
    resize_start: usize,
    dev: &Arc<rc_d3d11::SharedDevice>,
    opts: &SelftestOpts,
    report: &mut BackendReport,
) -> Result<(), String> {
    let mut sink = Sink::default();
    let gpu_waiter = if opts.no_readback {
        Some(GpuReadyWaiter::new(dev)?)
    } else {
        None
    };
    let mut times_us: Vec<u64> = Vec::with_capacity(packets.len());
    let mut gpu_ready_times_us: Vec<u64> = if opts.no_readback {
        Vec::with_capacity(packets.len())
    } else {
        Vec::new()
    };
    for (i, packet) in packets.iter().enumerate() {
        if !opts.no_readback {
            sink.ring.push_back(RefFrame {
                index: packet.index,
                width: packet.width,
                height: packet.height,
                y: synth_y(packet.width, packet.height, packet.index),
                uv: synth_uv(packet.width, packet.height, packet.index),
            });
            if sink.ring.len() > RING_CAP {
                sink.ring.pop_front();
            }
        }
        let deadline =
            Timestamp((rc_win32core::host_time_us() as u32).wrapping_add(FRAME_DEADLINE_US));
        let started = Instant::now();
        let output = decoder
            .decode(&packet.data, packet.kind, deadline)
            .map_err(|err| format!("第 {} 个包解码出错：{err}", i + 1))?;
        times_us.push(started.elapsed().as_micros() as u64);
        report.inputs += 1;
        match output {
            DecodeOutput::Frame(frame) => {
                if let Some(waiter) = gpu_waiter.as_ref() {
                    waiter.wait_ready(dev)?;
                    gpu_ready_times_us.push(started.elapsed().as_micros() as u64);
                }
                if i == 0 {
                    report.first_immediate = true;
                }
                sink.on_frame(
                    &frame,
                    i + 1,
                    packets,
                    resize_start,
                    dev,
                    opts.no_readback,
                    report,
                )?;
            }
            DecodeOutput::Nothing => report.nothing += 1,
            DecodeOutput::NeedKeyframe => report.need_keyframe += 1,
        }
    }
    // 排空：同步后端不应有尾部积压；若有输出落后于输入，用空包最多再取几次，
    // 把尾部延迟与真丢帧区分开（排空取得的帧计入 `drained`，不影响首帧零延迟判断）。
    let backlog = (report.inputs - report.outputs.min(report.inputs)) as usize;
    for _ in 0..backlog.min(DRAIN_MAX) {
        let deadline =
            Timestamp((rc_win32core::host_time_us() as u32).wrapping_add(FRAME_DEADLINE_US));
        match decoder.decode(&[], FrameKind::P, deadline) {
            Ok(DecodeOutput::Frame(frame)) => {
                report.drained += 1;
                sink.on_frame(
                    &frame,
                    packets.len(),
                    packets,
                    resize_start,
                    dev,
                    opts.no_readback,
                    report,
                )?;
            }
            Ok(_) | Err(_) => break,
        }
    }
    decoder
        .flush()
        .map_err(|err| format!("flush 失败：{err}"))?;
    report.decode_us = percentiles(&mut times_us);
    if opts.no_readback {
        report.gpu_ready_us = Some(percentiles(&mut gpu_ready_times_us));
        report.psnr_avg = f64::NAN;
        report.uv_psnr_avg = f64::NAN;
    } else {
        report.psnr_avg = mean(sink.psnr_sum, sink.psnr_n);
        report.uv_psnr_avg = mean(sink.uv_sum, sink.uv_n);
    }
    Ok(())
}

/// 按判定规则把问题写入 `failures`。
fn finish_report(report: &mut BackendReport, opts: &SelftestOpts) {
    evaluate_report(
        report,
        &EvalRules {
            min_psnr: opts.min_psnr,
            min_psnr_uv: opts.min_psnr_uv,
            expect_resize: opts.resize.is_some(),
            strict_latency: opts.strict_latency,
            no_readback: opts.no_readback,
        },
    );
    if !report.first_immediate {
        println!("  注意：第 1 个输入没有立即产出输出");
    }
}

/// 解码纹理读回：经暂存纹理拷回 CPU，裁出画面区域，返回紧凑的 Y 与交错 UV。
///
/// 两种来源：普通 NV12 纹理（MF / oneVPL / AMF），或 NVDEC 的 Y/UV 分平面纹理对
/// （`rc_d3d11::planar_uv_of(Y 指针)` 有值时，Y=R8、UV=R8G8 分别读取）。
#[derive(Default)]
struct Readback {
    staging: Vec<(DXGI_FORMAT, u32, u32, ID3D11Texture2D)>,
}

impl Readback {
    fn read_nv12(
        &mut self,
        shared: &rc_d3d11::SharedDevice,
        texture: &ID3D11Texture2D,
        width: u32,
        height: u32,
    ) -> Result<(Vec<u8>, Vec<u8>), String> {
        let (w, h) = (width as usize, height as usize);
        if let Some(uv_texture) = rc_d3d11::planar_uv_of(texture) {
            let y = self.read_plane(shared, texture, DXGI_FORMAT_R8_UNORM, w, h, 1)?;
            let uv =
                self.read_plane(shared, &uv_texture, DXGI_FORMAT_R8G8_UNORM, w / 2, h / 2, 2)?;
            return Ok((y, uv));
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let th = desc.Height as usize;
        // NV12：UV 平面紧随 Y 平面（行距相同，高度按纹理高度算）。
        let planes = self.read_planes(shared, texture, DXGI_FORMAT_NV12, w, h, th)?;
        Ok(planes)
    }

    /// 取（或创建）指定格式与尺寸的 CPU 可读暂存纹理。
    fn staging_for(
        &mut self,
        shared: &rc_d3d11::SharedDevice,
        format: DXGI_FORMAT,
        tw: u32,
        th: u32,
    ) -> Result<ID3D11Texture2D, String> {
        if let Some((_, _, _, t)) = self
            .staging
            .iter()
            .find(|(f, w, h, _)| (*f, *w, *h) == (format, tw, th))
        {
            return Ok(t.clone());
        }
        let mut staging = None;
        // SAFETY: 描述在栈上有效，`staging` 为有效输出槽，无初始数据。
        unsafe {
            shared.device().CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: tw,
                    Height: th,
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
                },
                None,
                Some(&mut staging),
            )
        }
        .map_err(|err| format!("创建读回暂存纹理失败：{err}"))?;
        let staging = staging.ok_or("读回暂存纹理未返回")?;
        self.staging.push((format, tw, th, staging.clone()));
        Ok(staging)
    }

    /// 读回单平面纹理（`cols` 像素宽、`rows` 行、每像素 `bpp` 字节），返回紧凑字节。
    fn read_plane(
        &mut self,
        shared: &rc_d3d11::SharedDevice,
        texture: &ID3D11Texture2D,
        format: DXGI_FORMAT,
        cols: usize,
        rows: usize,
        bpp: usize,
    ) -> Result<Vec<u8>, String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let (tw, th) = (desc.Width, desc.Height);
        if (tw as usize) < cols || (th as usize) < rows {
            return Err(format!("解码平面纹理 {tw}x{th} 小于所需 {cols}x{rows}"));
        }
        let staging = self.staging_for(shared, format, tw, th)?;
        let context = shared.context();
        let source: ID3D11Resource = texture
            .cast()
            .map_err(|err| format!("源纹理转资源失败：{err}"))?;
        let target: ID3D11Resource = staging
            .cast()
            .map_err(|err| format!("暂存纹理转资源失败：{err}"))?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let row_bytes = cols * bpp;
        // SAFETY: `target` 是 CPU 可读暂存纹理；映射成功后 `pData` 指向 `RowPitch × th` 字节，
        // 下面逐行只读 `row_bytes ≤ RowPitch` 且行号 < `rows ≤ th`；读完立即 Unmap。
        unsafe {
            context.CopyResource(&target, &source);
            context
                .Map(&target, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|err| format!("读回映射失败：{err}"))?;
            let pitch = mapped.RowPitch as usize;
            if mapped.pData.is_null() || pitch < row_bytes {
                context.Unmap(&target, 0);
                return Err(format!(
                    "读回映射无效：指针空 {} · 行距 {pitch}（行字节 {row_bytes}）",
                    mapped.pData.is_null()
                ));
            }
            let base = mapped.pData as *const u8;
            let mut out = Vec::with_capacity(row_bytes * rows);
            for row in 0..rows {
                out.extend_from_slice(std::slice::from_raw_parts(base.add(row * pitch), row_bytes));
            }
            context.Unmap(&target, 0);
            Ok(out)
        }
    }

    /// 读回 NV12 纹理：返回紧凑的 Y 与 UV（`th` 为纹理高度，决定 UV 平面起点）。
    fn read_planes(
        &mut self,
        shared: &rc_d3d11::SharedDevice,
        texture: &ID3D11Texture2D,
        format: DXGI_FORMAT,
        w: usize,
        h: usize,
        th: usize,
    ) -> Result<(Vec<u8>, Vec<u8>), String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let tw = desc.Width;
        if (tw as usize) < w || th < h {
            return Err(format!("解码纹理 {tw}x{th} 小于画面 {w}x{h}"));
        }
        let staging = self.staging_for(shared, format, tw, desc.Height)?;
        let context = shared.context();
        let source: ID3D11Resource = texture
            .cast()
            .map_err(|err| format!("源纹理转资源失败：{err}"))?;
        let target: ID3D11Resource = staging
            .cast()
            .map_err(|err| format!("暂存纹理转资源失败：{err}"))?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: 暂存纹理映射成功后 `pData` 指向 NV12 的 Y 平面（`th` 行）与紧随其后的 UV 平面
        // （`th/2` 行），行距均为 `RowPitch`；读取的行号 < `h ≤ th`、`h/2 ≤ th/2`，每行读 `w ≤ RowPitch` 字节；
        // 读完立即 Unmap。
        unsafe {
            context.CopyResource(&target, &source);
            context
                .Map(&target, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|err| format!("读回映射失败：{err}"))?;
            let pitch = mapped.RowPitch as usize;
            if mapped.pData.is_null() || pitch < w {
                context.Unmap(&target, 0);
                return Err(format!(
                    "读回映射无效：指针空 {} · 行距 {pitch}（宽 {w}）",
                    mapped.pData.is_null()
                ));
            }
            let base = mapped.pData as *const u8;
            let mut y = Vec::with_capacity(w * h);
            for row in 0..h {
                y.extend_from_slice(std::slice::from_raw_parts(base.add(row * pitch), w));
            }
            let uv_base = base.add(pitch * th);
            let mut uv = Vec::with_capacity(w * h / 2);
            for row in 0..h / 2 {
                uv.extend_from_slice(std::slice::from_raw_parts(uv_base.add(row * pitch), w));
            }
            context.Unmap(&target, 0);
            Ok((y, uv))
        }
    }
}
