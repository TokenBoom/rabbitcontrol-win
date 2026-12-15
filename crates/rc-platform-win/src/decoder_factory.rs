//! 解码器工厂：按渲染适配器 VendorId 与用户偏好路由解码后端（方案 §3.1）。
//!
//! 已实装：Media Foundation（兜底）、NVIDIA NVDEC（`rc-decode-nvdec`）、Intel oneVPL
//! （`rc-decode-vpl`）与 AMD AMF（`rc-decode-amf`），原厂后端均需 `Native` 偏好才启用。
//!
//! **默认策略与红线**：`DecoderPreference::Auto` 优先使用 Media Foundation 硬解；仅当 MF 缺失（未装商店扩展）
//! 或实测为软件解码时，回退至同卡原厂硬解（NVDEC / oneVPL）。偏好来自环境变量 `RC_DECODER=auto|native|mf`（见 [`preference_from_env`]）。
//! **AMF 无 AMD 实机验证前，严禁将 AMF 放入 `Auto` 默认路径，仅限 `RC_DECODER=native` 显式开启。**
//!
//! **能力探测一致性**：`media_caps::probe_decode` 与本工厂路由 100% 镜像对齐，仅在 MF+DXVA 或同卡可用原厂硬解命中时上报硬解支持。
//!
//! 约束：工厂可重入，**无 static / 会话级缓存、不持锁**。core 会在会话中途
//! （`codec_swap`）重新调用 `create_decoder`，每次都必须重新取适配器信息并重新路由。

use std::sync::Arc;

use rc_d3d11::SharedDevice;
use rc_decode::Decoder;
use rc_pipeline::{CodecAccelerationEvidence, CodecAttemptPolicy, CreatedDecoder, PipelineConfig};
use rc_types::{Error, Resolution, Result};

const VENDOR_NVIDIA: u32 = 0x10DE;
const VENDOR_INTEL: u32 = 0x8086;
const VENDOR_AMD: u32 = 0x1002;

/// 解码后端种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecoderBackendKind {
    /// NVIDIA NVDEC。
    Nvdec,
    /// Intel oneVPL / QuickSync。
    Vpl,
    /// AMD AMF（无 AMD 实机验证前仅限 `RC_DECODER=native` 显式开启，D5 亦不得纳入 `Auto`）。
    Amf,
    /// Media Foundation（硬件优先，软件兜底，由 MFT 枚举决定）。
    MfHardware,
}

impl DecoderBackendKind {
    fn name(self) -> &'static str {
        match self {
            Self::Nvdec => "nvdec",
            Self::Vpl => "onevpl",
            Self::Amf => "amf",
            Self::MfHardware => "mediafoundation",
        }
    }
}

/// 用户解码后端偏好。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DecoderPreference {
    /// 自动。当前（A/B 数据证明前）等价于只选 MF，见 [`route_candidates`]。
    #[default]
    Auto,
    /// 优先原厂，MF 兜底。
    Native,
    /// 只用 MF。
    Mf,
}

/// 环境变量名。
const ENV_DECODER: &str = "RC_DECODER";

/// 解析偏好字符串（大小写不敏感，忽略首尾空白）。返回 `(偏好, 是否非法)`：
/// 未设置（`None`）= Auto；非法值 = Auto 且标记非法，由调用方 warn。
pub(crate) fn parse_preference(raw: Option<&str>) -> (DecoderPreference, bool) {
    let Some(raw) = raw else {
        return (DecoderPreference::Auto, false);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => (DecoderPreference::Auto, false),
        "native" => (DecoderPreference::Native, false),
        "mf" => (DecoderPreference::Mf, false),
        _ => (DecoderPreference::Auto, true),
    }
}

/// 读取 `RC_DECODER`（每次调用都读，不缓存）。
pub(crate) fn preference_from_env() -> DecoderPreference {
    let raw = std::env::var(ENV_DECODER).ok();
    let (pref, invalid) = parse_preference(raw.as_deref());
    if invalid {
        tracing::warn!(value = ?raw, "RC_DECODER 取值非法（应为 auto|native|mf），按 auto 处理");
    }
    pref
}

/// 旧版纯路由函数（供 `create_decoder_via_factory` 使用）：仅 `Native` 前置原厂后端，`MfHardware` 在末尾。
/// 实际会话硬解路由由 `route_candidates_for_attempt` 负责（`Auto` 下 MF 优先并在不可用时回退同卡 NVDEC / oneVPL，严禁 AMF 进入 `Auto`）。
pub(crate) fn route_candidates(
    vendor_id: u32,
    _codec: rc_encode::Codec,
    pref: DecoderPreference,
) -> Vec<DecoderBackendKind> {
    let mut out = Vec::with_capacity(2);
    // 重要红线：AMF 无 AMD 实机验证前不得放入 Auto 默认路径，仅限 `RC_DECODER=native` 显式开启。
    if pref == DecoderPreference::Native {
        match vendor_id {
            VENDOR_NVIDIA => out.push(DecoderBackendKind::Nvdec),
            VENDOR_INTEL => out.push(DecoderBackendKind::Vpl),
            VENDOR_AMD => out.push(DecoderBackendKind::Amf),
            _ => {}
        }
    }
    out.push(DecoderBackendKind::MfHardware);
    out
}

