//! 本机编解码能力：真建、真编、真配出来的多档能力表。
//!
//! core 选 codec 时问的就是这里上报的清单（`encode_capabilities` / `decode_capabilities`），
//! 所以每一项都必须是本机验证过的，不按型号猜、不照搬别的平台：
//!
//! - **编码**（被控端用）：对 AV1 / HEVC / H.264 各探两档。硬件档按分辨率阶梯从高档往低档
//!   试，每一级都真建编码器、真编一帧、认得出关键帧、码流是闭合 GOP 没有重排才算过，第一个
//!   过的高档就是这一档的上限；过不了的 codec 不列。软件档另量十几帧的耗时。
//! - **编码档的吞吐上限按实测报**：两档都拿「1080p 噪声帧、一次一帧」的中位耗时折算 px/s
//!   （留两成余量）。硬件档再和驱动自报、按 codec 的封顶取小——封顶和 core 的默认能力表一致
//!   （H.264 280M、HEVC 750M），只是封顶；开发机 GTX 970 的 HEVC 实测只有封顶的三分之一多，
//!   照封顶报 core 会给它选编不过来的高刷档。
//! - **编码档有就不列软件档**：core 选型时同一 codec 只看最好的一档，硬件档在，软件档永远
//!   轮不上；没有硬件档才探软件档、把它列出来兜底。
//! - **解码**（控制端用）：解码器按尺寸真配起来，取配得起来的最高一档。「是不是硬解」以
//!   **实测**为准——真解一段有分量的码流，量调用线程的 CPU 时间占墙钟时间的比例，走显卡时
//!   CPU 几乎不干活。不看 MFT 的注册标记（微软自家的解码器全标「软件」），也不能只问显卡
//!   （实测里 HEVC 扩展解码器明明显卡支持，却在 CPU 上解）。实测走显卡，再问显卡能硬解到
//!   多大的尺寸；实测走 CPU、或者本机编不出测试码流验证不了，一律报软件档。
//!
//! 探测结果进程内只算一次（`OnceLock`），core 另有磁盘缓存。建连热路径只读已算好的结果
//! （[`supports_hevc`]），探测没做完就当不支持，绝不在这里等——那是后台线程的活。

#![deny(missing_docs)]

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use rc_capture::{CapturedFrame, FrameTexture};
use rc_client_core::codec_selector::{
    default_hardware_caps_cache_path, load_hardware_caps_cache, save_hardware_caps_cache,
    HardwareCapsCacheEntry, HardwareCapsCacheKey,
};
use rc_encode::Encoder;
use rc_encode_amf::{probe_amf, AmfEncoder};
use rc_encode_nvenc::{probe_nvenc, NvencEncoder};
use rc_encode_vpl::{probe_vpl, VplEncoder};
use rc_encode_win::{
    select_backend_order, validate_access_unit, BackendKind, EncoderBackendChoice, GopInspector,
    GuardedEncoder, WIN_ENCODER_CACHE_EPOCH,
};
use rc_pipeline::{ChromaSubsampling, CodecCapability, LatencyTier};
use rc_types::{CaptureSeq, FrameKind, Resolution, Timestamp};
use windows::core::Interface;

/// 一次探测的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaCaps {
    /// 被控端用的编码能力：按 AV1 / HEVC / H.264 的顺序，每种一档（有硬件档就是硬件档，
    /// 没有才是软件档）。
    pub encode: Vec<CodecCapability>,
    /// 控制端用的解码能力：每种 codec 一档（能硬解就是硬件档）。
    pub decode: Vec<CodecCapability>,
    /// 探测过程的明细（每一档选了谁、没选上的为什么），诊断命令行打印用。
    pub notes: Vec<String>,
}

static CAPS: OnceLock<MediaCaps> = OnceLock::new();

/// 升级迁移一次性清理：当 `hardware-caps-win-v2.json` 尚不存在时删除旧版 `hardware-caps-cache.json`，
/// 确保在 `rc-client-core` 首次读取默认缓存前即失效老 MF 能力表（由 `register_all()` 最早阶段调用）。
pub(crate) fn invalidate_legacy_cache_if_migrating() {
    if crate::active_encoder_backend_choice() == EncoderBackendChoice::Auto
        && load_hardware_caps_cache(&win_caps_cache_path(), &win_caps_cache_key()).is_none()
    {
        let _ = std::fs::remove_file(default_hardware_caps_cache_path());
    }
}

/// Windows 原生编码架构（`win-enc-v2`）独立磁盘缓存路径。
///
/// 刻意与 `rc-client-core` 自身读写的 `hardware-caps-cache.json` 隔离，
/// 避免双方缓存键不一致引起反复覆盖抖动；首次从老版本迁移且 `win-enc-v2` 缓存缺失时，
/// 同步清理旧 `hardware-caps-cache.json`，确保 `rc-client-core` 不会命中过期 MF 能力表。
fn win_caps_cache_path() -> std::path::PathBuf {
    default_hardware_caps_cache_path().with_file_name("hardware-caps-win-v2.json")
}

