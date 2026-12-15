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
//! 探测结果进程内以可刷新快照缓存（`RwLock<Option<Arc<MediaCaps>>>`），core 另有磁盘缓存。
//! 建连热路径只读已算好的结果（[`supports_hevc`]），探测没做完就当不支持，绝不在这里等——那是后台线程的活。

#![deny(missing_docs)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use rc_capture::{CapturedFrame, FrameTexture};
use rc_client_core::codec_selector::{
    default_hardware_caps_cache_path, load_hardware_caps_cache, save_hardware_caps_cache,
    HardwareCapsCacheEntry, HardwareCapsCacheKey,
};
use rc_client_core::config_paths::{acquire_file_lock, FileLockGuard};
use rc_encode::Encoder;
use rc_encode_amf::{probe_amf, AmfEncoder};
use rc_encode_nvenc::{probe_nvenc_with_device, NvencEncoder};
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
    /// 控制端用的解码能力：每种 codec 一档（仅反映默认 Auto 路由可达的 MF / 显式 Native 能力）。
    pub decode: Vec<CodecCapability>,
    /// 同适配器原厂硬解候选命中表（即使 MF 全尺寸失败或仅软解也保留 NVDEC / oneVPL 证据，供手动尝试）。
    pub native_decode_hits: Vec<crate::codec_evidence::NativeDecodeProbeHit>,
    /// 磁盘缓存恢复或探测期生成的结构化双方向证据快照（确保同卡原厂硬解跨重启/跨进程不丢失）。
    pub probed_evidence: Option<rc_pipeline::CodecEvidenceSnapshot>,
    /// 探测过程的明细（每一档选了谁、没选上的为什么），诊断命令行打印用。
    pub notes: Vec<String>,
}

impl MediaCaps {
    /// 查询同适配器原厂硬解探测命中项。
    pub(crate) fn native_decode_for(
        &self,
        codec: rc_encode::Codec,
    ) -> Option<&crate::codec_evidence::NativeDecodeProbeHit> {
        self.native_decode_hits.iter().find(|h| h.codec == codec)
    }
}

/// 可刷新进程内能力快照（取代不可刷新的 `OnceLock`，强制重检与跨进程重载后即时生效）。
static CAPS: RwLock<Option<Arc<MediaCaps>>> = RwLock::new(None);
/// 进程内探测串行叶锁（防止并发重检触发重复 GPU 探测，绝不与会话锁嵌套）。
static PROBE_IN_PROCESS_LOCK: Mutex<()> = Mutex::new(());
/// 强制重检标记：由 `prepare_forced_reprobe()` 置位，使下一轮 `probed_or_probe()` 跳过磁盘旧缓存真重探，
/// 同时在重探完成前保留上一份有效 `CAPS` 防止失败/超时丢失已知能力。
static FORCE_REPROBE_PENDING: AtomicBool = AtomicBool::new(false);
/// 最近一次探测失败/锁忙/超时的单调微秒时间戳（0 = 无）；2s 合并窗口防止 Core 连续调
/// `encode_capabilities()` + `decode_capabilities()` 时触发双份 17s 子进程探测（34s > 20s 租约）。
static LAST_FAILED_PROBE_US: AtomicU64 = AtomicU64::new(0);
const FAILED_PROBE_COALESCE_US: u64 = 2_000_000;

/// 获取跨进程缓存文件 I/O 短锁（内层锁；严格锁序：`probe.lock` → `io.lock`，绝不反向）。
fn acquire_cache_io_lock() -> Option<FileLockGuard> {
    let marker = win_caps_cache_path().with_file_name("hardware-caps-win-v4.io");
    acquire_file_lock(&marker, crate::probe_runner::CACHE_IO_LOCK_BUDGET)
}

/// 获取跨进程硬件探测互斥锁（外层锁；等待严格 ≤ 2s，绝不侵占 Core 20s 租约）。
fn acquire_probe_cross_proc_lock() -> Option<FileLockGuard> {
    let marker = win_caps_cache_path().with_file_name("hardware-caps-win-v4.probe");
    acquire_file_lock(&marker, crate::probe_runner::PROBE_LOCK_BUDGET)
}

