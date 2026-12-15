//! 本机硬件编解码能力轻量探测（零帧编码/解码性能测速）。
//!
//! core 选 codec 时消费这里上报的清单（`encode_capabilities` / `decode_capabilities`）与结构化证据：
//! - **编码**（被控端用）：按 `AV1 / HEVC / H.264` 顺序仅查询本机硬件编码能力：
//!   原厂后端调用驱动轻量能力 API（NVENC `nvEncGetEncodeGUIDs`/`nvEncGetEncodeCaps`、
//!   oneVPL `MFXVideoENCODE_Query`、AMF `probe_amf`），MF 兜底通过零帧 `probe_hardware_encoder_lightweight_on_device`
//!   验证目标显卡存在硬件 MFT；彻底移除 12/16 帧噪声吞吐测速与软件编码入表。
//! - **解码**（控制端用）：优先执行同卡原厂硬解轻量查询（NVDEC / oneVPL / AMF）；
//!   原厂命中时直接采纳并跳过 MF 探测，原厂未命中（或显式 `RC_DECODER=mf`）时再回退
//!   `MF Decoder MFT (d3d11_aware)` + `ID3D11VideoDevice` DXVA Profile 硬件校验；
//!   彻底移除 60 帧测试码流解码测速与软件解码入表（无任何硬件支持时由 core 末位兜底 H.264 软编/软解）。
//!
//! 探测结果进程内以可刷新快照缓存（`RwLock<Option<Arc<MediaCaps>>>`），core 另有磁盘缓存。
//! 建连热路径只读已算好的结果（[`supports_hevc`]），探测没做完就当不支持，绝不在这里等——那是后台线程的活。

#![deny(missing_docs)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use rc_client_core::codec_selector::{
    default_hardware_caps_cache_path, load_hardware_caps_cache, save_hardware_caps_cache,
    HardwareCapsCacheEntry, HardwareCapsCacheKey, HARDWARE_CAPS_CACHE_SCHEMA_VERSION,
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
    /// 同适配器原厂硬解候选命中表（NVIDIA NVDEC / Intel oneVPL / AMD AMF）。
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
/// 进程内显卡偏好世代号：每次 `on_gpu_preference_changed()` 递增，防止在途旧卡探测或并发 IPC 重载
/// 以过期的旧卡能力快照回写覆盖 `CAPS`、覆写共享磁盘缓存或误设 `LAST_FAILED_PROBE_US`。
static CAPS_GENERATION: AtomicU64 = AtomicU64::new(0);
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
fn acquire_cache_io_lock_with_budget(budget: Duration) -> Option<FileLockGuard> {
    let marker = win_caps_cache_path().with_file_name("hardware-caps-win-v6.io");
    acquire_file_lock(&marker, budget)
}

fn acquire_cache_io_lock() -> Option<FileLockGuard> {
    acquire_cache_io_lock_with_budget(crate::probe_runner::CACHE_IO_LOCK_BUDGET)
}

/// 获取跨进程硬件探测互斥锁（外层锁；按 `budget` 限制等待，绝不侵占 Core 20s 租约）。
fn acquire_probe_cross_proc_lock_with_budget(budget: Duration) -> Option<FileLockGuard> {
    let marker = win_caps_cache_path().with_file_name("hardware-caps-win-v6.probe");
    acquire_file_lock(&marker, budget)
}

/// 磁盘上是否已存在任意显卡组合的有效当前代次（`win-caps-v6`）缓存条目。
///
/// 刻意不比对当前进程显卡键，防止用户在设置了副卡后执行 `rc-cli`（默认按主卡注册）误删有效共享缓存。
pub(crate) fn has_valid_current_epoch_cache(path: &std::path::Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let Ok(entry) = serde_json::from_slice::<HardwareCapsCacheEntry>(&bytes) else {
        return false;
    };
    entry.schema_version == HARDWARE_CAPS_CACHE_SCHEMA_VERSION
        && entry.key.driver_version.contains(WIN_ENCODER_CACHE_EPOCH)
}