/// 构造带 Windows 原生编码架构代次指纹与主显示适配器标识的能力缓存键。
///
/// 适配器信息经纯 DXGI `probe_primary_adapter_info` 获取，绝不调用 `D3D11CreateDevice`，
/// 确保主进程缓存命中时不加载显卡用户态驱动（UMD）。
fn win_caps_cache_key() -> HardwareCapsCacheKey {
    let mut key = HardwareCapsCacheKey::current_default();
    key.driver_version = format!("{}|{}", key.driver_version, WIN_ENCODER_CACHE_EPOCH);
    if let Some(adapter) = rc_d3d11::probe::probe_primary_adapter_info() {
        key.gpu_id = format!(
            "{:04x}:{:04x}:{}",
            adapter.vendor_id, adapter.device_id, adapter.description
        );
    }
    key
}

/// 从 Windows 原生能力磁盘缓存（`hardware-caps-win-v2.json`）读出能力表：命中说明之前的
/// 探测（本进程兜底或探测子进程）已经完成，直接复用——主进程不再加载媒体栈
/// （显卡驱动用户态堆与 MFT 是待机内存的大头）。
///
/// 当通过 `RC_ENCODER` / `--encoder` 显式覆盖为非 `Auto` 后端时，强制绕过磁盘缓存，
/// 防止 A/B 对照测试误读或污染默认能力缓存。
fn load_caps_from_core_cache() -> Option<MediaCaps> {
    if crate::active_encoder_backend_choice() != EncoderBackendChoice::Auto {
        return None;
    }
    let path = win_caps_cache_path();
    let entry: HardwareCapsCacheEntry = load_hardware_caps_cache(&path, &win_caps_cache_key())?;
    Some(MediaCaps {
        encode: entry.encode_caps,
        decode: entry.decode_caps,
        notes: vec![format!(
            "来自磁盘缓存（hardware-caps-win-v2.json · {WIN_ENCODER_CACHE_EPOCH}）"
        )],
    })
}

/// 把探测结果写进磁盘缓存（供下次启动直接读、免探测）；返回是否实际写入。
///
/// 同步刷新 `hardware-caps-win-v2.json` 与 `rc-client-core` 的默认缓存文件，
/// 保证两层缓存版本一致、不发生互相覆盖抖动。
pub fn save_caps_to_core_cache(caps: &MediaCaps) -> bool {
    if crate::active_encoder_backend_choice() != EncoderBackendChoice::Auto {
        return false;
    }
    let win_entry = HardwareCapsCacheEntry::new(
        win_caps_cache_key(),
        caps.encode.clone(),
        caps.decode.clone(),
        rc_pipeline::platform_refinement_capability(),
    );
    let core_entry = HardwareCapsCacheEntry::new(
        HardwareCapsCacheKey::current_default(),
        caps.encode.clone(),
        caps.decode.clone(),
        rc_pipeline::platform_refinement_capability(),
    );
    let ok_win = save_hardware_caps_cache(&win_caps_cache_path(), &win_entry).is_ok();
    let _ = save_hardware_caps_cache(&default_hardware_caps_cache_path(), &core_entry);
    ok_win
}

/// 让外部探测进程（`rc-cli probe-caps`）跑一次真探测并把结果写进缓存；等待其退出。
///
/// rc-cli 与主程序同目录分发；找不到、超时或失败都返回 `false`，调用方回退到
/// 本进程探测（稳定性优先，不赌外部进程一定在）。
fn spawn_probe_child_and_wait() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    let cli = dir.join("rc-cli.exe");
    if !cli.is_file() {
        return false;
    }
    let Ok(mut child) = std::process::Command::new(&cli)
        .arg("probe-caps")
        .env_remove("RC_ENCODER")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    // 真探测要 3-6 秒；超过 90 秒视为异常，终止子进程并回退本进程探测。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// 探测顺序：压缩效率高的在前（和 core 的倾向一致），只为清单和日志好读。
const CODECS: [rc_encode::Codec; 3] = [
    rc_encode::Codec::Av1,
    rc_encode::Codec::Hevc,
    rc_encode::Codec::H264,
];

/// 硬件编码档的分辨率阶梯，高档在前。4K（4096×2304）是 H.264 的规范上限，也是这里对
/// 硬件编码的保守封顶；AV1 硬编还新，封顶到 3840×2160。
const ENCODE_HW_LADDER: [Resolution; 3] = [
    Resolution::new(4096, 2304),
    Resolution::new(2560, 1440),
    Resolution::new(1920, 1080),
];
const ENCODE_HW_LADDER_AV1: [Resolution; 3] = [
    Resolution::new(3840, 2160),
    Resolution::new(2560, 1440),
    Resolution::new(1920, 1080),
];
/// 解码档的分辨率阶梯：HEVC / AV1 多探一级 5K（5120×2880，Retina 主机的画面），
/// H.264 规范上到不了。
const DECODE_LADDER: [Resolution; 3] = [
    Resolution::new(4096, 2304),
    Resolution::new(2560, 1440),
    Resolution::new(1920, 1080),
];
const DECODE_LADDER_5K: [Resolution; 4] = [
    Resolution::new(5120, 2880),
    Resolution::new(4096, 2304),
    Resolution::new(2560, 1440),
    Resolution::new(1920, 1080),
];
/// 软件档的分辨率封顶（1080p）：CPU 编码扛不动更大的画面，软件解码 4K 同样不现实。
const SOFTWARE_MAX: Resolution = Resolution::new(1920, 1080);
/// 硬件解码档的保守吞吐上限（px/s），依次是 H.264 / HEVC / AV1。H.264 280M、HEVC 750M 和
/// core 的默认能力表一致（HEVC 是 core v0.2.15 的高刷预算——控制端报小了，Retina 主机的
/// 3K@120 HEVC 流会被按双端较小值降档）；AV1 沿用原值。这是常量不是实测：实测只回答
/// 「解的时候走不走显卡」，吞吐按「显卡有这种 codec 的硬解就这么快」算。
const DECODE_HW_PIXEL_RATE: [u64; 3] = [280_000_000, 750_000_000, 400_000_000];
/// 软件解码档的保守吞吐上限（px/s，约 1080p30）。
const DECODE_SW_PIXEL_RATE: u64 = 62_000_000;
/// 实测解码用的码流规格：720p、60 帧。帧数要够多——线程的 CPU 时间按系统时钟节拍记账
/// （十几毫秒一跳），解得太少，显卡解码和软件解码在数字上分不开。
const DECODE_PROBE_SIZE: Resolution = Resolution::new(1280, 720);
const DECODE_PROBE_FRAMES: u8 = 60;

