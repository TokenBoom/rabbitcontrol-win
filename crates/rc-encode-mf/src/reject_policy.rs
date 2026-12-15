//! Media Foundation 硬件编码 MFT 分类拒绝策略（区分正确性缺陷与瞬时/性能失败，支持跨进程持久化正确性拒绝）。
//!
//! - **正确性缺陷（`Correctness`）**：首帧为空、关键帧不可识别、开放 GOP / B 帧违规。
//!   此类缺陷对 `Auto` 与显式 `Hardware` 均生效，禁止靠手动强选绕过损坏码流，并经子进程持久化回传父进程；
//! - **瞬时或性能失败（`TransientOrPerf`）**：设备忙、编码超时或单次自测失败。
//!   仅在进程内 `Auto` 选型期间暂避，不跨重启持久化，允许显式 `Hardware` 手动尝试并在强制重检时清除。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use rc_encode::Codec;
use rc_types::Resolution;
use serde::{Deserialize, Serialize};

const BASELINE_HW_PIXELS: u64 = 1920 * 1080;

/// MFT 拒绝失败分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MftRejectKind {
    /// 码流正确性缺陷（首帧为空 / 无法识别 IDR / 开放 GOP / B 帧违规）。
    Correctness,
    /// 瞬时故障或性能不足（设备忙 / 超时 / 吞吐偏低）。
    TransientOrPerf,
}

/// 跨进程持久化的 MFT 正确性拒绝条目（仅保存 `Correctness`，按适配器型号+驱动版本+MFT 名称隔离）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedCorrectnessRejection {
    /// 编码格式（`"h264"` / `"hevc"` / `"av1"`）。
    pub codec: String,
    /// 按持久化适配器指纹 + 驱动版本 + MFT 名称拼接的唯一键。
    pub mft_key: String,
    /// 已验证通过的最大像素数。
    pub max_passed_pixels: u64,
    /// 触发正确性拒绝的最小像素数（`0` 表示全分辨率不可用）。
    pub min_failed_pixels: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct MftHealthBand {
    max_passed_pixels: u64,
    min_failed_pixels: Option<u64>,
}

impl MftHealthBand {
    fn record_pass(&mut self, pixels: u64) {
        self.max_passed_pixels = self.max_passed_pixels.max(pixels);
    }

    fn record_fail(&mut self, pixels: u64) {
        let limit = if pixels <= BASELINE_HW_PIXELS && self.max_passed_pixels == 0 {
            0
        } else {
            pixels
        };
        self.min_failed_pixels = Some(self.min_failed_pixels.map_or(limit, |prev| prev.min(limit)));
    }