/// 升级迁移一次性清理：当 `hardware-caps-win-v4.json` 尚不存在时删除旧版 `v2`/`v3` 与默认缓存，
/// 确保在 `rc-client-core` 首次读取默认缓存前即失效陈旧能力表
/// （由 `register_all()` 在注册 `WinMediaProvider` 后调用）。
pub(crate) fn invalidate_legacy_cache_if_migrating() {
    if std::env::var_os("RC_CLI_PROBE_CAPS").is_some() {
        return;
    }
    if crate::active_encoder_backend_choice() != EncoderBackendChoice::Auto {
        return;
    }
    let Some(_io_guard) = acquire_cache_io_lock() else {
        return;
    };
    if load_hardware_caps_cache(&win_caps_cache_path(), &win_caps_cache_key()).is_none() {
        let core_path = default_hardware_caps_cache_path();
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v2.json"));
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v3.json"));
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v3-mft.json"));
        let _ = std::fs::remove_file(core_path);
    }
}

/// Windows 硬件编解码能力探测（`win-caps-v4`）独立磁盘缓存路径。
fn win_caps_cache_path() -> std::path::PathBuf {
    default_hardware_caps_cache_path().with_file_name("hardware-caps-win-v4.json")
}

/// 多显卡组合历史能力缓存仓（最多保留 8 组，切回历史选过的显卡组合 0ms 瞬切免重探）。
fn win_caps_store_path() -> std::path::PathBuf {
    default_hardware_caps_cache_path().with_file_name("hardware-caps-win-v4-store.json")
}

/// MFT 正确性拒绝跨进程持久化伴随文件路径（仅保存 `Correctness` 缺陷，与 `win-caps-v4` 共用 `io.lock`）。
fn win_mft_correctness_path() -> std::path::PathBuf {
    default_hardware_caps_cache_path().with_file_name("hardware-caps-win-v4-mft.json")
}

const MAX_STORED_GPU_COMBOS: usize = 8;

/// 将单张硬件适配器身份归一化为跨重启持久的 `(gpu_id, driver_version)` 对。
fn adapter_fingerprint_parts(adapter: Option<&rc_d3d11::AdapterInfo>) -> (String, String) {
    match adapter {
        Some(a) => (
            format!("{:04x}:{:04x}:{}", a.vendor_id, a.device_id, a.description),
            a.driver_version_string()
                .unwrap_or_else(|| "drv-unknown".to_string()),
        ),
        None => ("warp-or-none".to_string(), "drv-none".to_string()),
    }
}

/// 组合编码与解码双方向适配器指纹（纯函数，便于单测验证同卡与跨卡键隔离）。
pub(crate) fn compose_dual_gpu_fingerprint(
    encode: Option<&rc_d3d11::AdapterInfo>,
    decode: Option<&rc_d3d11::AdapterInfo>,
) -> (String, String) {
    let (enc_id, enc_drv) = adapter_fingerprint_parts(encode);
    let (dec_id, dec_drv) = adapter_fingerprint_parts(decode);
    if enc_id == dec_id && enc_drv == dec_drv {
        (enc_id, format!("{enc_drv}|{WIN_ENCODER_CACHE_EPOCH}"))
    } else {
        (
            format!("enc={enc_id}|dec={dec_id}"),
            format!("enc={enc_drv}|dec={dec_drv}|{WIN_ENCODER_CACHE_EPOCH}"),
        )
    }
}

/// 返回供 `PlatformMediaProvider::hardware_cache_fingerprint` 使用的跨重启持久 `(gpu_id, driver_version)` 指纹。
///
/// 刻意不含开机随机生成的 `AdapterLuid`，防止 Windows 重启后缓存大面积失配；
/// 按当前配置的编码/解码目标显卡分别解析（纯 DXGI 零 UMD 唤醒），双方向不同卡时自动组合指纹隔离缓存。
pub fn hardware_cache_fingerprint() -> Option<(String, String)> {
    let enc = rc_d3d11::resolve_encode_adapter_info();
    let dec = rc_d3d11::resolve_decode_adapter_info();
    Some(compose_dual_gpu_fingerprint(enc.as_ref(), dec.as_ref()))
}