fn codec_index(codec: rc_encode::Codec) -> usize {
    match codec {
        rc_encode::Codec::H264 => 0,
        rc_encode::Codec::Hevc => 1,
        rc_encode::Codec::Av1 => 2,
    }
}

fn encode_ladder(codec: rc_encode::Codec) -> &'static [Resolution] {
    match codec {
        rc_encode::Codec::Av1 => &ENCODE_HW_LADDER_AV1,
        _ => &ENCODE_HW_LADDER,
    }
}

fn decode_ladder(codec: rc_encode::Codec) -> &'static [Resolution] {
    match codec {
        rc_encode::Codec::H264 => &DECODE_LADDER,
        _ => &DECODE_LADDER_5K,
    }
}

/// 已探测好的结果；还没探测完返回 `None`。建连热路径只用这个，不等待。
pub fn probed() -> Option<&'static MediaCaps> {
    CAPS.get()
}

/// 取探测结果，没有就在当前线程探测一次。后台探测线程和诊断命令行用。
pub fn probed_or_probe() -> &'static MediaCaps {
    CAPS.get_or_init(|| {
        // 命中磁盘缓存就复用：主进程不加载媒体栈（显卡驱动与 MFT 是待机内存的
        // 大头），真探测挪到探测子进程（rc-cli probe-caps）里跑完即退。
        load_caps_from_core_cache().unwrap_or_else(|| {
            // 首次从旧 MF 升级至 win-enc-v2 且新缓存不存在时，清除陈旧的 core 默认缓存防止命中旧表。
            invalidate_legacy_cache_if_migrating();
            if crate::active_encoder_backend_choice() == EncoderBackendChoice::Auto
                && spawn_probe_child_and_wait()
            {
                if let Some(caps) = load_caps_from_core_cache() {
                    return caps;
                }
            }
            // 兜底：探测子进程不可用（缺失 / 超时 / 失败）或显式指定了 RC_ENCODER 覆盖时在本进程真探测。
            let caps = probe();
            let _ = save_caps_to_core_cache(&caps);
            caps
        })
    })
}

/// 本机的 HEVC 硬件路径是不是两头都通：**编码和解码都有硬件档**才算。
///
/// core 只有这一个布尔值，却在两种角色里含义不同：被控端拿它当「能不能按请求出 HEVC」
/// （响应 `SetCodec` / `SetStream` 里的 hevc、给菜单加 HiDPI 预设），控制端拿它当「能不能收
/// HEVC」（参与 `client_supports_hevc`：超出 H.264 高刷甜点区时自动切 HEVC、手动选 HEVC）。
/// 所以只能有一头的机器必须说「不支持」——开发机就是能硬编 HEVC、解码却在 CPU 上，要是
/// 只看编码就报支持，它做控制端时会在高分辨率高帧率下自动切到 HEVC，然后落在 CPU 上解码。
///
/// 说「不支持」在被控端那头只影响按请求切换和 HiDPI 预设：会话开始时 core 按双方能力表
/// 自动选型（`select_codec_plan`）走的是另一条路，不看这个值，能硬解 HEVC 的对端照样用得上
/// 本机的 HEVC 硬编。
pub fn supports_hevc() -> bool {
    probed().is_some_and(has_hardware_hevc)
}

/// 这份能力表里 HEVC 是不是编码、解码都有硬件档。
fn has_hardware_hevc(caps: &MediaCaps) -> bool {
    let hardware_hevc = |caps: &[CodecCapability]| {
        caps.iter()
            .any(|cap| cap.codec == rc_encode::Codec::Hevc && cap.hardware)
    };
    hardware_hevc(&caps.encode) && hardware_hevc(&caps.decode)
}

