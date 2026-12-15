//! 本机硬件编解码能力轻量探测（零帧编码/解码性能测速）。
//!
//! core 选 codec 时消费这里上报的清单（`encode_capabilities` / `decode_capabilities`）与结构化证据：
//! - **编码**（被控端用）：按 `AV1 / HEVC / H.264` 顺序仅查询本机硬件编码能力：
//!   原厂后端调用驱动轻量能力 API（NVENC `nvEncGetEncodeGUIDs`/`nvEncGetEncodeCaps`、
//!   oneVPL `MFXVideoENCODE_Query`、AMF `probe_amf`），MF 兜底通过零帧 `probe_hardware_encoder_lightweight_on_device`
//!   验证目标显卡存在硬件 MFT；彻底移除 12/16 帧噪声吞吐测速与软件编码入表。
//! - **解码**（控制端用）：结合同卡原厂硬解轻量查询（NVDEC / oneVPL；AMF 严格仅 `RC_DECODER=native`）
//!   与 `MF Decoder MFT (d3d11_aware)` + `ID3D11VideoDevice` DXVA Profile 硬件校验；
//!   彻底移除 60 帧测试码流解码测速与软件解码入表（无任何硬件支持时由 core 末位兜底 H.264 软编/软解）。
//!
//! 探测结果进程内以可刷新快照缓存（`RwLock<Option<Arc<MediaCaps>>>`），core 另有磁盘缓存。
//! 建连热路径只读已算好的结果（[`supports_hevc`]），探测没做完就当不支持，绝不在这里等——那是后台线程的活。

#![deny(missing_docs)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use rc_client_core::codec_selector::{
    default_hardware_caps_cache_path, load_hardware_caps_cache, save_hardware_caps_cache,
    HardwareCapsCacheEntry, HardwareCapsCacheKey,
};
use rc_client_core::config_paths::{acquire_file_lock, FileLockGuard};
use rc_encode_amf::probe_amf;
use rc_encode_nvenc::probe_nvenc_with_device;
use rc_encode_vpl::probe_vpl;
use rc_encode_win::{
    select_backend_order, BackendKind, EncoderBackendChoice, WIN_ENCODER_CACHE_EPOCH,
};
use rc_pipeline::{ChromaSubsampling, CodecCapability, LatencyTier};
use rc_types::Resolution;

/// 一次探测的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaCaps {
    /// 被控端用的硬件编码能力：按 AV1 / HEVC / H.264 顺序，仅收录硬件编码档。
    pub encode: Vec<CodecCapability>,
    /// 控制端用的硬件解码能力：按 AV1 / HEVC / H.264 顺序，仅收录硬件解码档（MF+DXVA 或同卡原厂硬解）。
    pub decode: Vec<CodecCapability>,
    /// 本进程实测确认 MF + DXVA 硬件解码可用的格式清单（用于精准区分 MF 硬解与仅原厂硬解）。
    pub mf_hw_decode_codecs: Vec<rc_encode::Codec>,
    /// 同适配器原厂硬解候选命中表（NVDEC / oneVPL；AMF 仅 `RC_DECODER=native`）。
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
    let marker = win_caps_cache_path().with_file_name("hardware-caps-win-v5.io");
    acquire_file_lock(&marker, crate::probe_runner::CACHE_IO_LOCK_BUDGET)
}

/// 获取跨进程硬件探测互斥锁（外层锁；等待严格 ≤ 2s，绝不侵占 Core 20s 租约）。
fn acquire_probe_cross_proc_lock() -> Option<FileLockGuard> {
    let marker = win_caps_cache_path().with_file_name("hardware-caps-win-v5.probe");
    acquire_file_lock(&marker, crate::probe_runner::PROBE_LOCK_BUDGET)
}

/// 当前编码与解码后端偏好是否均为默认 `Auto`（仅此时读写共享磁盘缓存，防止 `RC_ENCODER`/`RC_DECODER` 诊断覆盖污染默认缓存）。
fn is_default_auto_routing() -> bool {
    crate::active_encoder_backend_choice() == EncoderBackendChoice::Auto
        && crate::decoder_factory::preference_from_env()
            == crate::decoder_factory::DecoderPreference::Auto
}

/// 升级迁移一次性清理：当 `hardware-caps-win-v5.json` 尚不存在时删除旧版 `v2`/`v3`/`v4` 与默认缓存，
/// 确保在 `rc-client-core` 首次读取默认缓存前即失效陈旧能力表
/// （由 `register_all()` 在注册 `WinMediaProvider` 后调用）。
pub(crate) fn invalidate_legacy_cache_if_migrating() {
    if std::env::var_os("RC_CLI_PROBE_CAPS").is_some() {
        return;
    }
    if !is_default_auto_routing() {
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
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v4.json"));
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v4-store.json"));
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v4-mft.json"));
        let _ = std::fs::remove_file(core_path);
    }
}