/// 该后端当前是否已实装且本机可用。
fn implemented(kind: DecoderBackendKind) -> bool {
    match kind {
        DecoderBackendKind::MfHardware => true,
        DecoderBackendKind::Nvdec => rc_decode_nvdec::is_available(),
        DecoderBackendKind::Vpl => rc_decode_vpl::is_available(),
        DecoderBackendKind::Amf => rc_decode_amf::is_available(),
    }
}

/// 从候选里滤出已实装的后端（保持顺序）；纯函数，便于测试。
pub(crate) fn select_available(
    candidates: &[DecoderBackendKind],
    is_implemented: impl Fn(DecoderBackendKind) -> bool,
) -> Vec<DecoderBackendKind> {
    candidates
        .iter()
        .copied()
        .filter(|k| {
            let ok = is_implemented(*k);
            if !ok {
                tracing::debug!(backend = k.name(), "解码后端不可用或尚未实装，跳过");
            }
            ok
        })
        .collect()
}

fn create_mf(cfg: &PipelineConfig, shared: Arc<SharedDevice>) -> Result<Box<dyn Decoder>> {
    // H.264 / HEVC / AV1 都按本机实际有的解码 MFT 来（硬件在前、软件兜底）；声明尺寸
    // 取协商出来的画面尺寸——商店的解码扩展认死理，不带尺寸配不起来
    let dec = rc_decode_mf::new_decoder_on(
        rc_decode_mf::MfDecoderConfig {
            codec: cfg.codec,
            frame_size: cfg.resolution.to_even(),
            max_resolution: Resolution::new(
                cfg.resolution.width.max(4096),
                cfg.resolution.height.max(4096),
            ),
            // 会话里的解码器按默认线程数跑；单线程只是能力探测时为了量得准
            single_thread: false,
        },
        shared,
    )?;
    Ok(Box::new(dec))
}

fn create_nvdec(cfg: &PipelineConfig, shared: Arc<SharedDevice>) -> Result<Box<dyn Decoder>> {
    // probe 判定 unsupported（codec 不支持 / LUID 不匹配 / 声明尺寸超限）也经 `Error` 返回，
    // 由调用方降级到 MF。
    let dec = rc_decode_nvdec::NvdecDecoder::new_on(
        rc_decode_nvdec::NvdecConfig {
            codec: cfg.codec,
            frame_size: cfg.resolution.to_even(),
            max_resolution: Resolution::new(
                cfg.resolution.width.max(4096),
                cfg.resolution.height.max(4096),
            ),
        },
        shared,
    )?;
    Ok(Box::new(dec))
}

fn create_vpl(cfg: &PipelineConfig, shared: Arc<SharedDevice>) -> Result<Box<dyn Decoder>> {
    // probe 判定 unsupported（codec 不支持 / LUID 不匹配 / 声明尺寸超限）也经 `Error` 返回，
    // 由调用方降级到 MF。
    let dec = rc_decode_vpl::VplDecoder::new_on(
        rc_decode_vpl::VplDecoderConfig {
            codec: cfg.codec,
            frame_size: cfg.resolution.to_even(),
            max_resolution: Resolution::new(
                cfg.resolution.width.max(4096),
                cfg.resolution.height.max(4096),
            ),
        },
        shared,
    )?;
    Ok(Box::new(dec))
}

fn create_amf(cfg: &PipelineConfig, shared: Arc<SharedDevice>) -> Result<Box<dyn Decoder>> {
    // probe 判定 unsupported（非 AMD 适配器 / codec 不支持 / 声明尺寸超限）也经 `Error` 返回，
    // 由调用方 warn 并降级到 MF。
    let dec = rc_decode_amf::AmfDecoder::new_on(
        rc_decode_amf::AmfDecoderConfig {
            codec: cfg.codec,
            frame_size: cfg.resolution.to_even(),
            max_resolution: Resolution::new(
                cfg.resolution.width.max(4096),
                cfg.resolution.height.max(4096),
            ),
        },
        shared,
    )?;
    Ok(Box::new(dec))
}