/// 探测本机编解码能力（会真建编码器、真编几帧、真配解码器，要几百毫秒到几秒）。
pub fn probe() -> MediaCaps {
    let mut caps = MediaCaps::default();
    let device = rc_d3d11::SharedDevice::get().ok();
    caps.notes.push(match device.as_ref() {
        Some(device) => format!(
            "D3D11 设备：{:?}（{:?} 是软件光栅化，没有硬件编解码）",
            device.kind(),
            rc_d3d11::DeviceKind::Warp
        ),
        None => "没有 D3D11 设备：只能软件档".to_string(),
    });
    for codec in CODECS {
        probe_encode(codec, device.as_ref(), &mut caps);
        probe_decode(codec, device.as_deref(), &mut caps);
    }
    caps
}

/// 自测用的编码配置：帧率 30，码率按分辨率给（探测问的是「行不行」，不是画质）。
fn probe_config(codec: rc_encode::Codec, size: Resolution) -> rc_encode::EncoderConfig {
    rc_encode::EncoderConfig {
        codec,
        resolution: size,
        fps: 30,
        bitrate_bps: if size.width >= 2560 {
            16_000_000
        } else {
            6_000_000
        },
        ..rc_encode::EncoderConfig::default()
    }
}

/// 硬件编码按 codec 的吞吐封顶（px/s，依次为 H.264 / HEVC / AV1，与 core 默认表一致）。
const ENCODE_HW_PIXEL_RATE_CEILING: [u64; 3] = [280_000_000, 750_000_000, 400_000_000];
/// 原生编码器真实吞吐探测帧数（含 2 帧预热 + 10 帧采样，防首帧冷启动偏慢失真）。
const NATIVE_PROBE_FRAMES: usize = 12;

/// 生成确定性伪噪声 NV12 画面（高空间复杂度，迫使硬件编码器真实做满运动/变换工作）。
fn synth_nv12_noise(width: u32, height: u32, seed: u32) -> Vec<u8> {
    let y_len = (width as usize) * (height as usize);
    let uv_len = y_len / 2;
    let mut buf = vec![128u8; y_len + uv_len];
    let mut state = seed.wrapping_mul(0x9E37_79B9) ^ 0xA5A5_5A5A;
    for b in &mut buf[..y_len] {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        // 有限范围亮度 16..=235，符合 BT.709 Studio Range
        *b = 16 + ((state as u8) % 220);
    }
    buf
}