/// Windows 硬件编解码能力探测（`win-caps-v5`）独立磁盘缓存路径。
fn win_caps_cache_path() -> std::path::PathBuf {
    default_hardware_caps_cache_path().with_file_name("hardware-caps-win-v5.json")
}

/// 多显卡组合历史能力缓存仓（最多保留 8 组，切回历史选过的显卡组合 0ms 瞬切免重探）。
fn win_caps_store_path() -> std::path::PathBuf {
    default_hardware_caps_cache_path().with_file_name("hardware-caps-win-v5-store.json")
}

/// MFT 正确性拒绝跨进程持久化伴随文件路径（仅保存 `Correctness` 缺陷，与 `win-caps-v5` 共用 `io.lock`）。
fn win_mft_correctness_path() -> std::path::PathBuf {
    default_hardware_caps_cache_path().with_file_name("hardware-caps-win-v5-mft.json")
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

/// 从 Windows 原生能力磁盘缓存（`hardware-caps-win-v5.json` 或多显卡历史仓）读出能力表，
/// 并导入子进程发现的 MFT 正确性拒绝。
fn load_caps_from_core_cache() -> Option<MediaCaps> {
    if !is_default_auto_routing() {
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
        mf_hw_decode_codecs: Vec::new(),
        native_decode_hits: Vec::new(),
        probed_evidence,
        notes: vec![format!(
            "来自磁盘缓存（hardware-caps-win-v5.json · {WIN_ENCODER_CACHE_EPOCH}）"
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
/// 同步刷新 `hardware-caps-win-v5.json`、`hardware-caps-win-v5-store.json`、
/// `hardware-caps-cache.json` 与 `hardware-caps-win-v5-mft.json`，在 `io.lock` 保护下成对落盘。
pub fn save_caps_to_core_cache(caps: &MediaCaps) -> bool {
    if !is_default_auto_routing() {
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
/// 硬件解码档的保守吞吐上限（px/s），依次是 H.264 / HEVC / AV1。
const DECODE_HW_PIXEL_RATE: [u64; 3] = [280_000_000, 750_000_000, 400_000_000];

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
    let is_auto = is_default_auto_routing();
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

/// 轻量查询原厂硬件编码器能力（NVENC / Intel oneVPL / AMD AMF）：
/// 仅查询驱动/硬件能力与最大硬件分辨率，零纹理分配、零噪声帧测速。
fn probe_native_encode_lightweight(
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
    let Some((raw_max_w, raw_max_h)) = probed_max.filter(|&(w, h)| w > 0 && h > 0) else {
        caps.notes.push(format!(
            "{codec:?} 编码·原生({}): 驱动/硬件不支持",
            backend.as_str()
        ));
        return false;
    };

    let max_w = raw_max_w.min(ladder_top.width);
    let max_h = raw_max_h.min(ladder_top.height);
    let ceiling = ENCODE_HW_PIXEL_RATE_CEILING[codec_index(codec)];
    caps.encode.push(CodecCapability {
        codec,
        hardware: true,
        max_width: max_w,
        max_height: max_h,
        max_pixel_rate: ceiling,
        screen_content_tools: false,
        chroma: ChromaSubsampling::Yuv420,
        latency_tier: LatencyTier::UltraLow,
    });
    caps.notes.push(format!(
        "{codec:?} 编码·原生({})：支持硬编至 {}×{}（轻量硬件查询）",
        backend.as_str(),
        max_w,
        max_h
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
                    if probe_native_encode_lightweight(backend, dev, codec, caps) {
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
    let Some(dev) = hw_dev else {
        caps.notes.push(format!(
            "{codec:?} 编码·硬件(MF)：无硬件 D3D11 设备，不支持硬编"
        ));
        return;
    };
    for size in encode_ladder(codec) {
        match rc_encode_mf::probe_hardware_encoder_lightweight_on_device(
            probe_config(codec, *size),
            Arc::clone(dev),
        ) {
            Ok(info) => {
                caps.encode.push(CodecCapability {
                    codec,
                    hardware: true,
                    max_width: size.width,
                    max_height: size.height,
                    max_pixel_rate: info.pixel_rate(),
                    screen_content_tools: false,
                    chroma: ChromaSubsampling::Yuv420,
                    latency_tier: LatencyTier::UltraLow,
                });
                caps.notes.push(format!(
                    "{codec:?} 编码·硬件(MF)：{} @ {}×{}（轻量硬件查询）",
                    info.mft, size.width, size.height
                ));
                return;
            }
            Err(err) => {
                caps.notes.push(format!(
                    "{codec:?} 编码·硬件(MF) {}×{} 不可用：{err}",
                    size.width, size.height
                ));
            }
        }
    }
    caps.notes.push(format!(
        "{codec:?} 编码：本机无可用硬件编码器（不将软件编码纳入硬编能力）"
    ));
}

fn probe_decode(
    codec: rc_encode::Codec,
    device: Option<&Arc<rc_d3d11::SharedDevice>>,
    caps: &mut MediaCaps,
) {
    let ladder = decode_ladder(codec);
    let dec_pref = crate::decoder_factory::preference_from_env();
    // 1) 同适配器原厂硬解轻量查询（NVDEC / oneVPL；AMF 严格仅 RC_DECODER=native）
    let native_hit = crate::codec_evidence::probe_same_adapter_native_decode(
        codec,
        device.map(Arc::as_ref),
        dec_pref,
    );
    if let Some(ref hit) = native_hit {
        caps.notes.push(format!(
            "{codec:?} 解码·同卡原厂({})：支持硬解至 {}×{}",
            hit.backend, hit.max_resolution.width, hit.max_resolution.height
        ));
        caps.native_decode_hits.push(hit.clone());
    }

    // 2) MF + DXVA 轻量硬件校验（零帧测速）：
    //    先确认存在可配起的 MF 解码器且 `d3d11_aware`，再经 `ID3D11VideoDevice` 验证 DXVA 硬解档与最大分辨率。
    let hw_dev = device.filter(|d| d.kind() == rc_d3d11::DeviceKind::Hardware);
    let mut configured = None;
    if let Some(dev) = hw_dev {
        for size in ladder {
            match rc_decode_mf::probe_decoder_at_on(codec, *size, Arc::clone(dev)) {
                Ok(info) => {
                    configured = Some((*size, info));
                    break;
                }
                Err(err) => caps.notes.push(format!(
                    "{codec:?} 解码(MF) {}×{} 配不起来：{err}",
                    size.width, size.height
                )),
            }
        }
    }

    if let Some((ceiling, info)) = configured {
        let hardware_max = hw_dev
            .filter(|_| info.d3d11_aware)
            .and_then(|dev| rc_decode_mf::gpu_decode_ceiling(codec, &info, dev, ladder));
        if let Some(cap) = decide_decode(codec, Some(ceiling), hardware_max) {
            caps.mf_hw_decode_codecs.push(codec);
            caps.notes.push(format!(
                "{codec:?} 解码·硬件(MF+DXVA)：{} @ {}×{}",
                info.mft, cap.max_width, cap.max_height
            ));
            caps.decode.push(cap);
            return;
        }
        caps.notes.push(format!(
            "{codec:?} 解码(MF)：{} 不具备 DXVA 硬解能力",
            info.mft
        ));
    }

    // 3) 若 MF 缺失或不支持 DXVA 硬解，但同卡原厂硬解（Auto 下仅 NVDEC/oneVPL，Native 含 AMF）可用，
    //    则由原厂硬解承接并上报硬件解码能力（与 decoder_factory 默认回退路由 100% 一致）。
    if let Some(hit) = native_hit {
        let max_w = hit.max_resolution.width.min(ladder[0].width);
        let max_h = hit.max_resolution.height.min(ladder[0].height);
        caps.notes.push(format!(
            "{codec:?} 解码·硬件(原厂 {})：支持硬解至 {}×{}",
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

    caps.notes.push(format!(
        "{codec:?} 解码：本机无可用硬件解码器（不将软件解码纳入硬解能力）"
    ));
}

/// 硬件解码能力裁定：`decoder_max` 是 MF 解码器配得起的最高档，`gpu_max` 是显卡 DXVA 硬解最高档。
/// 两者皆备才返回硬件档（上限逐边取小）；任一缺失即返回 `None`（绝不将软件解码伪报或作为硬解候选）。
fn decide_decode(
    codec: rc_encode::Codec,
    decoder_max: Option<Resolution>,
    gpu_max: Option<Resolution>,
) -> Option<CodecCapability> {
    let decoder_max = decoder_max?;
    let gpu = gpu_max?;
    Some(CodecCapability {
        codec,
        hardware: true,
        max_width: gpu.width.min(decoder_max.width),
        max_height: gpu.height.min(decoder_max.height),
        max_pixel_rate: DECODE_HW_PIXEL_RATE[codec_index(codec)],
        screen_content_tools: false,
        chroma: ChromaSubsampling::Yuv420,
        latency_tier: if codec == rc_encode::Codec::Av1 {
            LatencyTier::Low
        } else {
            LatencyTier::UltraLow
        },
    })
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
