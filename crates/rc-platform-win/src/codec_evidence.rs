//! Windows 编解码能力证据聚合（同适配器原厂硬解优先 + MF 兜底、诚实加速归属与快照构造）。
//!
//! 职责：
//! - 将同适配器原厂硬解轻量探测（NVIDIA NVDEC / Intel oneVPL / AMD AMF）与 MF+DXVA 兜底解耦，
//!   避免未装微软商店扩展或 MF 仅存在软解时掩盖同卡可用原厂硬解；
//! - 保持 `caps.decode` 与默认原厂优先解码路由 100% 镜像一致，结构化证据经 [`CodecEvidenceSnapshot`]
//!   随磁盘缓存持久化并在协商与手动切换路径中复用；
//! - 按编码/解码方向分别输出 [`CodecEvidenceSnapshot`]，区分 `Probing`、`Supported` 与 `Unsupported`。

use rc_encode::Codec;
use rc_pipeline::{
    CodecAccelerationEvidence, CodecCapability, CodecDirection, CodecEvidence,
    CodecEvidenceSnapshot, CodecRestrictionReason, CodecSupportState,
};
use rc_types::Resolution;

use crate::decoder_factory::DecoderPreference;
use crate::media_caps::MediaCaps;

const CANONICAL_CODECS: [Codec; 3] = [Codec::Av1, Codec::Hevc, Codec::H264];

/// 同适配器原厂硬解探测结果（只接受与 `SharedDevice` 同 LUID/厂商的硬件实现）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeDecodeProbeHit {
    /// 编解码格式。
    pub codec: Codec,
    /// 原厂后端短标签（`"nvdec"` / `"onevpl"` / `"amf"`）。
    pub backend: &'static str,
    /// 原厂报告的最大硬解分辨率。
    pub max_resolution: Resolution,
}

/// 在与 `device` 同一块硬件 GPU 上轻量探测原厂硬解候选（零跨卡、严守 `RC_DECODER` 语义）。
///
/// - `DecoderPreference::Mf` 时直接跳过原厂探测；
/// - `Auto` / `Native` 下三厂对称探测：
///   - NVIDIA 查 `rc_decode_nvdec::probe_nvdec(codec, luid)`；
///   - Intel 查 `rc_decode_vpl::probe_vpl_on_adapter(codec, luid, device_id)`；
///   - AMD 查 `rc_decode_amf::probe_amf_decode(codec, dev)`。
pub(crate) fn probe_same_adapter_native_decode(
    codec: Codec,
    device: Option<&rc_d3d11::SharedDevice>,
    pref: DecoderPreference,
) -> Option<NativeDecodeProbeHit> {
    if !pref.is_native_first() {
        return None;
    }
    let dev = device.filter(|d| d.kind() == rc_d3d11::DeviceKind::Hardware)?;
    let info = dev.adapter_info();
    match info.vendor_id {
        rc_d3d11::VENDOR_NVIDIA => {
            let caps = rc_decode_nvdec::probe_nvdec(codec, info.luid).ok()?;
            if !caps.supported || caps.max_width == 0 || caps.max_height == 0 {
                return None;
            }
            Some(NativeDecodeProbeHit {
                codec,
                backend: "nvdec",
                max_resolution: Resolution::new(caps.max_width, caps.max_height),
            })
        }
        rc_d3d11::VENDOR_INTEL => {
            let caps =
                rc_decode_vpl::probe_vpl_on_adapter(codec, info.luid, info.device_id).ok()?;
            if !caps.supported || caps.max_width == 0 || caps.max_height == 0 {
                return None;
            }
            Some(NativeDecodeProbeHit {
                codec,
                backend: "onevpl",
                max_resolution: Resolution::new(caps.max_width, caps.max_height),
            })
        }
        rc_d3d11::VENDOR_AMD => {
            let caps = rc_decode_amf::probe_amf_decode(codec, dev).ok()?;
            if !caps.supported || caps.max_width == 0 || caps.max_height == 0 {
                return None;
            }
            Some(NativeDecodeProbeHit {
                codec,
                backend: "amf",
                max_resolution: Resolution::new(caps.max_width, caps.max_height),
            })
        }
        _ => None,
    }
}

fn find_cap(caps: &[CodecCapability], codec: Codec) -> Option<&CodecCapability> {
    caps.iter()
        .filter(|c| c.codec == codec)
        .max_by_key(|c| (c.hardware, c.max_pixel_rate))
}