/// 当前编码与解码后端偏好是否均为正式默认生产策略（编码 `Auto`，解码 `Auto` 或 `Native`）。
///
/// 仅此时读写共享磁盘缓存、拉起 `rc-cli probe-caps` 并通知后台代理重载；
/// 诊断覆盖（`RC_ENCODER != Auto` 或 `RC_DECODER=mf`）使用隔离缓存键且绝不污染正式磁盘缓存。
pub fn is_default_production_routing() -> bool {
    crate::active_encoder_backend_choice() == EncoderBackendChoice::Auto
        && crate::decoder_factory::preference_from_env().is_native_first()
}

/// 升级迁移一次性清理：当 `hardware-caps-win-v6.json` 尚不存在（或非有效 `v6` 条目）时删除旧版
/// `v2`/`v3`/`v4`/`v5` 与默认缓存，确保在 `rc-client-core` 首次读取默认缓存前即失效陈旧能力表
/// （由 `register_all()` 在注册 `WinMediaProvider` 后调用；登录前受限模式与子进程跳过）。
pub(crate) fn invalidate_legacy_cache_if_migrating() {
    if std::env::var_os("RC_CLI_PROBE_CAPS").is_some() || rc_win32core::is_prelogin_mode() {
        return;
    }
    if !is_default_production_routing() {
        return;
    }
    let v6_path = win_caps_cache_path();
    let Some(_io_guard) = acquire_cache_io_lock() else {
        return;
    };
    if !has_valid_current_epoch_cache(&v6_path) {
        let core_path = default_hardware_caps_cache_path();
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v2.json"));
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v3.json"));
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v3-mft.json"));
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v4.json"));
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v4-store.json"));
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v4-mft.json"));
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v5.json"));
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v5-store.json"));
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v5-mft.json"));
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v5.io.lock"));
        let _ = std::fs::remove_file(core_path.with_file_name("hardware-caps-win-v5.probe.lock"));
        let _ = std::fs::remove_file(core_path);
    }
}

/// Windows 硬件编解码能力探测（`win-caps-v6`）独立磁盘缓存路径。
fn win_caps_cache_path() -> std::path::PathBuf {
    default_hardware_caps_cache_path().with_file_name("hardware-caps-win-v6.json")
}

/// 多显卡组合历史能力缓存仓（最多保留 8 组，切回历史选过的显卡组合 0ms 瞬切免重探）。
fn win_caps_store_path() -> std::path::PathBuf {
    default_hardware_caps_cache_path().with_file_name("hardware-caps-win-v6-store.json")
}