    fn is_rejected(&self, pixels: u64) -> bool {
        self.min_failed_pixels
            .is_some_and(|limit| pixels >= limit && pixels > self.max_passed_pixels)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct MftClassifiedHealth {
    correctness: MftHealthBand,
    transient: MftHealthBand,
}

fn table() -> &'static Mutex<HashMap<(Codec, String), MftClassifiedHealth>> {
    static TABLE: OnceLock<Mutex<HashMap<(Codec, String), MftClassifiedHealth>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn resolution_pixels(resolution: Resolution) -> u64 {
    u64::from(resolution.width) * u64::from(resolution.height)
}

fn codec_to_str(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "h264",
        Codec::Hevc => "hevc",
        Codec::Av1 => "av1",
    }
}

fn str_to_codec(s: &str) -> Option<Codec> {
    match s.trim().to_ascii_lowercase().as_str() {
        "h264" => Some(Codec::H264),
        "hevc" => Some(Codec::Hevc),
        "av1" => Some(Codec::Av1),
        _ => None,
    }
}

/// 构造按持久化适配器型号与 UMD 驱动版本隔离的 MFT 唯一键（避免子进程/重启后 LUID 变化失效）。
pub(crate) fn mft_policy_key_for_adapter(
    adapter: Option<&rc_d3d11::AdapterInfo>,
    mft_friendly_name: &str,
) -> String {
    if let Some(info) = adapter {
        return format!("{}|{mft_friendly_name}", info.persistent_fingerprint());
    }
    match rc_d3d11::probe::primary_adapter_persistent_fingerprint() {
        Some(fp) => format!("{fp}|{mft_friendly_name}"),
        None => mft_friendly_name.to_string(),
    }
}

/// 记录硬件编码 MFT 在指定适配器与分辨率下自测通过。
pub(crate) fn record_pass_for_adapter(
    adapter: Option<&rc_d3d11::AdapterInfo>,
    codec: Codec,
    mft_name: &str,
    resolution: Resolution,
) {
    let key = (codec, mft_policy_key_for_adapter(adapter, mft_name));
    record_pass_with_key(key, resolution);
}

fn record_pass_with_key(key: (Codec, String), resolution: Resolution) {
    let pixels = resolution_pixels(resolution);
    let mut guard = table().lock().unwrap_or_else(|e| e.into_inner());
    let entry = guard.entry(key).or_default();
    entry.correctness.record_pass(pixels);
    entry.transient.record_pass(pixels);
}

/// 记录硬件编码 MFT 在指定适配器与分辨率下按分类失败。
pub(crate) fn record_fail_for_adapter(
    adapter: Option<&rc_d3d11::AdapterInfo>,
    codec: Codec,
    mft_name: &str,
    resolution: Resolution,
    kind: MftRejectKind,
) {
    let key = (codec, mft_policy_key_for_adapter(adapter, mft_name));
    record_fail_with_key(key, resolution, kind);
}

fn record_fail_with_key(key: (Codec, String), resolution: Resolution, kind: MftRejectKind) {
    let pixels = resolution_pixels(resolution);
    let mut guard = table().lock().unwrap_or_else(|e| e.into_inner());
    let entry = guard.entry(key).or_default();
    match kind {
        MftRejectKind::Correctness => entry.correctness.record_fail(pixels),
        MftRejectKind::TransientOrPerf => entry.transient.record_fail(pixels),
    }
}

/// 一次性评估 MFT 在指定适配器、选择档位与分辨率下是否应被跳过（仅查询一次适配器键与表锁）。
///
/// - `check_correctness`：对 `Auto` 与显式 `Hardware` 均为 `true`；
/// - `check_transient`：仅对 `Auto` 为 `true`，`Hardware` 手动尝试不被瞬时/性能失败拦截。
pub(crate) fn is_rejected_for_selection_on_adapter(
    adapter: Option<&rc_d3d11::AdapterInfo>,
    codec: Codec,
    mft_name: &str,
    resolution: Resolution,
    check_correctness: bool,
    check_transient: bool,
) -> bool {
    if !check_correctness && !check_transient {
        return false;
    }
    let key = (codec, mft_policy_key_for_adapter(adapter, mft_name));
    is_rejected_for_key(&key, resolution, check_correctness, check_transient)
}

fn is_rejected_for_key(
    key: &(Codec, String),
    resolution: Resolution,
    check_correctness: bool,
    check_transient: bool,
) -> bool {
    let pixels = resolution_pixels(resolution);
    table()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(key)
        .is_some_and(|h| {
            (check_correctness && h.correctness.is_rejected(pixels))
                || (check_transient && h.transient.is_rejected(pixels))
        })
}

/// 导出本进程收集的全部「正确性拒绝」条目（供 `rc-cli probe-caps` 子进程随能力缓存持久化回传父进程）。
pub fn export_correctness_rejections() -> Vec<PersistedCorrectnessRejection> {
    let guard = table().lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    for ((codec, mft_key), health) in guard.iter() {
        if let Some(min_failed) = health.correctness.min_failed_pixels {
            out.push(PersistedCorrectnessRejection {
                codec: codec_to_str(*codec).to_string(),
                mft_key: mft_key.clone(),
                max_passed_pixels: health.correctness.max_passed_pixels,
                min_failed_pixels: min_failed,
            });
        }
    }
    out
}

/// 导入子进程持久化的「正确性拒绝」条目至当前父进程表（仅合入 `Correctness`，绝不注入瞬时失败）。
pub fn import_correctness_rejections(items: &[PersistedCorrectnessRejection]) {
    let mut guard = table().lock().unwrap_or_else(|e| e.into_inner());
    for item in items {
        let Some(codec) = str_to_codec(&item.codec) else {
            continue;
        };
        if item.mft_key.trim().is_empty() {
            continue;
        }
        let entry = guard.entry((codec, item.mft_key.clone())).or_default();
        entry.correctness.max_passed_pixels = entry
            .correctness
            .max_passed_pixels
            .max(item.max_passed_pixels);
        entry.correctness.min_failed_pixels = Some(
            entry
                .correctness
                .min_failed_pixels
                .map_or(item.min_failed_pixels, |prev| {
                    prev.min(item.min_failed_pixels)
                }),
        );
    }
}

/// 清除全部瞬时/性能拒绝记录（供强制重检或显式重试调用，保留已确认的正确性缺陷保护）。
pub fn clear_transient_mft_rejections() {
    let mut guard = table().lock().unwrap_or_else(|e| e.into_inner());
    for entry in guard.values_mut() {
        entry.transient = MftHealthBand::default();
    }
}

#[cfg(test)]
#[path = "reject_policy_tests.rs"]
mod tests;
