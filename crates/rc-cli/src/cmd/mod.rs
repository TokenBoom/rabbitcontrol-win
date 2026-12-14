//! rc-cli 子命令分发。

mod auth_probe;
mod capture_probe;
mod conv_bench;
mod decode_selftest;
mod decode_selftest_backends;
mod decode_selftest_gpu;
mod decode_selftest_logic;
mod dump_bitstream;
mod hw_loop;
mod loopback;
mod mem_probe;
mod power_probe;
mod probe_caps;
mod relay_check;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

/// 编码后端覆盖选项（CLI `--encoder`，显式指定时覆盖 `RC_ENCODER`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EncoderArg {
    /// 按当前主显示 GPU 厂商自动选择原厂硬编，MF 兜底。
    Auto,
    /// 强制 NVIDIA NVENC。
    Nvenc,
    /// 强制 Intel oneVPL / QuickSync。
    Vpl,
    /// 强制 AMD AMF。
    Amf,
    /// 强制 Media Foundation（A/B 对照用）。
    Mf,
}

impl EncoderArg {
    /// 转换为 `rc_encode_win::EncoderBackendChoice`。
    pub fn choice(self) -> rc_encode_win::EncoderBackendChoice {
        match self {
            Self::Auto => rc_encode_win::EncoderBackendChoice::Auto,
            Self::Nvenc => rc_encode_win::EncoderBackendChoice::Nvenc,
            Self::Vpl => rc_encode_win::EncoderBackendChoice::Vpl,
            Self::Amf => rc_encode_win::EncoderBackendChoice::Amf,
            Self::Mf => rc_encode_win::EncoderBackendChoice::Mf,
        }
    }
}

/// 命令行入口。
#[derive(Parser)]
#[command(name = "rc-cli", version, about = "RabbitControl Windows 诊断命令行")]
pub struct Cli {
    /// 子命令。
    #[command(subcommand)]
    pub command: Command,
}