/// MFT 正确性拒绝跨进程持久化伴随文件路径（仅保存 `Correctness` 缺陷，与 `win-caps-v6` 共用 `io.lock`）。
fn win_mft_correctness_path() -> std::path::PathBuf {
    default_hardware_caps_cache_path().with_file_name("hardware-caps-win-v6-mft.json")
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

/// 组合编码与解码双方向适配器指纹（正式生产默认策略；纯函数，便于单测验证同卡与跨卡键隔离）。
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

/// 在双卡指纹上叠加当前编解码路由策略隔离标签：
/// - 正式默认策略（编码 `Auto` + 解码 `Auto|Native`）不附加后缀，共享同一规范缓存键；
/// - 诊断覆盖（如 `RC_DECODER=mf` 或 `RC_ENCODER=mf`）附加 `|enc=...|dec=...`，彻底防止 Core 缓存被诊断模式污染。
pub(crate) fn compose_dual_gpu_fingerprint_with_routing(
    encode: Option<&rc_d3d11::AdapterInfo>,
    decode: Option<&rc_d3d11::AdapterInfo>,
    enc_choice: EncoderBackendChoice,
    dec_pref: crate::decoder_factory::DecoderPreference,
) -> (String, String) {
    let (gpu_id, mut driver_version) = compose_dual_gpu_fingerprint(encode, decode);
    if !(enc_choice == EncoderBackendChoice::Auto && dec_pref.is_native_first()) {
        let enc_tag = match enc_choice {
            EncoderBackendChoice::Auto => "auto",
            EncoderBackendChoice::Nvenc => "nvenc",
            EncoderBackendChoice::Vpl => "onevpl",
            EncoderBackendChoice::Amf => "amf",
            EncoderBackendChoice::Mf => "mf",
        };
        let dec_tag = if dec_pref.is_native_first() {
            "native"
        } else {
            "mf"
        };
        driver_version.push_str(&format!("|enc={enc_tag}|dec={dec_tag}"));
    }
    (gpu_id, driver_version)
}

/// 返回供 `PlatformMediaProvider::hardware_cache_fingerprint` 使用的跨重启持久 `(gpu_id, driver_version)` 指纹。
///
/// 刻意不含开机随机生成的 `AdapterLuid`，防止 Windows 重启后缓存大面积失配；
/// 按当前配置的编码/解码目标显卡分别解析（纯 DXGI 零 UMD 唤醒），双方向不同卡及诊断覆盖均自动隔离缓存。
pub fn hardware_cache_fingerprint() -> Option<(String, String)> {
    let enc = rc_d3d11::resolve_encode_adapter_info();
    let dec = rc_d3d11::resolve_decode_adapter_info();
    Some(compose_dual_gpu_fingerprint_with_routing(
        enc.as_ref(),
        dec.as_ref(),
        crate::active_encoder_backend_choice(),
        crate::decoder_factory::preference_from_env(),
    ))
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

/// 仅在 `CAPS_GENERATION` 仍等于 `expected_gen` 时原子提交 `CAPS` 快照；若已被更新的切卡世代取代则拒绝写入并返回 `false`。
pub(crate) fn commit_caps_if_current_gen(caps: Arc<MediaCaps>, expected_gen: u64) -> bool {
    let mut guard = CAPS.write().unwrap_or_else(|e| e.into_inner());
    if CAPS_GENERATION.load(Ordering::Acquire) != expected_gen {
        return false;
    }
    *guard = Some(caps);
    true
}

/// 仅在 `CAPS_GENERATION` 仍等于 `expected_gen` 时记录探测失败时间戳（防在途旧卡失败误阻塞新卡探测）。
pub(crate) fn record_failed_probe_if_current_gen(now_us: u64, expected_gen: u64) -> bool {
    if CAPS_GENERATION.load(Ordering::Acquire) != expected_gen {
        return false;
    }
    LAST_FAILED_PROBE_US.store(now_us.max(1), Ordering::Release);
    true
}

/// 从 Windows 原生能力磁盘缓存（`hardware-caps-win-v6.json` 或多显卡历史仓）读出能力表，
/// 并导入子进程发现的 MFT 正确性拒绝；若 Core 共享缓存曾被诊断模式覆写或缺失，在持有 `io.lock` 且世代未变时自动回写自愈。
fn load_caps_from_core_cache_with_budget_for_gen(
    lock_budget: Duration,
    expected_gen: u64,
) -> Option<MediaCaps> {
    if !is_default_production_routing() {
        return None;
    }
    // 先于 `io.lock` 解析显卡指纹（避免在持有跨进程文件锁期间做 DXGI 枚举）。
    let key = win_caps_cache_key();
    let path = win_caps_cache_path();
    let core_path = default_hardware_caps_cache_path();
    let io_guard = acquire_cache_io_lock_with_budget(lock_budget);
    // 拿到 `io.lock` 后复核世代号：若期间已发生新的显卡切换，立即中止读盘与自愈写盘，杜绝旧卡覆盖新卡共享缓存。
    if CAPS_GENERATION.load(Ordering::Acquire) != expected_gen {
        return None;
    }
    load_persisted_mft_correctness_locked();
    let entry: HardwareCapsCacheEntry = match load_hardware_caps_cache(&path, &key) {
        Some(found) => {
            if io_guard.is_some()
                && CAPS_GENERATION.load(Ordering::Acquire) == expected_gen
                && load_hardware_caps_cache(&core_path, &key).is_none()
            {
                // Core 共享缓存缺失或曾被诊断模式（如 RC_DECODER=mf）写入隔离键：自动同步回正式规范键。
                let _ = save_hardware_caps_cache(&core_path, &found);
            }
            found
        }
        None => {
            let from_store = load_entry_from_store_locked(&key)?;
            // 命中多显卡历史仓：持锁且世代未变时同步刷新主缓存与 Core 缓存，确保 0ms 瞬切且跨进程一致。
            if io_guard.is_some() && CAPS_GENERATION.load(Ordering::Acquire) == expected_gen {
                let _ = save_hardware_caps_cache(&path, &from_store);
                let _ = save_hardware_caps_cache(&core_path, &from_store);
            }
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
            "来自磁盘缓存（hardware-caps-win-v6.json · {WIN_ENCODER_CACHE_EPOCH}）"
        )],
    })
}