/// 构造唯一规范的能力缓存键（与注册后的 `HardwareCapsCacheKey::current_default()` 字节级一致，绝不重复拼接）。
fn win_caps_cache_key() -> HardwareCapsCacheKey {
    let mut key = HardwareCapsCacheKey::current_default();
    if !key.driver_version.contains(WIN_ENCODER_CACHE_EPOCH) {
        if let Some((gpu_id, driver_version)) = hardware_cache_fingerprint() {
            key.gpu_id = gpu_id;
            key.driver_version = driver_version;
        }
    }
    key
}

fn load_persisted_mft_correctness_locked() {
    let Ok(bytes) = std::fs::read(win_mft_correctness_path()) else {
        return;
    };
    if let Ok(items) =
        serde_json::from_slice::<Vec<rc_encode_mf::PersistedCorrectnessRejection>>(&bytes)
    {
        rc_encode_mf::import_correctness_rejections(&items);
    }
}

fn save_persisted_mft_correctness_locked() {
    let items = rc_encode_mf::export_correctness_rejections();
    let path = win_mft_correctness_path();
    if let Ok(bytes) = serde_json::to_vec(&items) {
        let tmp = path.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            rc_win32core::host_time_us()
        ));
        if std::fs::write(&tmp, &bytes).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

fn load_entry_from_store_locked(key: &HardwareCapsCacheKey) -> Option<HardwareCapsCacheEntry> {
    let bytes = std::fs::read(win_caps_store_path()).ok()?;
    let entries = serde_json::from_slice::<Vec<HardwareCapsCacheEntry>>(&bytes).ok()?;
    entries.into_iter().find(|e| &e.key == key)
}

fn upsert_entry_in_store_locked(entry: &HardwareCapsCacheEntry) {
    let path = win_caps_store_path();
    let mut entries = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<HardwareCapsCacheEntry>>(&b).ok())
        .unwrap_or_default();
    entries.retain(|e| e.key != entry.key);
    entries.insert(0, entry.clone());
    entries.truncate(MAX_STORED_GPU_COMBOS);
    if let Ok(bytes) = serde_json::to_vec(&entries) {
        let tmp = path.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            rc_win32core::host_time_us()
        ));
        if std::fs::write(&tmp, &bytes).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// 从 Windows 原生能力磁盘缓存（`hardware-caps-win-v4.json` 或多显卡历史仓）读出能力表，
/// 并导入子进程发现的 MFT 正确性拒绝。
fn load_caps_from_core_cache() -> Option<MediaCaps> {
    if crate::active_encoder_backend_choice() != EncoderBackendChoice::Auto {
        return None;
    }
    let _io_guard = acquire_cache_io_lock();
    load_persisted_mft_correctness_locked();
    let key = win_caps_cache_key();
    let path = win_caps_cache_path();
    let entry: HardwareCapsCacheEntry = match load_hardware_caps_cache(&path, &key) {
        Some(found) => found,
        None => {
            let from_store = load_entry_from_store_locked(&key)?;
            // 命中多显卡历史仓：同步刷新主缓存与 Core 缓存，确保 0ms 瞬切且跨进程一致
            let _ = save_hardware_caps_cache(&path, &from_store);
            let _ = save_hardware_caps_cache(&default_hardware_caps_cache_path(), &from_store);
            from_store
        }
    };
    let probed_evidence = (!entry.encode_evidence.is_empty() || !entry.decode_evidence.is_empty())
        .then_some(rc_pipeline::CodecEvidenceSnapshot {
            encode: entry.encode_evidence,
            decode: entry.decode_evidence,
            revision: 1,
        });
    Some(MediaCaps {
        encode: entry.encode_caps,
        decode: entry.decode_caps,
        native_decode_hits: Vec::new(),
        probed_evidence,
        notes: vec![format!(
            "来自磁盘缓存（hardware-caps-win-v4.json · {WIN_ENCODER_CACHE_EPOCH}）"
        )],
    })
}