fn persisted_hw_decode_evidence(
    probed_media: Option<&MediaCaps>,
    codec: Codec,
) -> Option<&CodecEvidence> {
    probed_media?
        .probed_evidence
        .as_ref()?
        .decode_for(codec)
        .filter(|e| {
            e.support == CodecSupportState::Supported
                && e.acceleration == CodecAccelerationEvidence::VerifiedHardware
        })
}

fn build_direction_evidence(
    direction: CodecDirection,
    caps: &[CodecCapability],
    probed_media: Option<&MediaCaps>,
    is_probing: bool,
    revision: u64,
) -> Vec<CodecEvidence> {
    let mut out = Vec::with_capacity(CANONICAL_CODECS.len());
    for codec in CANONICAL_CODECS {
        let cap = find_cap(caps, codec);

        // 1) 已证实硬件档直接胜出。
        if let Some(c) = cap.filter(|c| c.hardware) {
            out.push(
                CodecEvidence::supported(
                    direction,
                    codec,
                    CodecAccelerationEvidence::VerifiedHardware,
                    revision,
                )
                .with_confirmed_max_dims(c.max_width, c.max_height),
            );
            continue;
        }

        // 2) 解码方向：即使 MF 不可用或仅探测出软解，若同适配器原厂硬解（NVDEC / oneVPL / AMF）可用
        // （本进程现探命中或磁盘缓存恢复的已验证硬解证据），仍向上层报告可尝试的硬件支持！
        if direction == CodecDirection::Decode {
            if let Some(cap) = probed_media
                .and_then(|m| m.native_decode_for(codec))
                .and_then(crate::media_caps::native_decode_hit_to_capability)
            {
                out.push(
                    CodecEvidence::supported(
                        direction,
                        codec,
                        CodecAccelerationEvidence::VerifiedHardware,
                        revision,
                    )
                    .with_confirmed_max_dims(cap.max_width, cap.max_height),
                );
                continue;
            }
            if let Some(persisted) = persisted_hw_decode_evidence(probed_media, codec) {
                let mut ev = CodecEvidence::supported(
                    direction,
                    codec,
                    CodecAccelerationEvidence::VerifiedHardware,
                    revision,
                );
                if let (Some(w), Some(h)) = (persisted.max_width, persisted.max_height) {
                    ev = ev.with_confirmed_max_dims(w, h);
                }
                out.push(ev);
                continue;
            }
        }

        // 3) 若仅有已实测的软件档（如 MF 软编/软解），如实上报 Software。
        if let Some(c) = cap {
            out.push(
                CodecEvidence::supported(
                    direction,
                    codec,
                    CodecAccelerationEvidence::Software,
                    revision,
                )
                .with_confirmed_max_dims(c.max_width, c.max_height),
            );
            continue;
        }

        // 4) 尚未探测完成（或上一轮探测未完成）→ Probing；已探测确认无实现 → Unsupported。
        if is_probing {
            out.push(CodecEvidence {
                direction,
                codec,
                support: CodecSupportState::Probing,
                has_candidate: true,
                acceleration: CodecAccelerationEvidence::Unverified,
                max_width: None,
                max_height: None,
                reason: CodecRestrictionReason::Probing,
                revision,
            });
        } else {
            out.push(CodecEvidence::unsupported(
                direction,
                codec,
                CodecRestrictionReason::NoImplementation,
                revision,
            ));
        }
    }
    out
}

/// 构造 Windows 平台双方向 [`CodecEvidenceSnapshot`]（纯内存聚合，零 GPU/磁盘阻塞）。
pub(crate) fn build_codec_evidence_snapshot(
    probed_media: Option<&MediaCaps>,
    encode_caps: &[CodecCapability],
    decode_caps: &[CodecCapability],
    revision: u64,
) -> CodecEvidenceSnapshot {
    let is_probing = probed_media.is_none() && encode_caps.is_empty() && decode_caps.is_empty();
    let encode = build_direction_evidence(
        CodecDirection::Encode,
        encode_caps,
        probed_media,
        is_probing,
        revision,
    );
    let decode = build_direction_evidence(
        CodecDirection::Decode,
        decode_caps,
        probed_media,
        is_probing,
        revision,
    );
    CodecEvidenceSnapshot {
        encode,
        decode,
        revision,
    }
}

#[cfg(test)]
#[path = "codec_evidence_tests.rs"]
mod tests;