/// 子命令集合。
#[derive(Subcommand)]
pub enum Command {
    /// 探测硬件能力（采集/编解码/渲染/音频）。
    Probe,
    /// 分阶段量化媒体侧（D3D 设备 + 编解码探测）的驻留内存成本。
    MemProbe,
    /// 跑一次真编解码探测并写磁盘缓存（供主界面子进程方式调用）。
    ProbeCaps,
    /// 单独验证 DXGI 桌面复制能否产出画面帧（不经过会话管线）。
    CaptureProbe {
        /// 运行时长（秒）。
        #[arg(long, default_value_t = 5)]
        duration: u64,
        /// 创建 duplication 后先静置多久再取帧（秒）。
        #[arg(long, default_value_t = 0)]
        settle: u64,
        /// 采哪块显示器：0 = 主显示器，其余是 `probe` 列出的显示器 ID（多显示器切屏走的就是这条路径）。
        #[arg(long, default_value_t = 0)]
        display: u32,
        /// 把系统指针画进画面（控制端选「使用被控端鼠标」时的样子）：桌面不动、只动鼠标也该出帧。
        #[arg(long)]
        cursor: bool,
    },
    /// 合成帧 → 编码 → 解码 → 读回校验，单独验证编解码链路（不经过采集）。
    HwLoop {
        /// 分辨率宽。
        #[arg(long, default_value_t = 1920)]
        width: u32,
        /// 分辨率高。
        #[arg(long, default_value_t = 1080)]
        height: u32,
        /// 帧率。
        #[arg(long, default_value_t = 30)]
        fps: u32,
        /// 帧数 = 帧率 × 秒数（上限 600 帧）。
        #[arg(long, default_value_t = 3)]
        seconds: u64,
        /// 码流类型。
        #[arg(long, value_enum, default_value_t = hw_loop::CodecArg::H264)]
        codec: hw_loop::CodecArg,
        /// 编码档：auto = 硬件在前、软件兜底（会话里的选法）。
        #[arg(long, value_enum, default_value_t = hw_loop::TierArg::Auto)]
        tier: hw_loop::TierArg,
        /// 编码后端覆盖（省略时遵循 RC_ENCODER 环境变量或自动路由）。
        #[arg(long, value_enum)]
        encoder: Option<EncoderArg>,
        /// 用每帧换相的棋盘纹理（编解码都有活干，能量出这一档是真走显卡还是走 CPU）。
        #[arg(long, default_value_t = false)]
        texture: bool,
    },
    /// 解码自检：合成运动画面 → 硬编 → NVDEC / oneVPL / AMF / MF 解码 → 读回算 PSNR，并输出 A/B 对照。
    DecodeSelftest {
        /// 码流类型。
        #[arg(long, value_enum, default_value_t = hw_loop::CodecArg::Hevc)]
        codec: hw_loop::CodecArg,
        /// 起始分辨率（宽x高）。
        #[arg(long, default_value = "1920x1080", value_parser = decode_selftest_logic::parse_size)]
        size: (u32, u32),
        /// 起始档帧数。
        #[arg(long, default_value_t = 300)]
        frames: u32,
        /// 待测解码后端（both 按主共享设备厂商选 NVIDIA→nvdec+mf / Intel→vpl+mf / AMD→amf+mf / 其余→nvdec+mf；all 测 nvdec+vpl+amf+mf）。
        #[arg(long, value_enum, default_value_t = decode_selftest::BackendArg::Both)]
        backend: decode_selftest::BackendArg,
        /// 把结果以 JSON 写到该路径。
        #[arg(long)]
        json: Option<PathBuf>,
        /// Y 平面 PSNR 门槛（dB）。
        #[arg(long, default_value_t = 30.0)]
        min_psnr: f64,
        /// UV 平面 PSNR 门槛（dB）。
        #[arg(long, default_value_t = 25.0)]
        min_psnr_uv: f64,
        /// 中途换分辨率（默认 1280x720，重新送 IDR），覆盖序列回调重建路径。
        #[arg(
            long,
            num_args = 0..=1,
            default_missing_value = "1280x720",
            value_parser = decode_selftest_logic::parse_size
        )]
        resize: Option<(u32, u32)>,
        /// 编码后端覆盖（省略时遵循 RC_ENCODER 环境变量或自动路由）。
        #[arg(long, value_enum)]
        encoder: Option<EncoderArg>,
        /// 第 1 个输入未立即产出输出时按失败处理（默认只报告）。
        #[arg(long, default_value_t = false)]
        strict_latency: bool,
        /// 纯测速模式：跳过 CPU staging 回读与 PSNR，改用 D3D11 Event Query 测量公平 GPU 就绪耗时。
        #[arg(long, default_value_t = false)]
        no_readback: bool,
    },
    /// 导出编码码流并执行全量跨端（macOS VideoToolbox M1–M7）兼容性审查。
    DumpBitstream {
        /// 码流类型。
        #[arg(long, value_enum, default_value_t = hw_loop::CodecArg::H264)]
        codec: hw_loop::CodecArg,
        /// 编码后端覆盖（省略时遵循 RC_ENCODER 环境变量或自动路由）。
        #[arg(long, value_enum)]
        encoder: Option<EncoderArg>,
        /// 验收场景（s1 1080p60 基础 / s2 周期强制 IDR / s3 码率阶跃 / s4 flush 恢复 / s5 1440p60 HiDPI）。
        #[arg(long, value_enum, default_value_t = dump_bitstream::ScenarioArg::S1)]
        scenario: dump_bitstream::ScenarioArg,
        /// 可选输出文件路径（H.264/HEVC 写 Annex-B 裸流；AV1 写 4 字节小端帧长前缀 OBU 序列）。
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// 实测 BGRA → NV12 视频处理器转换（含缩放）的 GPU 耗时。
    ConvBench {
        /// 输入宽（桌面分辨率）。
        #[arg(long, default_value_t = 3840)]
        width: u32,
        /// 输入高。
        #[arg(long, default_value_t = 2160)]
        height: u32,
        /// 输出宽（编码分辨率）。
        #[arg(long, default_value_t = 1920)]
        out_width: u32,
        /// 输出高。
        #[arg(long, default_value_t = 1080)]
        out_height: u32,
        /// 连做多少次取平均。
        #[arg(long, default_value_t = 60)]
        iterations: u32,
    },
    /// 验证桌面采集的跨设备中转链路（采集专用设备 → 共享纹理 → 共享设备 → NV12）。
    RelayCheck,
    /// 验证显示器熄屏通知、熄屏唤醒与锁屏查询（被控端「没画面」时先查这里）。
    PowerProbe {
        /// 运行时长（秒）。
        #[arg(long, default_value_t = 5)]
        duration: u64,
        /// 显示器熄屏时执行唤醒并保持常亮。
        #[arg(long, default_value_t = false)]
        wake: bool,
        /// 无论熄屏与否都持有「显示器常亮 + 系统不眠」电源请求。
        #[arg(long, default_value_t = false)]
        hold: bool,
    },
    /// 进程内全链路回环（采集→编码→打包→解包→解码→呈现，Windows 真实后端）。
    Loopback {
        /// 运行时长（秒）。
        #[arg(long, default_value_t = 10)]
        duration: u64,
        /// 分辨率宽。
        #[arg(long, default_value_t = 1920)]
        width: u32,
        /// 分辨率高。
        #[arg(long, default_value_t = 1080)]
        height: u32,
        /// 目标帧率。
        #[arg(long, default_value_t = 60)]
        fps: u32,
        /// 采集源（auto = 桌面采集没挂起就用它，否则用合成帧）。
        #[arg(long, value_enum, default_value_t = loopback::Source::Auto)]
        source: loopback::Source,
        /// 严格模式：必须用真实桌面采集，不允许退到合成帧。
        #[arg(long, default_value_t = false)]
        strict: bool,
        /// 码流类型。
        #[arg(long, value_enum, default_value_t = hw_loop::CodecArg::H264)]
        codec: hw_loop::CodecArg,
        /// 编码后端覆盖（省略时遵循 RC_ENCODER 环境变量或自动路由）。
        #[arg(long, value_enum)]
        encoder: Option<EncoderArg>,
    },
    /// 联调登录回归（探测 → 登录 → 设备列表，凭据不落盘）。
    AuthProbe {
        /// 服务器地址（默认 https://，本机调试可用 http://loopback）。
        #[arg(long)]
        origin: String,
        /// 账号邮箱。
        #[arg(long)]
        email: String,
        /// 账号密码。
        #[arg(long)]
        password: String,
    },
    /// 输出版本信息。
    Version,
}