/// 标记下一轮 `probed_or_probe()` 必须绕过磁盘与内存旧值执行真重检；
/// 刻意保留上一份有效 `CAPS` 直到新探测成功替换，确保超时/失败时不丢失已知能力。
pub fn mark_forced_reprobe_pending() {
    LAST_FAILED_PROBE_US.store(0, Ordering::Release);
    FORCE_REPROBE_PENDING.store(true, Ordering::Release);
}

/// 显卡偏好发生实质切换时调用：立即作废旧卡内存快照防止探测空窗期误报旧卡能力，
/// 并立即尝试从多卡磁盘仓 0ms 命中新组合缓存；未命中则保持 `None` 等待后台重探。
pub fn on_gpu_preference_changed() -> bool {
    LAST_FAILED_PROBE_US.store(0, Ordering::Release);
    FORCE_REPROBE_PENDING.store(false, Ordering::Release);
    rc_encode_mf::clear_transient_mft_rejections();
    let cached = load_caps_from_core_cache();
    let hit = cached.is_some();
    let mut guard = CAPS.write().unwrap_or_else(|e| e.into_inner());
    *guard = cached.map(Arc::new);
    hit
}

/// 非阻塞从磁盘重载已落盘的新版能力缓存并原子更新进程内快照（供后台 `rc-host-agent` IPC 重载调用）。
pub fn reload_from_disk_if_present() -> bool {
    FORCE_REPROBE_PENDING.store(false, Ordering::Release);
    let Some(caps) = load_caps_from_core_cache() else {
        return false;
    };
    let mut guard = CAPS.write().unwrap_or_else(|e| e.into_inner());
    *guard = Some(Arc::new(caps));
    true
}