/// 实测原厂原生硬件编码器（NVENC / Intel oneVPL / AMD AMF）：
/// 1. 先走轻量 `probe_*` 查支持与最大分辨率；
/// 2. 真建编码器并经 [`GuardedEncoder`] 编 12 帧 1080p 噪声帧；
/// 3. 核验真实码流（`validate_access_unit` + `GopInspector` 闭合无 B 帧）与中位编码耗时，
///    折算保守 `max_pixel_rate`（留 20% 余量并与 codec 封顶取小，彻底杜绝 M8 虚高）。
fn probe_native_encode(
    backend: BackendKind,
    device: &Arc<rc_d3d11::SharedDevice>,
    codec: rc_encode::Codec,
    caps: &mut MediaCaps,
) -> bool {
    let ladder_top = encode_ladder(codec)[0];
    let probed_max = match backend {
        BackendKind::Nvenc => probe_nvenc(codec).ok().map(|p| (p.max_width, p.max_height)),
        BackendKind::Vpl => probe_vpl(device, codec).map(|p| (p.max_width, p.max_height)),
        BackendKind::Amf => probe_amf(device, codec).map(|p| (p.max_width, p.max_height)),
        BackendKind::MediaFoundation => None,
    };
    let Some((raw_max_w, raw_max_h)) = probed_max else {
        caps.notes.push(format!(
            "{codec:?} 编码·原生({}): 驱动/硬件不支持",
            backend.as_str()
        ));
        return false;
    };

    let max_w = raw_max_w.min(ladder_top.width);
    let max_h = raw_max_h.min(ladder_top.height);
    let test_size = Resolution::new(max_w.min(1920), max_h.min(1080)).to_even();
    let cfg = probe_config(codec, test_size);

    let mut enc: Box<dyn Encoder> = match backend {
        BackendKind::Nvenc => match NvencEncoder::try_new(cfg) {
            Ok(e) => Box::new(GuardedEncoder::new(e, None)),
            Err(err) => {
                caps.notes
                    .push(format!("{codec:?} 编码·原生(nvenc) 真建失败：{err:?}"));
                return false;
            }
        },
        BackendKind::Vpl => match VplEncoder::new(Arc::clone(device), cfg) {
            Ok(e) => Box::new(GuardedEncoder::new(e, None)),
            Err(err) => {
                caps.notes
                    .push(format!("{codec:?} 编码·原生(onevpl) 真建失败：{err:?}"));
                return false;
            }
        },
        BackendKind::Amf => match AmfEncoder::new(Arc::clone(device), cfg) {
            Ok(e) => Box::new(GuardedEncoder::new(e, None)),
            Err(err) => {
                caps.notes
                    .push(format!("{codec:?} 编码·原生(amf) 真建失败：{err:?}"));
                return false;
            }
        },
        BackendKind::MediaFoundation => return false,
    };

    // 创建 2 张交替噪声 NV12 纹理，避免触发同纹理在途拦截。
    let tex0 = match device.create_nv12_texture_with_data(
        test_size.width,
        test_size.height,
        &synth_nv12_noise(test_size.width, test_size.height, 1),
    ) {
        Ok(t) => t,
        Err(err) => {
            caps.notes.push(format!(
                "{codec:?} 编码·原生({}) 探测纹理创建失败：{err}",
                backend.as_str()
            ));
            return false;
        }
    };
    let tex1 = match device.create_nv12_texture_with_data(
        test_size.width,
        test_size.height,
        &synth_nv12_noise(test_size.width, test_size.height, 2),
    ) {
        Ok(t) => t,
        Err(err) => {
            caps.notes.push(format!(
                "{codec:?} 编码·原生({}) 探测纹理创建失败：{err}",
                backend.as_str()
            ));
            return false;
        }
    };

    let mut gop = GopInspector::new(codec);
    let mut sample_us = Vec::with_capacity(NATIVE_PROBE_FRAMES);
    let mut idr_seen = 0u32;

    for idx in 0..NATIVE_PROBE_FRAMES {
        let tex = if idx.is_multiple_of(2) { &tex0 } else { &tex1 };
        let ts_us = (idx as u32).saturating_mul(33_333);
        let frame = CapturedFrame {
            texture: FrameTexture::D3D11(Interface::as_raw(tex)),
            timestamp: Timestamp(ts_us),
            dirty: None,
            seq: CaptureSeq((idx + 1) as u64),
            is_repeat: false,
            resource_guard: None,
        };
        let deadline = Timestamp(ts_us.wrapping_add(200_000));
        let t0 = Instant::now();
        let encoded = match enc.encode(&frame, idx == 0, deadline) {
            Ok(f) => f,
            Err(err) => {
                caps.notes.push(format!(
                    "{codec:?} 编码·原生({}) 第 {idx} 帧自测失败：{err}",
                    backend.as_str()
                ));
                return false;
            }
        };
        let elapsed_us = t0.elapsed().as_micros().max(1) as u64;
        if idx >= 2 {
            sample_us.push(elapsed_us);
        }
        if let Err(err) = validate_access_unit(codec, &encoded.data) {
            caps.notes.push(format!(
                "{codec:?} 编码·原生({}) 码流格式非法：{err}",
                backend.as_str()
            ));
            return false;
        }
        if encoded.kind == FrameKind::Idr {
            idr_seen += 1;
        }
        gop.feed(&encoded.data);
    }

    let summary = gop.summary();
    if idr_seen == 0 || !summary.is_closed() {
        caps.notes.push(format!(
            "{codec:?} 编码·原生({}) GOP 核对不通过（idr={idr_seen}, bi={}, cra={}, leading={}, hidden={}）",
            backend.as_str(),
            summary.slices.bi,
            summary.clean_keyframes,
            summary.leading_slices,
            summary.hidden_keyframes,
        ));
        return false;
    }

    sample_us.sort_unstable();
    let median_us = sample_us
        .get(sample_us.len() / 2)
        .copied()
        .unwrap_or(8_000)
        .max(250);
    let pixels_per_frame = u64::from(test_size.width) * u64::from(test_size.height);
    // 实测吞吐留 20% 安全余量，并与 codec 封顶取小（防 M8 过估导致 P 帧 25ms 超时掉帧）
    let measured_px_s = pixels_per_frame
        .saturating_mul(800_000)
        .checked_div(median_us)
        .unwrap_or(0);
    let ceiling = ENCODE_HW_PIXEL_RATE_CEILING[codec_index(codec)];
    let pixel_rate = measured_px_s.clamp(62_000_000, ceiling);

    caps.encode.push(CodecCapability {
        codec,
        hardware: true,
        max_width: max_w,
        max_height: max_h,
        max_pixel_rate: pixel_rate,
        screen_content_tools: false,
        chroma: ChromaSubsampling::Yuv420,
        latency_tier: LatencyTier::UltraLow,
    });
    caps.notes.push(format!(
        "{codec:?} 编码·原生({})：{}×{}，中位 {:.2} ms/帧 → 上限 {} px/s（封顶 {}）；闭合 GOP（IDR={}，P={}，B={}）",
        backend.as_str(),
        max_w,
        max_h,
        median_us as f64 / 1000.0,
        pixel_rate,
        ceiling,
        idr_seen,
        summary.slices.inter,
        summary.slices.bi,
    ));
    true
}

