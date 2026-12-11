//! 解码器工厂：按渲染适配器 VendorId 与用户偏好路由解码后端（方案 §3.1）。
//!
//! 当前阶段只有 Media Foundation 后端；原厂后端（NVDEC / VPL / AMF）由后续任务卡实装，
//! 工厂遇到未实现后端直接跳过，因此行为与改造前完全等价。
//!
//! 约束：工厂可重入，**无 static / 会话级缓存、不持锁**。core 会在会话中途
//! （`codec_swap`）重新调用 `create_decoder`，每次都必须重新取适配器信息并重新路由。

use rc_decode::Decoder;
use rc_pipeline::PipelineConfig;
use rc_types::{Error, Resolution, Result};

const VENDOR_NVIDIA: u32 = 0x10DE;
const VENDOR_INTEL: u32 = 0x8086;
const VENDOR_AMD: u32 = 0x1002;

/// 解码后端种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecoderBackendKind {
    /// NVIDIA NVDEC（后续任务卡实装）。
    #[allow(dead_code)]
    Nvdec,
    /// Intel VPL（后续任务卡实装）。
    #[allow(dead_code)]
    Vpl,
    /// AMD AMF（后续任务卡实装）。
    #[allow(dead_code)]
    Amf,
    /// Media Foundation（硬件优先，软件兜底，由 MFT 枚举决定）。
    MfHardware,
}

impl DecoderBackendKind {
    fn name(self) -> &'static str {
        match self {
            Self::Nvdec => "nvdec",
            Self::Vpl => "vpl",
            Self::Amf => "amf",
            Self::MfHardware => "mediafoundation",
        }
    }
}

/// 用户解码后端偏好。
// TODO(D5): Native / Mf 由设置项接线后才会在非测试构建里被构造。
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DecoderPreference {
    /// 自动：原厂在前，MF 兜底。
    #[default]
    Auto,
    /// 优先原厂，MF 兜底。
    Native,
    /// 只用 MF。
    Mf,
}

/// 纯路由函数：给出按优先级排序的候选后端，`MfHardware` 恒在最后且仅出现一次。
pub(crate) fn route_candidates(
    vendor_id: u32,
    _codec: rc_encode::Codec,
    pref: DecoderPreference,
) -> Vec<DecoderBackendKind> {
    let mut out = Vec::with_capacity(2);
    if pref != DecoderPreference::Mf {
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

/// 该后端当前是否已实装。原厂后端尚未实现，一律 false。
fn implemented(kind: DecoderBackendKind) -> bool {
    matches!(kind, DecoderBackendKind::MfHardware)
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
                tracing::debug!(backend = k.name(), "解码后端尚未实装，跳过");
            }
            ok
        })
        .collect()
}

fn create_mf(cfg: &PipelineConfig) -> Result<Box<dyn Decoder>> {
    // H.264 / HEVC / AV1 都按本机实际有的解码 MFT 来（硬件在前、软件兜底）；声明尺寸
    // 取协商出来的画面尺寸——商店的解码扩展认死理，不带尺寸配不起来
    let dec = rc_decode_mf::new_decoder(rc_decode_mf::MfDecoderConfig {
        codec: cfg.codec,
        frame_size: cfg.resolution.to_even(),
        max_resolution: Resolution::new(
            cfg.resolution.width.max(4096),
            cfg.resolution.height.max(4096),
        ),
        // 会话里的解码器按默认线程数跑；单线程只是能力探测时为了量得准
        single_thread: false,
    })?;
    Ok(Box::new(dec))
}

/// 经工厂创建解码器。每次调用都重新取适配器信息并路由，不缓存、不持锁。
///
/// TODO(D5): 偏好目前由调用方传入（`PlatformMediaProvider` 传 `Auto`），设置项接线后续做。
pub(crate) fn create_decoder_via_factory(
    cfg: &PipelineConfig,
    pref: DecoderPreference,
) -> Result<(Box<dyn Decoder>, &'static str)> {
    let vendor_id = rc_d3d11::SharedDevice::get()
        .map(|d| d.adapter_info().vendor_id)
        .unwrap_or(0);
    let routed = route_candidates(vendor_id, cfg.codec, pref);
    let candidates = select_available(&routed, implemented);

    let mut last_err: Option<Error> = None;
    for kind in candidates {
        let res = match kind {
            DecoderBackendKind::MfHardware => create_mf(cfg),
            // implemented() 为 false，不会走到；保持穷尽匹配。
            DecoderBackendKind::Nvdec | DecoderBackendKind::Vpl | DecoderBackendKind::Amf => {
                continue;
            }
        };
        match res {
            Ok(dec) => return Ok((dec, kind.name())),
            Err(e) => {
                tracing::warn!(backend = kind.name(), error = ?e, "解码器创建失败，尝试后续候选");
                last_err = Some(e);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Decoder("无可用解码后端".into())))
}

#[cfg(test)]
#[path = "decoder_factory_tests.rs"]
mod tests;