/// 把探测结果（含同卡原厂硬解结构化证据与 MFT 正确性拒绝）写进磁盘缓存；返回是否实际写入。
///
/// 同步刷新 `hardware-caps-win-v4.json`、`hardware-caps-win-v4-store.json`、
/// `hardware-caps-cache.json` 与 `hardware-caps-win-v4-mft.json`，在 `io.lock` 保护下成对落盘。
pub fn save_caps_to_core_cache(caps: &MediaCaps) -> bool {
    if crate::active_encoder_backend_choice() != EncoderBackendChoice::Auto {
        return false;
    }
    let key = win_caps_cache_key();
    let evidence = crate::codec_evidence::build_codec_evidence_snapshot(
        Some(caps),
        &caps.encode,
        &caps.decode,
        1,
    );
    let win_entry = HardwareCapsCacheEntry::new_with_evidence(
        key.clone(),
        caps.encode.clone(),
        caps.decode.clone(),
        evidence.encode.clone(),
        evidence.decode.clone(),
        rc_pipeline::platform_refinement_capability(),
    );
    let core_entry = HardwareCapsCacheEntry::new_with_evidence(
        key,
        caps.encode.clone(),
        caps.decode.clone(),
        evidence.encode,
        evidence.decode,
        rc_pipeline::platform_refinement_capability(),
    );
    let _io_guard = acquire_cache_io_lock();
    save_persisted_mft_correctness_locked();
    upsert_entry_in_store_locked(&win_entry);
    let ok_win = save_hardware_caps_cache(&win_caps_cache_path(), &win_entry).is_ok();
    let _ = save_hardware_caps_cache(&default_hardware_caps_cache_path(), &core_entry);
    ok_win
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
pub fn probed() -> Option<Arc<MediaCaps>> {
    CAPS.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// 取探测结果，没有或收到强制重检标记就在当前线程探测一次（遵守统一 17s 截止时间，严格短于 Core 20s 租约）。
///
/// - 强制重检（`FORCE_REPROBE_PENDING`）绕过进程内与磁盘旧缓存，但若本轮失败/锁忙/超时，
///   严格保留上一份有效快照（无有效快照时不向 `CAPS` 写入空表，并经 2s 合并窗防 encode+decode 双探 34s）；
/// - 仅当 `rc-cli.exe` 不存在（`CliMissing`）或存在非 `Auto` 诊断覆盖时才在本进程内兜底探测，
///   子进程失败或超时绝不在 UI / Agent 进程内重复整轮 GPU 探测。
pub fn probed_or_probe() -> Arc<MediaCaps> {
    if !FORCE_REPROBE_PENDING.load(Ordering::Acquire) {
        if let Some(existing) = probed() {
            return existing;
        }
    }
    let _in_proc = PROBE_IN_PROCESS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let force = FORCE_REPROBE_PENDING.swap(false, Ordering::AcqRel);
    let previous = probed();
    if !force {
        if let Some(existing) = previous.clone() {
            return existing;
        }
        let now_us = rc_win32core::host_time_us();
        let last_fail = LAST_FAILED_PROBE_US.load(Ordering::Acquire);
        if last_fail != 0 && now_us.saturating_sub(last_fail) < FAILED_PROBE_COALESCE_US {
            return Arc::new(MediaCaps {
                notes: vec!["同轮探测刚失败或锁忙，合并跳过二次重探".to_string()],
                ..MediaCaps::default()
            });
        }
    }

    let deadline = Instant::now() + crate::probe_runner::PROBE_TOTAL_BUDGET;
    let is_auto = crate::active_encoder_backend_choice() == EncoderBackendChoice::Auto;
    let maybe_fresh = if !force {
        load_caps_from_core_cache()
    } else {
        None
    };

    let fresh_opt = if let Some(cached) = maybe_fresh {
        Some(cached)
    } else if rc_win32core::is_prelogin_mode() {
        // 登录前受限模式严禁以 LocalSystem 拉起 rc-cli.exe 或在本进程内探测写盘，直接返回默认空表（不缓存、不写盘）
        return Arc::new(MediaCaps {
            notes: vec!["登录前模式跳过硬件能力探测（不拉起 rc-cli / 不写盘）".to_string()],
            ..MediaCaps::default()
        });
    } else if !is_auto {
        let fresh = probe();
        let _ = save_caps_to_core_cache(&fresh);
        Some(fresh)
    } else {
        let probe_guard = acquire_probe_cross_proc_lock();
        if probe_guard.is_none() {
            if !force {
                load_caps_from_core_cache()
            } else {
                tracing::warn!("[caps] 跨进程硬件探测锁繁忙（≤2s），放弃本轮重检以防重复抢占 GPU");
                None
            }
        } else if !force {
            if let Some(cached) = load_caps_from_core_cache() {
                Some(cached)
            } else {
                invalidate_legacy_cache_if_migrating();
                run_child_or_missing_fallback(deadline)
            }
        } else {
            run_child_or_missing_fallback(deadline)
        }
    };

    if let Some(caps) = fresh_opt {
        LAST_FAILED_PROBE_US.store(0, Ordering::Release);
        let arc = Arc::new(caps);
        *CAPS.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&arc));
        arc
    } else {
        LAST_FAILED_PROBE_US.store(rc_win32core::host_time_us().max(1), Ordering::Release);
        previous.unwrap_or_else(|| {
            Arc::new(MediaCaps {
                notes: vec!["本轮探测未完成（锁忙/子进程失败或超时），等待下次重试".to_string()],
                ..MediaCaps::default()
            })
        })
    }
}

fn run_child_or_missing_fallback(deadline: Instant) -> Option<MediaCaps> {
    match crate::probe_runner::spawn_probe_child_and_wait(deadline) {
        crate::probe_runner::ProbeChildOutcome::Succeeded => {
            let loaded = load_caps_from_core_cache();
            if loaded.is_none() {
                tracing::warn!("[caps] 探测子进程返回成功但未命中预期磁盘缓存，不退回父进程重测");
            }
            loaded
        }
        crate::probe_runner::ProbeChildOutcome::CliMissing => {
            if Instant::now() >= deadline {
                return None;
            }
            let fresh = probe();
            let _ = save_caps_to_core_cache(&fresh);
            Some(fresh)
        }
        crate::probe_runner::ProbeChildOutcome::FailedOrTimedOut => {
            tracing::warn!("[caps] 探测子进程失败或超时（≤17s），严禁在主进程内重探");
            None
        }
    }
}