fn probe_encode(
    codec: rc_encode::Codec,
    device: Option<&Arc<rc_d3d11::SharedDevice>>,
    caps: &mut MediaCaps,
) {
    let choice = crate::active_encoder_backend_choice();
    let hw_dev = device.filter(|d| d.kind() == rc_d3d11::DeviceKind::Hardware);
    let vendor_id = hw_dev.map_or(0, |d| d.adapter_info().vendor_id);
    let order = select_backend_order(vendor_id, choice);

    let mut try_mf = false;
    for backend in order {
        match backend {
            BackendKind::Nvenc | BackendKind::Vpl | BackendKind::Amf => {
                if let Some(dev) = hw_dev {
                    if probe_native_encode(backend, dev, codec, caps) {
                        return;
                    }
                } else {
                    caps.notes.push(format!(
                        "{codec:?} 编码·原生({})：无硬件 D3D11 设备，跳过",
                        backend.as_str()
                    ));
                }
            }
            BackendKind::MediaFoundation => {
                try_mf = true;
            }
        }
    }

    if !try_mf {
        return;
    }
    for size in encode_ladder(codec) {
        let result = rc_encode_mf::probe_encoder(
            probe_config(codec, *size),
            rc_encode_mf::EncoderTier::Hardware,
        );
        match result {
            Ok(probe) => {
                caps.encode.push(CodecCapability {
                    codec,
                    hardware: true,
                    max_width: size.width,
                    max_height: size.height,
                    max_pixel_rate: probe.pixel_rate,
                    screen_content_tools: false,
                    chroma: ChromaSubsampling::Yuv420,
                    latency_tier: LatencyTier::UltraLow,
                });
                caps.notes.push(format!(
                    "{codec:?} 编码·硬件：{} @ {}×{}，上限 {} px/s（{}）；{}；{}",
                    probe.info.mft,
                    size.width,
                    size.height,
                    probe.pixel_rate,
                    describe_pixel_rate(&probe),
                    describe_burst_plan(probe.burst),
                    describe_gop(probe.gop)
                ));
                return;
            }
            Err(err) => {
                tracing::warn!(
                    "[caps] {codec:?} 编码·硬件 {}×{} 自测失败：{err}",
                    size.width,
                    size.height
                );
                caps.notes.push(format!(
                    "{codec:?} 编码·硬件 {}×{} 不行：{err}",
                    size.width, size.height
                ));
            }
        }
    }
    let result = rc_encode_mf::probe_encoder(
        probe_config(codec, SOFTWARE_MAX),
        rc_encode_mf::EncoderTier::Software,
    );
    match result {
        Ok(probe) => {
            caps.encode.push(CodecCapability {
                codec,
                hardware: false,
                max_width: SOFTWARE_MAX.width,
                max_height: SOFTWARE_MAX.height,
                max_pixel_rate: probe.pixel_rate,
                screen_content_tools: false,
                chroma: ChromaSubsampling::Yuv420,
                latency_tier: LatencyTier::Normal,
            });
            caps.notes.push(format!(
                "{codec:?} 编码·软件：{} @ 1080p，实测上限 {} px/s；{}",
                probe.info.mft,
                probe.pixel_rate,
                describe_gop(probe.gop)
            ));
        }
        Err(err) => {
            tracing::warn!("[caps] {codec:?} 编码·软件自测失败：{err}");
            caps.notes.push(format!("{codec:?} 编码·软件不行：{err}"));
        }
    }
}

fn probe_decode(
    codec: rc_encode::Codec,
    device: Option<&rc_d3d11::SharedDevice>,
    caps: &mut MediaCaps,
) {
    let ladder = decode_ladder(codec);
    // 解码器配得起来的最高一档
    let mut configured = None;
    for size in ladder {
        match rc_decode_mf::probe_decoder_at(codec, *size) {
            Ok(info) => {
                configured = Some((*size, info));
                break;
            }
            Err(err) => caps.notes.push(format!(
                "{codec:?} 解码 {}×{} 配不起来：{err}",
                size.width, size.height
            )),
        }
    }
    let Some((ceiling, info)) = configured else {
        caps.notes
            .push(format!("{codec:?} 解码：本机没有能用的解码器"));
        return;
    };
    // 实测：真解一段有分量的码流，看解码是不是真走显卡
    let measured_on_gpu = match decode_in_practice(codec) {
        Ok(measure) => {
            let per_frame =
                |total: std::time::Duration| rc_win32core::per_call_ms(total, measure.calls);
            caps.notes.push(format!(
                "{codec:?} 解码实测（{} 解 {} 帧）：CPU {:.2} ms/帧 · 墙钟 {:.2} ms/帧 → {}",
                info.mft,
                measure.calls,
                per_frame(measure.cpu),
                per_frame(measure.wall),
                if measure.runs_off_cpu() {
                    "走显卡"
                } else {
                    "走 CPU"
                }
            ));
            measure.runs_off_cpu()
        }
        Err(reason) => {
            caps.notes.push(format!(
                "{codec:?} 解码：{reason}——验证不了是否走显卡，按软件档报"
            ));
            false
        }
    };
    // 实测走显卡，才去问显卡能硬解到多大的尺寸；上限不能超过解码器配得起来的那一档
    let hardware_max = if measured_on_gpu {
        device.and_then(|device| rc_decode_mf::gpu_decode_ceiling(codec, &info, device, ladder))
    } else {
        None
    };
    let Some(cap) = decide_decode(codec, Some(ceiling), hardware_max) else {
        return;
    };
    caps.notes.push(if cap.hardware {
        format!(
            "{codec:?} 解码·硬件：{} @ {}×{}",
            info.mft, cap.max_width, cap.max_height
        )
    } else {
        format!(
            "{codec:?} 解码·软件：{} @ {}×{}",
            info.mft, cap.max_width, cap.max_height
        )
    });
    caps.decode.push(cap);
}