/// 分发执行。
pub fn dispatch(cli: Cli) -> Result<ExitCode, String> {
    match cli.command {
        Command::Probe => {
            run_probe();
            Ok(ExitCode::SUCCESS)
        }
        Command::MemProbe => {
            let _ = mem_probe::run();
            Ok(ExitCode::SUCCESS)
        }
        Command::ProbeCaps => {
            let _ = probe_caps::run();
            Ok(ExitCode::SUCCESS)
        }
        Command::CaptureProbe {
            duration,
            settle,
            display,
            cursor,
        } => capture_probe::run(duration, settle, display, cursor).map(|()| ExitCode::SUCCESS),
        Command::HwLoop {
            width,
            height,
            fps,
            seconds,
            codec,
            tier,
            encoder,
            texture,
        } => hw_loop::run(hw_loop::HwLoopOpts {
            width,
            height,
            fps,
            seconds,
            codec,
            tier,
            encoder,
            texture,
        })
        .map(|()| ExitCode::SUCCESS),
        Command::DecodeSelftest {
            codec,
            size,
            frames,
            backend,
            json,
            min_psnr,
            min_psnr_uv,
            resize,
            encoder,
            strict_latency,
            no_readback,
        } => decode_selftest::run(decode_selftest::SelftestOpts {
            codec,
            size,
            frames,
            backend,
            json,
            min_psnr,
            min_psnr_uv,
            resize,
            encoder,
            strict_latency,
            no_readback,
        }),
        Command::DumpBitstream {
            codec,
            encoder,
            scenario,
            out,
        } => dump_bitstream::run(codec, encoder, scenario, out).map(|()| ExitCode::SUCCESS),
        Command::ConvBench {
            width,
            height,
            out_width,
            out_height,
            iterations,
        } => conv_bench::run(width, height, out_width, out_height, iterations)
            .map(|()| ExitCode::SUCCESS),
        Command::RelayCheck => relay_check::run().map(|()| ExitCode::SUCCESS),
        Command::PowerProbe {
            duration,
            wake,
            hold,
        } => power_probe::run(duration, wake, hold).map(|()| ExitCode::SUCCESS),
        Command::Loopback {
            duration,
            width,
            height,
            fps,
            source,
            strict,
            codec,
            encoder,
        } => loopback::run(loopback::LoopbackOpts {
            duration_s: duration,
            width,
            height,
            fps,
            source,
            strict,
            codec,
            encoder,
        })
        .map(|()| ExitCode::SUCCESS),
        Command::AuthProbe {
            origin,
            email,
            password,
        } => auth_probe::run(&origin, &email, &password).map(|()| ExitCode::SUCCESS),
        Command::Version => {
            println!("rc-cli {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// 硬件能力探测：D3D11 设备 / DXGI 输出 / MF 编解码 MFT / 真建真试出来的编解码能力。
fn run_probe() {
    println!("== D3D11 设备 ==");
    match rc_d3d11::probe::probe_device() {
        Ok(device) => println!(
            "  [{kind}] {desc} VID 0x{vid:04X} DID 0x{did:04X} 显存 {mem} MiB 特性级别 0x{fl:04X}",
            kind = match device.kind {
                rc_d3d11::DeviceKind::Hardware => "硬件",
                rc_d3d11::DeviceKind::Warp => "WARP",
            },
            desc = device.adapter_description,
            vid = device.vendor_id,
            did = device.device_id,
            mem = device.dedicated_video_memory_bytes / (1024 * 1024),
            fl = device.feature_level,
        ),
        Err(err) => println!("  探测失败：{err}"),
    }

    println!("== 显示输出（DXGI；坐标按本进程的 DPI 感知换算，只作参考）==");
    match rc_capture_win::probe::probe_outputs() {
        Ok(outputs) if outputs.is_empty() => println!("  （未发现任何输出）"),
        Ok(outputs) => {
            for output in outputs {
                println!(
                    "  {name}: {w}×{h} @({l},{t}) 旋转 {rot} [{}]",
                    if output.attached_to_desktop {
                        "已接入"
                    } else {
                        "未接入"
                    },
                    name = output.output_name,
                    w = output.desktop_rect.2 - output.desktop_rect.0,
                    h = output.desktop_rect.3 - output.desktop_rect.1,
                    l = output.desktop_rect.0,
                    t = output.desktop_rect.1,
                    rot = output.rotation,
                );
                println!("    所属适配器：{}", output.adapter_description);
            }
        }
        Err(err) => println!("  探测失败：{err}"),
    }

    // 被控端真正上报给控制端的两张表：可切换的显示器、主显示器的分辨率档位
    println!("== 显示器（被控端上报的，物理像素）==");
    let displays = rc_capture_win::list_online_displays();
    if displays.is_empty() {
        println!("  （没有接入桌面的显示器）");
    }
    for display in &displays {
        println!(
            "  {}{} ID {}：{}×{} @ ({}, {})",
            display.name,
            if display.is_main { " [主]" } else { "" },
            display.id,
            display.width,
            display.height,
            display.origin_x,
            display.origin_y,
        );
    }
    println!("== 分辨率档位（主显示器，从大到小）==");
    let modes = rc_capture_win::list_main_display_modes();
    if modes.is_empty() {
        println!("  （没查到可用的显示模式）");
    }
    for mode in &modes {
        println!("  {}×{}", mode.width, mode.height);
    }

    // 与登录 / 信令注册时自动附带给服务端的是同一份
    println!("== 本机硬件信息（上报给服务端的）==");
    let info = rc_client_core::platform::device_hardware_info();
    let or_dash = |text: &str| {
        if text.is_empty() {
            "—".to_string()
        } else {
            text.to_string()
        }
    };
    println!("  处理器：{}", or_dash(&info.cpu_model));
    println!(
        "  内存：{}",
        if info.total_memory_mb == 0 {
            "—".to_string()
        } else {
            format!("{} MB", info.total_memory_mb)
        }
    );
    println!("  系统版本：{}", or_dash(&info.os_version));
    println!("  显卡：{}", or_dash(&info.gpu_model));
    // 主网卡地址：始终上报（远程开机的唤醒地址也是它），找不到可用的物理网卡才是「—」
    println!("  网卡地址：{}", or_dash(&info.mac_address));
    println!(
        "  应用版本：{}",
        rc_client_core::platform::current_app_version()
    );

    for (title, list, result) in [
        (
            "视频编码 MFT",
            "编码",
            rc_encode_mf::probe::probe_encoders(),
        ),
        (
            "视频解码 MFT",
            "解码",
            rc_decode_mf::probe::probe_decoders(),
        ),
    ] {
        println!("== {title} ==");
        match result {
            Ok(mfts) if mfts.is_empty() => println!("  （未发现 MFT）"),
            Ok(mfts) => {
                for mft in mfts {
                    println!(
                        "  [{tag}] {name}",
                        tag = if mft.hardware { "硬件" } else { "软件" },
                        name = mft.friendly_name,
                    );
                }
            }
            Err(err) => println!("  {list}探测失败：{err}"),
        }
    }

    // 注册表里有什么 ≠ 用得了什么：真建编码器编一帧、真配解码器，再问显卡能不能硬解
    println!("== 编解码能力（真建真试） ==");
    print!(
        "{}",
        rc_platform_win::media_caps::describe(&rc_platform_win::media_caps::probed_or_probe())
    );
}