/// 本机作为**被控端**是否具备 HEVC 硬件编码能力（只读已探测快照，不阻塞）。
pub fn supports_hevc_encode() -> bool {
    probed().is_some_and(|c| has_hardware_hevc_encode(&c))
}

/// 本机作为**控制端**是否具备 HEVC 硬件解码能力（只读已探测快照，不阻塞）。
pub fn supports_hevc_decode() -> bool {
    probed().is_some_and(|c| has_hardware_hevc_decode(&c))
}

/// 兼容旧对称接口：编码和解码**两头都具备 HEVC 硬件档**才返回 `true`（只读已探测快照，不阻塞）。
pub fn supports_hevc() -> bool {
    probed().is_some_and(|c| has_hardware_hevc(&c))
}

fn has_hardware_hevc_in(caps: &[CodecCapability]) -> bool {
    caps.iter()
        .any(|cap| cap.codec == rc_encode::Codec::Hevc && cap.hardware)
}

/// 这份能力表里 HEVC 是否具备硬件编码档。
pub(crate) fn has_hardware_hevc_encode(caps: &MediaCaps) -> bool {
    has_hardware_hevc_in(&caps.encode)
}

/// 这份能力表里 HEVC 是否具备硬件解码档。
pub(crate) fn has_hardware_hevc_decode(caps: &MediaCaps) -> bool {
    has_hardware_hevc_in(&caps.decode)
}

/// 这份能力表里 HEVC 是不是编码、解码都有硬件档。
pub(crate) fn has_hardware_hevc(caps: &MediaCaps) -> bool {
    has_hardware_hevc_encode(caps) && has_hardware_hevc_decode(caps)
}