/// 实测解码：编一段测试码流、真解一遍，返回量出来的数。编不出测试码流、或者一帧都解不出，
/// 返回原因。
fn decode_in_practice(
    codec: rc_encode::Codec,
) -> std::result::Result<rc_decode_mf::DecodeMeasure, String> {
    let stream = rc_encode_mf::encode_test_stream(codec, DECODE_PROBE_SIZE, DECODE_PROBE_FRAMES)
        .map_err(|err| format!("本机编不出 {:?} 测试码流（{err}）", codec))?;
    rc_decode_mf::measure_decode(codec, DECODE_PROBE_SIZE, &stream)
        .map_err(|err| format!("测试码流解不出来（{err}）"))
}

/// 解码档怎么定：`decoder_max` 是解码器配得起来的最高一档，`gpu_max` 是显卡能硬解的最高一档
/// （没有就是 `None`）。两样都有 → 硬件档，上限逐边取两者里低的；显卡硬解不了 → 软件档，
/// 封顶 1080p。解码器都没有就返回 `None`。
fn decide_decode(
    codec: rc_encode::Codec,
    decoder_max: Option<Resolution>,
    gpu_max: Option<Resolution>,
) -> Option<CodecCapability> {
    let decoder_max = decoder_max?;
    Some(match gpu_max {
        Some(gpu) => CodecCapability {
            codec,
            hardware: true,
            max_width: gpu.width.min(decoder_max.width),
            max_height: gpu.height.min(decoder_max.height),
            max_pixel_rate: DECODE_HW_PIXEL_RATE[codec_index(codec)],
            screen_content_tools: false,
            chroma: ChromaSubsampling::Yuv420,
            // AV1 硬解的延迟比 H.264 / HEVC 略高（和 macOS 侧的上报一致）
            latency_tier: if codec == rc_encode::Codec::Av1 {
                LatencyTier::Low
            } else {
                LatencyTier::UltraLow
            },
        },
        None => CodecCapability {
            codec,
            hardware: false,
            max_width: decoder_max.width.min(SOFTWARE_MAX.width),
            max_height: decoder_max.height.min(SOFTWARE_MAX.height),
            max_pixel_rate: DECODE_SW_PIXEL_RATE,
            screen_content_tools: false,
            chroma: ChromaSubsampling::Yuv420,
            latency_tier: LatencyTier::Normal,
        },
    })
}

/// 硬件编码档的吞吐上限是怎么来的（探测明细用；规则见 `rc_encode_mf` 的
/// `hardware_pixel_rate`）：实测、按型号说的（驱动自报与封顶取小）两者再取小。
fn describe_pixel_rate(probe: &rc_encode_mf::EncoderProbe) -> String {
    let measured = probe
        .measured_pixel_rate
        .map_or("没量到".to_string(), |rate| format!("实测 {rate}"));
    let reported = probe
        .info
        .reported_pixel_rate
        .map_or("没报".to_string(), |rate| format!("自报 {rate}"));
    format!(
        "1080p 噪声帧 {measured}，按型号 {}（驱动{reported}），取小",
        probe.info.pixel_rate()
    )
}

/// 突发上限方案的一句话说明（探测明细用；方案怎么量出来的见 `rc_encode_mf::BurstPlan`）。
fn describe_burst_plan(plan: rc_encode_mf::BurstPlan) -> String {
    match plan {
        rc_encode_mf::BurstPlan::Vbv(window_ms) => format!(
            "突发上限 VBV {window_ms} ms（实测：首帧不缩、单帧在 Pacer 上限内、码率不比默认差）"
        ),
        rc_encode_mf::BurstPlan::Default => "突发上限：默认码控（实测设 VBV 没好处）".to_string(),
        rc_encode_mf::BurstPlan::Unchecked => "突发上限：没测过，默认码控".to_string(),
    }
}

/// GOP 核对的一句话说明（探测明细用；怎么核的见 `rc_encode_mf::GopInspector`）。
fn describe_gop(gop: Option<rc_encode_mf::GopSummary>) -> String {
    match gop {
        Some(gop) if gop.is_closed() => format!("闭合 GOP（实测 {gop}）"),
        // 探测不放行不闭合的档，这一支只防以后有人改了放行条件
        Some(gop) => format!("不是闭合 GOP（实测 {gop}）"),
        None => "GOP 没核对上".to_string(),
    }
}