fn load_caps_from_core_cache_for_gen(expected_gen: u64) -> Option<MediaCaps> {
    load_caps_from_core_cache_with_budget_for_gen(
        crate::probe_runner::CACHE_IO_LOCK_BUDGET,
        expected_gen,
    )
}

/// 标记下一轮 `probed_or_probe()` 必须绕过磁盘与内存旧值执行真重检；
/// 刻意保留上一份有效 `CAPS` 直到新探测成功替换，确保超时/失败时不丢失已知能力。
pub fn mark_forced_reprobe_pending() {
    LAST_FAILED_PROBE_US.store(0, Ordering::Release);
    FORCE_REPROBE_PENDING.store(true, Ordering::Release);
}

/// 清除由 `reload_default_hardware_caps_from_disk()` 附带置位的强制重检标记（O(1) 无锁、零磁盘 I/O）。
pub fn clear_forced_reprobe_pending() {
    FORCE_REPROBE_PENDING.store(false, Ordering::Release);
}

/// 显卡偏好发生实质切换时调用：递增 `CAPS_GENERATION` 并立即作废旧卡内存快照防止探测空窗期误报旧卡能力，
/// 再尝试从多卡磁盘仓快速命中新组合缓存（150ms 短锁预算）；若期间已被更新的切卡世代取代则不覆盖新快照。
pub fn on_gpu_preference_changed() -> bool {
    let gen = CAPS_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    LAST_FAILED_PROBE_US.store(0, Ordering::Release);
    FORCE_REPROBE_PENDING.store(false, Ordering::Release);
    rc_encode_mf::clear_transient_mft_rejections();
    {
        let mut guard = CAPS.write().unwrap_or_else(|e| e.into_inner());
        if CAPS_GENERATION.load(Ordering::Acquire) == gen {
            *guard = None;
        }
    }
    let cached = load_caps_from_core_cache_with_budget_for_gen(
        crate::probe_runner::CACHE_IO_LOCK_FAST_BUDGET,
        gen,
    );
    let mut guard = CAPS.write().unwrap_or_else(|e| e.into_inner());
    if CAPS_GENERATION.load(Ordering::Acquire) != gen {
        return guard.is_some();
    }
    let hit = cached.is_some();
    *guard = cached.map(Arc::new);
    hit
}

/// 从磁盘快速重载已落盘的新版能力缓存并原子更新进程内快照（使用 150ms 短锁预算，供 UI 与 IPC 重载调用）。
///
/// 受 `CAPS_GENERATION` 保护：若重载期间并发发生了显卡切换，绝不以旧卡数据覆写新卡快照，直接返回 `false`。
pub fn reload_from_disk_if_present() -> bool {
    let gen = CAPS_GENERATION.load(Ordering::Acquire);
    FORCE_REPROBE_PENDING.store(false, Ordering::Release);
    let Some(caps) = load_caps_from_core_cache_with_budget_for_gen(
        crate::probe_runner::CACHE_IO_LOCK_FAST_BUDGET,
        gen,
    ) else {
        return false;
    };
    commit_caps_if_current_gen(Arc::new(caps), gen)
}