/// 探测本机编解码能力（按当前配置的编码显卡与解码显卡分别真建、真编、真解，要几百毫秒到几秒）。
pub fn probe() -> MediaCaps {
    let mut caps = MediaCaps::default();
    let encode_device = rc_d3d11::SharedDevice::for_encode_unpinned().ok();
    let decode_device = rc_d3d11::SharedDevice::for_decode_unpinned().ok();
    caps.notes.push(match encode_device.as_ref() {
        Some(device) => format!(
            "编码 D3D11 设备：{:?}（{}）",
            device.kind(),
            device.adapter_info().description
        ),
        None => "没有编码 D3D11 设备：只能软件档".to_string(),
    });
    caps.notes.push(match decode_device.as_ref() {
        Some(device) => format!(
            "解码 D3D11 设备：{:?}（{}）",
            device.kind(),
            device.adapter_info().description
        ),
        None => "没有解码 D3D11 设备：只能软件档".to_string(),
    });
    for codec in CODECS {
        probe_encode(codec, encode_device.as_ref(), &mut caps);
        probe_decode(codec, decode_device.as_ref(), &mut caps);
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
        BackendKind::Nvenc => probe_nvenc_with_device(device, codec)
            .ok()
            .map(|p| (p.max_width, p.max_height)),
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
        BackendKind::Nvenc => match NvencEncoder::try_new_with_device(Arc::clone(device), cfg) {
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
        let result = match device {
            Some(dev) => rc_encode_mf::probe_encoder_on_device(
                probe_config(codec, *size),
                rc_encode_mf::EncoderTier::Hardware,
                Arc::clone(dev),
            ),
            None => rc_encode_mf::probe_encoder(
                probe_config(codec, *size),
                rc_encode_mf::EncoderTier::Hardware,
            ),
        };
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
    let result = match device {
        Some(dev) => rc_encode_mf::probe_encoder_on_device(
            probe_config(codec, SOFTWARE_MAX),
            rc_encode_mf::EncoderTier::Software,
            Arc::clone(dev),
        ),
        None => rc_encode_mf::probe_encoder(
            probe_config(codec, SOFTWARE_MAX),
            rc_encode_mf::EncoderTier::Software,
        ),
    };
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
    device: Option<&Arc<rc_d3d11::SharedDevice>>,
    caps: &mut MediaCaps,
) {
    let ladder = decode_ladder(codec);
    let dec_pref = crate::decoder_factory::preference_from_env();
    // 与 MF 解耦探测同适配器原厂硬解候选（NVDEC / oneVPL；AMF 严格仅 RC_DECODER=native），
    // 确保 MF 全尺寸失败时不会掩盖同卡真实可用的原厂硬解实现。
    let native_hit = crate::codec_evidence::probe_same_adapter_native_decode(
        codec,
        device.map(Arc::as_ref),
        dec_pref,
    );
    if let Some(ref hit) = native_hit {
        caps.notes.push(format!(
            "{codec:?} 解码·同卡原厂({})：支持最高 {}×{}",
            hit.backend, hit.max_resolution.width, hit.max_resolution.height
        ));
        caps.native_decode_hits.push(hit.clone());
    }

    // MF 解码器配得起来的最高一档
    let mut configured = None;
    for size in ladder {
        let probed_res = match device {
            Some(dev) => rc_decode_mf::probe_decoder_at_on(codec, *size, Arc::clone(dev)),
            None => rc_decode_mf::probe_decoder_at(codec, *size),
        };
        match probed_res {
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
        // 仅在显式 RC_DECODER=native 时将原厂硬解写入传统 caps.decode（保持默认 Auto 纯 MF 路由一致）；
        // 默认 Auto 下的同卡原厂命中已记入 `caps.native_decode_hits`，经 `CodecEvidenceSnapshot` 供手动选择。
        if dec_pref == crate::decoder_factory::DecoderPreference::Native {
            if let Some(hit) = native_hit {
                let max_w = hit.max_resolution.width.min(ladder[0].width);
                let max_h = hit.max_resolution.height.min(ladder[0].height);
                caps.notes.push(format!(
                    "{codec:?} 解码·硬件(原厂 {})：MF 不可用，显式 native 可硬解至 {}×{}",
                    hit.backend, max_w, max_h
                ));
                caps.decode.push(CodecCapability {
                    codec,
                    hardware: true,
                    max_width: max_w,
                    max_height: max_h,
                    max_pixel_rate: DECODE_HW_PIXEL_RATE[codec_index(codec)],
                    screen_content_tools: false,
                    chroma: ChromaSubsampling::Yuv420,
                    latency_tier: if codec == rc_encode::Codec::Av1 {
                        LatencyTier::Low
                    } else {
                        LatencyTier::UltraLow
                    },
                });
                return;
            }
        }
        caps.notes
            .push(format!("{codec:?} 解码：本机没有可用的 MF 解码器"));
        return;
    };
    // 实测：真解一段有分量的码流，看解码是不是真走目标显卡
    let measured_on_gpu = match decode_in_practice(codec, device) {
        Ok(measure) => {
            let per_frame =
                |total: std::time::Duration| rc_win32core::per_call_ms(total, measure.calls);
            caps.notes.push(format!(
                "{codec:?} 解码实测（{} 解 {} 帧，DXGI {}/{}）：CPU {:.2} ms/帧 · 墙钟(含GPU) {:.2} ms/帧 → {}",
                info.mft,
                measure.calls,
                measure.dxgi_frames,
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

/// 实测解码：使用与本机编码器彻底解耦的内嵌标准 720p 60 帧测试码流在目标解码设备上真解一遍。
fn decode_in_practice(
    codec: rc_encode::Codec,
    device: Option<&Arc<rc_d3d11::SharedDevice>>,
) -> std::result::Result<rc_decode_mf::DecodeMeasure, String> {
    let (size, stream) = crate::probe_streams::decode_probe_stream(codec)
        .map_err(|err| format!("内嵌 {:?} 解码测试码流解析失败（{err}）", codec))?;
    match device {
        Some(dev) => rc_decode_mf::measure_decode_on(codec, size, &stream, Arc::clone(dev)),
        None => rc_decode_mf::measure_decode(codec, size, &stream),
    }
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
#[path = "media_caps_tests.rs"]
mod tests;