/// 把探测结果写成一行一层的说明（诊断命令行打印用）。
pub fn describe(caps: &MediaCaps) -> String {
    let line = |cap: &CodecCapability| {
        format!(
            "{:?} {} {}×{} {} px/s",
            cap.codec,
            if cap.hardware { "硬件" } else { "软件" },
            cap.max_width,
            cap.max_height,
            cap.max_pixel_rate
        )
    };
    let mut out = String::from("编码能力（被控端用）：\n");
    if caps.encode.is_empty() {
        out.push_str("  （没有能用的编码器）\n");
    }
    for cap in &caps.encode {
        out.push_str(&format!("  {}\n", line(cap)));
    }
    out.push_str("解码能力（控制端用）：\n");
    if caps.decode.is_empty() {
        out.push_str("  （没有能用的解码器）\n");
    }
    for cap in &caps.decode {
        out.push_str(&format!("  {}\n", line(cap)));
    }
    out.push_str("探测明细：\n");
    for note in &caps.notes {
        out.push_str(&format!("  {note}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rc_encode::Codec;

    fn decode(
        codec: Codec,
        decoder: Option<(u32, u32)>,
        gpu: Option<(u32, u32)>,
    ) -> Option<CodecCapability> {
        let size = |pair: Option<(u32, u32)>| pair.map(|(w, h)| Resolution::new(w, h));
        decide_decode(codec, size(decoder), size(gpu))
    }

    #[test]
    fn decode_is_hardware_only_when_the_gpu_can_do_it_at_a_size_the_decoder_accepts() {
        // GTX 970 的样子：解码器配到 5K，显卡硬解只到 4K → 硬件档、上限 4K
        let cap = decode(Codec::Hevc, Some((5120, 2880)), Some((4096, 2304))).unwrap();
        assert!(cap.hardware);
        assert_eq!((cap.max_width, cap.max_height), (4096, 2304));
        // HEVC 硬件解码档 750M：和 core 的默认能力表一致（core v0.2.15 的高刷预算）
        assert_eq!(cap.max_pixel_rate, 750_000_000);
        assert_eq!(cap.latency_tier, LatencyTier::UltraLow);
        // 显卡能到 5K，解码器只配得起 4K → 上限取低的那个
        let cap = decode(Codec::Hevc, Some((4096, 2304)), Some((5120, 2880))).unwrap();
        assert!(cap.hardware);
        assert_eq!((cap.max_width, cap.max_height), (4096, 2304));
        // AV1 硬解的延迟档
        let cap = decode(Codec::Av1, Some((4096, 2304)), Some((3840, 2160))).unwrap();
        assert!(cap.hardware);
        assert_eq!(cap.latency_tier, LatencyTier::Low);
        assert_eq!(cap.max_pixel_rate, 400_000_000);
    }

    #[test]
    fn decode_falls_back_to_software_capped_at_1080p() {
        // 没有 AV1 解码档的显卡 + 装了 AV1 解码扩展：软件档
        let cap = decode(Codec::Av1, Some((4096, 2304)), None).unwrap();
        assert!(!cap.hardware);
        assert_eq!((cap.max_width, cap.max_height), (1920, 1080));
        assert_eq!(cap.max_pixel_rate, DECODE_SW_PIXEL_RATE);
        assert_eq!(cap.latency_tier, LatencyTier::Normal);
        // 解码器本身只配得起 720p：按 720p，不往上抬
        let cap = decode(Codec::H264, Some((1280, 720)), None).unwrap();
        assert_eq!((cap.max_width, cap.max_height), (1280, 720));
        // 显卡能硬解 4K，但解码器只认 1080p：硬解按 1080p 算
        let cap = decode(Codec::H264, Some((1920, 1080)), Some((4096, 2304))).unwrap();
        assert!(cap.hardware);
        assert_eq!((cap.max_width, cap.max_height), (1920, 1080));
        // 解码器根本没有：不列
        assert!(decode(Codec::H264, None, Some((1920, 1080))).is_none());
        assert!(decode(Codec::H264, None, None).is_none());
    }

    #[test]
    fn ladders_start_high_and_av1_encode_is_capped_below_4k() {
        assert_eq!(encode_ladder(Codec::H264)[0], Resolution::new(4096, 2304));
        assert_eq!(encode_ladder(Codec::Av1)[0], Resolution::new(3840, 2160));
        // H.264 规范上到不了 5K，解码阶梯不探 5K；HEVC / AV1 探
        assert_eq!(decode_ladder(Codec::H264)[0], Resolution::new(4096, 2304));
        assert_eq!(decode_ladder(Codec::Hevc)[0], Resolution::new(5120, 2880));
        assert_eq!(decode_ladder(Codec::Av1).len(), 4);
    }

    /// 拼一条能力项（硬件档、4K，像素率无所谓）。
    fn tier(codec: Codec, hardware: bool) -> CodecCapability {
        let mut cap = decode(codec, Some((4096, 2304)), None).unwrap();
        cap.hardware = hardware;
        cap
    }

    #[test]
    fn hevc_counts_as_supported_only_when_both_sides_have_a_hardware_tier() {
        let mut caps = MediaCaps::default();
        assert!(!has_hardware_hevc(&caps), "空的当然不算");
        // 只有软件档：不算
        caps.encode.push(tier(Codec::Hevc, false));
        caps.decode.push(tier(Codec::Hevc, false));
        assert!(!has_hardware_hevc(&caps));
        // 开发机的样子：能硬编、不能硬解。控制端会拿这个值当「能收 HEVC」，所以不能报支持
        caps.encode.push(tier(Codec::Hevc, true));
        assert!(!has_hardware_hevc(&caps), "只有编码一头是硬件档，不算");
        // 只有解码一头是硬件档：被控端会拿这个值当「能按请求出 HEVC」，同样不算
        caps.encode.pop();
        caps.decode.push(tier(Codec::Hevc, true));
        assert!(!has_hardware_hevc(&caps));
        // 两头都有：算
        caps.encode.push(tier(Codec::Hevc, true));
        assert!(has_hardware_hevc(&caps));
        // 别的 codec 的硬件档不掺和
        caps.encode.retain(|cap| cap.codec == Codec::H264);
        caps.decode.push(tier(Codec::Av1, true));
        caps.decode.push(tier(Codec::H264, true));
        assert!(!has_hardware_hevc(&caps));
    }
}