/// 在 Windows 侧已命中磁盘缓存（含 `v6.json` / `v6-store.json`）后同步刷新 Core 内存快照：
/// 若因在途旧卡探测并发覆写 `hardware-caps-cache.json` 导致首次重载未命中，则自愈重试一次，
/// 最终无锁清除 `FORCE_REPROBE_PENDING`，避免二次重复持 `io.lock` 读盘。
pub fn sync_core_caps_after_win_cache_hit() -> bool {
    let mut core_ok = rc_client_core::codec_selector::reload_default_hardware_caps_from_disk();
    if !core_ok && reload_from_disk_if_present() {
        core_ok = rc_client_core::codec_selector::reload_default_hardware_caps_from_disk();
    }
    clear_forced_reprobe_pending();
    core_ok
}

/// 把探测结果（含同卡原厂硬解结构化证据与 MFT 正确性拒绝）写进磁盘缓存；返回是否实际写入。
///
/// 同步刷新 `hardware-caps-win-v6.json`、`hardware-caps-win-v6-store.json`、
/// `hardware-caps-cache.json` 与 `hardware-caps-win-v6-mft.json`，严格在持有 `io.lock` 时成对落盘。
pub fn save_caps_to_core_cache(caps: &MediaCaps) -> bool {
    if !is_default_production_routing() {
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
    // 严格失败关闭：拿不到 `io.lock` 绝不执行无锁的 `v6-store.json` 读-改-写，防并发丢失条目。
    let Some(_io_guard) = acquire_cache_io_lock() else {
        tracing::warn!("[caps] 获取 hardware-caps-win-v6.io 锁超时，放弃本轮写盘以防并发覆盖");
        return false;
    };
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
    let gen = CAPS_GENERATION.load(Ordering::Acquire);
    let force = FORCE_REPROBE_PENDING.swap(false, Ordering::AcqRel);
    let previous = probed();
    let maybe_fresh = if !force {
        if let Some(existing) = previous.clone() {
            return existing;
        }
        // 先于 `LAST_FAILED_PROBE_US` 检查磁盘缓存：若同机另一进程刚落盘 `v6.json`，
        // 立即命中并清零失败时间戳，绝不因 2s 合并窗误触 Core `permanently_fallback`。
        if let Some(cached) = load_caps_from_core_cache_for_gen(gen) {
            Some(cached)
        } else {
            let now_us = rc_win32core::host_time_us();
            let last_fail = LAST_FAILED_PROBE_US.load(Ordering::Acquire);
            if last_fail != 0 && now_us.saturating_sub(last_fail) < FAILED_PROBE_COALESCE_US {
                return Arc::new(MediaCaps {
                    notes: vec!["同轮探测刚失败或锁忙，合并跳过二次重探".to_string()],
                    ..MediaCaps::default()
                });
            }
            None
        }
    } else {
        None
    };

    let deadline = Instant::now() + crate::probe_runner::PROBE_TOTAL_BUDGET;
    let is_prod = is_default_production_routing();

    let fresh_opt = if let Some(cached) = maybe_fresh {
        Some(cached)
    } else if rc_win32core::is_prelogin_mode() {
        // 登录前受限模式严禁以 LocalSystem 拉起 rc-cli.exe 或在本进程内探测写盘，直接返回默认空表（不缓存、不写盘）
        return Arc::new(MediaCaps {
            notes: vec!["登录前模式跳过硬件能力探测（不拉起 rc-cli / 不写盘）".to_string()],
            ..MediaCaps::default()
        });
    } else if !is_prod {
        // 诊断覆盖模式（如 RC_DECODER=mf / RC_ENCODER=mf）在本进程探测，绝不写盘污染正式 `v6` 缓存。
        Some(probe())
    } else {
        // 非强制冷启动允许最多等待 12s（短于 17s 截止与 Core 20s 租约），等另一进程的 `rc-cli probe-caps`
        // 落盘后直接复用，彻底避免双进程并发冷启动误触 Core 熔断。
        let lock_budget = if force {
            crate::probe_runner::PROBE_LOCK_BUDGET
        } else {
            crate::probe_runner::PROBE_LOCK_PASSIVE_BUDGET
        };
        let probe_guard = acquire_probe_cross_proc_lock_with_budget(lock_budget);
        if probe_guard.is_none() {
            if !force {
                load_caps_from_core_cache_for_gen(gen)
            } else {
                tracing::warn!("[caps] 跨进程硬件探测锁繁忙（≤2s），放弃本轮重检以防重复抢占 GPU");
                None
            }
        } else if !force {
            if let Some(cached) = load_caps_from_core_cache_for_gen(gen) {
                Some(cached)
            } else {
                invalidate_legacy_cache_if_migrating();
                run_child_or_missing_fallback(deadline, gen)
            }
        } else {
            run_child_or_missing_fallback(deadline, gen)
        }
    };

    if let Some(caps) = fresh_opt {
        let arc = Arc::new(caps);
        if commit_caps_if_current_gen(Arc::clone(&arc), gen) {
            LAST_FAILED_PROBE_US.store(0, Ordering::Release);
            arc
        } else {
            // 探测期间已发生显卡切换：绝不以旧卡结果污染 `CAPS`，返回当前最新快照（或空默认表交新世代重探）。
            probed().unwrap_or(arc)
        }
    } else {
        let _ = record_failed_probe_if_current_gen(rc_win32core::host_time_us(), gen);
        probed().or(previous).unwrap_or_else(|| {
            Arc::new(MediaCaps {
                notes: vec!["本轮探测未完成（锁忙/子进程失败或超时），等待下次重试".to_string()],
                ..MediaCaps::default()
            })
        })
    }
}

fn run_child_or_missing_fallback(deadline: Instant, expected_gen: u64) -> Option<MediaCaps> {
    match crate::probe_runner::spawn_probe_child_and_wait(deadline) {
        crate::probe_runner::ProbeChildOutcome::Succeeded => {
            let loaded = load_caps_from_core_cache_for_gen(expected_gen);
            if loaded.is_none() && CAPS_GENERATION.load(Ordering::Acquire) == expected_gen {
                tracing::warn!("[caps] 探测子进程返回成功但未命中预期磁盘缓存，不退回父进程重测");
            }
            loaded
        }
        crate::probe_runner::ProbeChildOutcome::CliMissing => {
            if Instant::now() >= deadline || CAPS_GENERATION.load(Ordering::Acquire) != expected_gen
            {
                return None;
            }
            let fresh = probe();
            if CAPS_GENERATION.load(Ordering::Acquire) == expected_gen {
                let _ = save_caps_to_core_cache(&fresh);
                Some(fresh)
            } else {
                None
            }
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

/// 将同适配器原厂硬解探测命中项归一化为标准硬件解码 [`CodecCapability`]（上限按 `decode_ladder` 封顶；
/// 零宽高非法命中返回 `None`，避免误判为可用硬解或短路 MF 兜底）。
pub(crate) fn native_decode_hit_to_capability(
    hit: &crate::codec_evidence::NativeDecodeProbeHit,
) -> Option<CodecCapability> {
    if hit.max_resolution.width == 0 || hit.max_resolution.height == 0 {
        return None;
    }
    let top = decode_ladder(hit.codec)[0];
    Some(CodecCapability {
        codec: hit.codec,
        hardware: true,
        max_width: hit.max_resolution.width.min(top.width),
        max_height: hit.max_resolution.height.min(top.height),
        max_pixel_rate: DECODE_HW_PIXEL_RATE[codec_index(hit.codec)],
        screen_content_tools: false,
        chroma: ChromaSubsampling::Yuv420,
        latency_tier: if hit.codec == rc_encode::Codec::Av1 {
            LatencyTier::Low
        } else {
            LatencyTier::UltraLow
        },
    })
}

/// 纯探测编排辅助：原厂硬解命中（同 codec 且尺寸有效）时直接采纳并短路跳过 `probe_mf`；未命中时才调用 `probe_mf` 兜底。
pub(crate) fn probe_decode_with(
    codec: rc_encode::Codec,
    caps: &mut MediaCaps,
    probe_native: impl FnOnce() -> Option<crate::codec_evidence::NativeDecodeProbeHit>,
    probe_mf: impl FnOnce(&mut Vec<String>) -> Option<(CodecCapability, String)>,
) {
    // 1) 同适配器原厂硬解优先（NVDEC / oneVPL / AMF；`RC_DECODER=mf` 返回 None）：
    //    原厂确认支持即直接采纳并跳过 MF 探测（与编码端 `probe_encode` 完全对称）。
    if let Some(hit) = probe_native().filter(|h| h.codec == codec) {
        if let Some(cap) = native_decode_hit_to_capability(&hit) {
            caps.notes.push(format!(
                "{codec:?} 解码·硬件(原厂 {})：支持硬解至 {}×{}（已跳过 MF 探测）",
                hit.backend, cap.max_width, cap.max_height
            ));
            caps.native_decode_hits.push(hit);
            caps.decode.push(cap);
            return;
        }
    }

    // 2) 原厂未命中（不支持、驱动未安装、非三厂/WARP 或 `RC_DECODER=mf`）：回退 MF + DXVA 轻量硬件校验。
    if let Some((cap, mft_name)) = probe_mf(&mut caps.notes) {
        caps.mf_hw_decode_codecs.push(codec);
        caps.notes.push(format!(
            "{codec:?} 解码·硬件(MF+DXVA)：{} @ {}×{}",
            mft_name, cap.max_width, cap.max_height
        ));
        caps.decode.push(cap);
        return;
    }

    caps.notes.push(format!(
        "{codec:?} 解码：本机无可用硬件解码器（不将软件解码纳入硬解能力）"
    ));
}

fn probe_decode(
    codec: rc_encode::Codec,
    device: Option<&Arc<rc_d3d11::SharedDevice>>,
    caps: &mut MediaCaps,
) {
    let ladder = decode_ladder(codec);
    let dec_pref = crate::decoder_factory::preference_from_env();
    let hw_dev = device.filter(|d| d.kind() == rc_d3d11::DeviceKind::Hardware);
    probe_decode_with(
        codec,
        caps,
        || {
            crate::codec_evidence::probe_same_adapter_native_decode(
                codec,
                device.map(Arc::as_ref),
                dec_pref,
            )
        },
        |notes| {
            let dev = hw_dev?;
            let mut configured = None;
            for size in ladder {
                match rc_decode_mf::probe_decoder_at_on(codec, *size, Arc::clone(dev)) {
                    Ok(info) => {
                        configured = Some((*size, info));
                        break;
                    }
                    Err(err) => notes.push(format!(
                        "{codec:?} 解码(MF) {}×{} 配不起来：{err}",
                        size.width, size.height
                    )),
                }
            }
            let (ceiling, info) = configured?;
            let hardware_max = info
                .d3d11_aware
                .then(|| rc_decode_mf::gpu_decode_ceiling(codec, &info, dev, ladder))
                .flatten();
            if let Some(cap) = decide_decode(codec, Some(ceiling), hardware_max) {
                Some((cap, info.mft))
            } else {
                notes.push(format!(
                    "{codec:?} 解码(MF)：{} 不具备 DXVA 硬解能力",
                    info.mft
                ));
                None
            }
        },
    );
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