/// 按候选顺序依次尝试 `create`，首个成功者胜出；失败 warn 后降级到下一个。纯逻辑，便于测试。
pub(crate) fn try_candidates<T>(
    candidates: &[DecoderBackendKind],
    mut create: impl FnMut(DecoderBackendKind) -> Result<T>,
) -> Result<(T, &'static str)> {
    let mut last_err: Option<Error> = None;
    for &kind in candidates {
        match create(kind) {
            Ok(dec) => return Ok((dec, kind.name())),
            Err(e) => {
                tracing::warn!(backend = kind.name(), error = ?e, "解码器创建失败，尝试后续候选");
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Decoder("无可用解码后端".into())))
}

/// 纯路由函数：按偏好与单会话尝试策略给出候选后端顺序（无环境变量修改、无跨会话状态）。
///
/// - 默认 `Auto` 且 `allow_native_fallback == true`：保持 MF 硬解优先，并在 MF 缺失或纯软解时追加同卡 NVDEC / oneVPL；
/// - `RC_DECODER=mf` 严格只选 MF；
/// - AMD AMF 严格遵守红线，仅限 `RC_DECODER=native` 显式开启。
pub(crate) fn route_candidates_for_attempt(
    vendor_id: u32,
    codec: rc_encode::Codec,
    pref: DecoderPreference,
    allow_native_fallback: bool,
) -> Vec<DecoderBackendKind> {
    if pref != DecoderPreference::Auto || !allow_native_fallback {
        return route_candidates(vendor_id, codec, pref);
    }
    let mut out = Vec::with_capacity(2);
    out.push(DecoderBackendKind::MfHardware);
    match vendor_id {
        VENDOR_NVIDIA => out.push(DecoderBackendKind::Nvdec),
        VENDOR_INTEL => out.push(DecoderBackendKind::Vpl),
        _ => {}
    }
    out
}

fn mf_decoder_acceleration_evidence(
    codec: rc_encode::Codec,
    info: &rc_decode_mf::DecoderInfo,
    device: &SharedDevice,
) -> CodecAccelerationEvidence {
    // 1) 纯软件 MFT（既非硬件 MFT 也不认 D3D11）直接诚实判为 Software。
    if !info.hardware && !info.d3d11_aware {
        return CodecAccelerationEvidence::Software;
    }
    // 2) 若本进程探测快照已确认 MF+DXVA 硬解支持该格式，直接回报 VerifiedHardware。
    if let Some(caps) = crate::media_caps::probed() {
        if caps.mf_hw_decode_codecs.contains(&codec) {
            return CodecAccelerationEvidence::VerifiedHardware;
        }
    }
    // 3) 毫秒级 DXVA Profile 校验（零帧测速，覆盖磁盘缓存重载与首连未探完场景）：
    //    仅当显卡确认具备对应 DXVA 硬件解码档且 MFT 支持 D3D11 时判定 VerifiedHardware，否则诚实回报 Software。
    if info.d3d11_aware && device.kind() == rc_d3d11::DeviceKind::Hardware {
        if rc_decode_mf::gpu_decode_ceiling(codec, info, device, &[Resolution::new(1920, 1080)])
            .is_some()
        {
            return CodecAccelerationEvidence::VerifiedHardware;
        }
        return CodecAccelerationEvidence::Software;
    }
    CodecAccelerationEvidence::Software
}

fn create_mf_with_evidence(
    cfg: &PipelineConfig,
    shared: Arc<SharedDevice>,
    require_hardware: bool,
) -> Result<(Box<dyn Decoder>, CodecAccelerationEvidence)> {
    let dec = rc_decode_mf::new_decoder_on(
        rc_decode_mf::MfDecoderConfig {
            codec: cfg.codec,
            frame_size: cfg.resolution.to_even(),
            max_resolution: Resolution::new(
                cfg.resolution.width.max(4096),
                cfg.resolution.height.max(4096),
            ),
            single_thread: false,
        },
        Arc::clone(&shared),
    )?;
    let accel = mf_decoder_acceleration_evidence(cfg.codec, dec.info(), &shared);
    if require_hardware && accel == CodecAccelerationEvidence::Software {
        return Err(Error::Decoder(format!(
            "Media Foundation {:?} 仅存在软件/CPU 解码实现（{}），不满足强制硬解策略",
            cfg.codec,
            dec.info().mft
        )));
    }
    Ok((Box::new(dec), accel))
}

/// 经工厂按单会话尝试策略创建解码器并返回结构化硬件加速证据（不缓存、不持锁）。
pub(crate) fn create_decoder_for_attempt(
    cfg: &PipelineConfig,
    pref: DecoderPreference,
    policy: &CodecAttemptPolicy,
) -> Result<CreatedDecoder> {
    let shared = SharedDevice::for_decode().map_err(Error::InvalidConfig)?;

    // 严格遵守用户禁用硬件解码偏好（cfg.prefer_hardware == false）：不路由至纯硬解原厂后端。
    if !cfg.prefer_hardware {
        if policy.require_hardware {
            return Err(Error::Decoder(format!(
                "当前会话已关闭硬件解码，无法满足 {:?} 强制硬解尝试策略",
                cfg.codec
            )));
        }
        let (decoder, acceleration) = create_mf_with_evidence(cfg, shared, false)?;
        return Ok(CreatedDecoder {
            decoder,
            label: DecoderBackendKind::MfHardware.name(),
            acceleration,
        });
    }

    let vendor_id = if shared.kind() == rc_d3d11::DeviceKind::Hardware {
        shared.adapter_info().vendor_id
    } else {
        0
    };
    // 默认 Auto 下保持 MF 硬解优先；当 MF 缺失（未装商店扩展）或仅软解时，允许回退同卡 NVDEC / oneVPL
    // （AMD AMF 严守红线，Auto 下绝不纳入，仅限 RC_DECODER=native）。
    let allow_native_fallback = pref != DecoderPreference::Mf;
    let routed = route_candidates_for_attempt(vendor_id, cfg.codec, pref, allow_native_fallback);
    let candidates = select_available(&routed, implemented);
    let has_native_after_mf = candidates
        .iter()
        .position(|k| matches!(k, DecoderBackendKind::MfHardware))
        .is_some_and(|mf_idx| {
            candidates[mf_idx + 1..]
                .iter()
                .any(|k| !matches!(k, DecoderBackendKind::MfHardware))
        });
    let mut last_err: Option<Error> = None;
    let mut deferred_sw_mf: Option<CreatedDecoder> = None;

    for kind in candidates {
        let res = match kind {
            DecoderBackendKind::MfHardware => {
                // 后续存在同卡原厂硬解候选（NVDEC / oneVPL）时，若 MF 实测为 CPU/软件则暂存并优先尝试同卡原厂硬解。
                let defer_sw =
                    !policy.require_hardware && allow_native_fallback && has_native_after_mf;
                match create_mf_with_evidence(cfg, Arc::clone(&shared), policy.require_hardware) {
                    Ok((decoder, CodecAccelerationEvidence::Software)) if defer_sw => {
                        deferred_sw_mf = Some(CreatedDecoder {
                            decoder,
                            label: kind.name(),
                            acceleration: CodecAccelerationEvidence::Software,
                        });
                        continue;
                    }
                    other => other,
                }
            }
            DecoderBackendKind::Nvdec => create_nvdec(cfg, Arc::clone(&shared))
                .map(|d| (d, CodecAccelerationEvidence::VerifiedHardware)),
            DecoderBackendKind::Vpl => create_vpl(cfg, Arc::clone(&shared))
                .map(|d| (d, CodecAccelerationEvidence::VerifiedHardware)),
            DecoderBackendKind::Amf => create_amf(cfg, Arc::clone(&shared))
                .map(|d| (d, CodecAccelerationEvidence::VerifiedHardware)),
        };
        match res {
            Ok((decoder, acceleration)) => {
                return Ok(CreatedDecoder {
                    decoder,
                    label: kind.name(),
                    acceleration,
                });
            }
            Err(e) => {
                tracing::warn!(backend = kind.name(), error = ?e, "解码器创建失败，尝试后续候选");
                last_err = Some(e);
            }
        }
    }
    if let Some(sw) = deferred_sw_mf {
        return Ok(sw);
    }
    Err(last_err.unwrap_or_else(|| Error::Decoder("无可用解码后端".into())))
}

/// 经工厂创建解码器。每次调用都重新取适配器信息并路由，不缓存、不持锁。
///
/// 偏好由调用方传入；`PlatformMediaProvider` 传 [`preference_from_env`]。
pub(crate) fn create_decoder_via_factory(
    cfg: &PipelineConfig,
    pref: DecoderPreference,
) -> Result<(Box<dyn Decoder>, &'static str)> {
    let shared = SharedDevice::for_decode().map_err(Error::InvalidConfig)?;
    let vendor_id = if shared.kind() == rc_d3d11::DeviceKind::Hardware {
        shared.adapter_info().vendor_id
    } else {
        0
    };
    let routed = route_candidates(vendor_id, cfg.codec, pref);
    let candidates = select_available(&routed, implemented);
    try_candidates(&candidates, |kind| match kind {
        DecoderBackendKind::MfHardware => create_mf(cfg, Arc::clone(&shared)),
        DecoderBackendKind::Nvdec => create_nvdec(cfg, Arc::clone(&shared)),
        DecoderBackendKind::Vpl => create_vpl(cfg, Arc::clone(&shared)),
        DecoderBackendKind::Amf => create_amf(cfg, Arc::clone(&shared)),
    })
}

#[cfg(test)]
#[path = "decoder_factory_tests.rs"]
mod tests;
