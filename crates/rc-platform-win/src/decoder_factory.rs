//! 解码器工厂：按渲染适配器 VendorId 与用户偏好路由解码后端（方案 §3.1）。
//!
//! 已实装：NVIDIA NVDEC（`rc-decode-nvdec`）、Intel oneVPL（`rc-decode-vpl`）、
//! AMD AMF（`rc-decode-amf`）与 Media Foundation（兜底）。
//!
//! **默认策略**：`DecoderPreference::Auto` 与 `DecoderPreference::Native` 语义等价，统一优先使用
//! 同卡原厂硬解（NVIDIA → NVDEC，Intel → oneVPL，AMD → AMF），在原厂不可用、创建失败或
//! 运行期首帧/中途硬件错误时自动单向回退至 Media Foundation。
//! 环境变量 `RC_DECODER=auto|native|mf`（见 [`preference_from_env`]）保留 `mf` 用于故障排查与 A/B 对照。
//!
//! **能力探测一致性**：`media_caps::probe_decode` 与本工厂路由 100% 镜像对齐，原厂命中时跳过 MF 探测，
//! 原厂未命中时再由 MF+DXVA 承接。
//!
//! 约束：工厂可重入，**无 static / 会话级缓存、不持锁**。core 会在会话中途
//! （`codec_swap`）重新调用 `create_decoder`，每次都必须重新取适配器信息并重新路由。

use std::sync::Arc;
use std::time::Duration;

use rc_d3d11::SharedDevice;
use rc_decode::{DecodeOutput, DecodeSubmitStatus, Decoder};
use rc_pipeline::{CodecAccelerationEvidence, CodecAttemptPolicy, CreatedDecoder, PipelineConfig};
use rc_types::{Error, FrameKind, Resolution, Result, Timestamp};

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
    /// AMD AMF（与 NVDEC / oneVPL 对称，同卡原厂硬解优先、MF 兜底）。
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
    /// 自动（默认）：三厂原厂硬解优先（NVDEC / oneVPL / AMF），MF 兜底。
    #[default]
    Auto,
    /// 显式原厂优先，MF 兜底（与 `Auto` 路由语义一致，均纳入正式缓存）。
    Native,
    /// 只用 MF（诊断与 A/B 回退用，缓存键隔离）。
    Mf,
}

impl DecoderPreference {
    /// 是否采用正式默认原厂优先策略（`Auto` 与 `Native` 语义等价）。
    pub(crate) fn is_native_first(self) -> bool {
        matches!(self, Self::Auto | Self::Native)
    }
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

/// 纯路由函数：按适配器厂商与偏好给出候选后端顺序（`Auto` 与 `Native` 均原厂优先，`MfHardware` 恒在末尾）。
pub(crate) fn route_candidates(
    vendor_id: u32,
    _codec: rc_encode::Codec,
    pref: DecoderPreference,
) -> Vec<DecoderBackendKind> {
    let mut out = Vec::with_capacity(2);
    if pref.is_native_first() {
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

/// 将声明尺寸规范化为偶数且满足硬件解码器最小初始化尺寸（避免 `0x0` / `1x1` 最小化窗口导致 AMF/MF 初始化失败）。
///
/// 全部 4 个解码器均在首帧码流到达后按实际 SPS/VPS 尺寸自适应重设输出，故极小/零尺寸仅安全回落至 1280×720 初始声明值。
pub(crate) fn initial_frame_size(res: Resolution) -> Resolution {
    let even = res.to_even();
    if even.width >= 64 && even.height >= 64 {
        even
    } else {
        Resolution::new(1280, 720)
    }
}

fn create_nvdec(cfg: &PipelineConfig, shared: Arc<SharedDevice>) -> Result<Box<dyn Decoder>> {
    // probe 判定 unsupported（codec 不支持 / LUID 不匹配 / 声明尺寸超限）也经 `Error` 返回，
    // 由调用方降级到 MF。
    let frame_size = initial_frame_size(cfg.resolution);
    let dec = rc_decode_nvdec::NvdecDecoder::new_on(
        rc_decode_nvdec::NvdecConfig {
            codec: cfg.codec,
            frame_size,
            max_resolution: Resolution::new(
                frame_size.width.max(4096),
                frame_size.height.max(4096),
            ),
        },
        shared,
    )?;
    Ok(Box::new(dec))
}

fn create_vpl(cfg: &PipelineConfig, shared: Arc<SharedDevice>) -> Result<Box<dyn Decoder>> {
    // probe 判定 unsupported（codec 不支持 / LUID 不匹配 / 声明尺寸超限）也经 `Error` 返回，
    // 由调用方降级到 MF。
    let frame_size = initial_frame_size(cfg.resolution);
    let dec = rc_decode_vpl::VplDecoder::new_on(
        rc_decode_vpl::VplDecoderConfig {
            codec: cfg.codec,
            frame_size,
            max_resolution: Resolution::new(
                frame_size.width.max(4096),
                frame_size.height.max(4096),
            ),
        },
        shared,
    )?;
    Ok(Box::new(dec))
}

fn create_amf(cfg: &PipelineConfig, shared: Arc<SharedDevice>) -> Result<Box<dyn Decoder>> {
    // probe 判定 unsupported（非 AMD 适配器 / codec 不支持 / 声明尺寸超限）也经 `Error` 返回，
    // 由调用方 warn 并降级到 MF。
    let frame_size = initial_frame_size(cfg.resolution);
    let dec = rc_decode_amf::AmfDecoder::new_on(
        rc_decode_amf::AmfDecoderConfig {
            codec: cfg.codec,
            frame_size,
            max_resolution: Resolution::new(
                frame_size.width.max(4096),
                frame_size.height.max(4096),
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
/// - 默认 `Auto` 与 `Native` 且 `allow_native == true`：三厂原厂硬解优先（NVDEC / oneVPL / AMF），MF 末尾兜底；
/// - `RC_DECODER=mf` 或 `allow_native == false`：严格只选 MF。
pub(crate) fn route_candidates_for_attempt(
    vendor_id: u32,
    codec: rc_encode::Codec,
    pref: DecoderPreference,
    allow_native: bool,
) -> Vec<DecoderBackendKind> {
    if !allow_native || !pref.is_native_first() {
        return vec![DecoderBackendKind::MfHardware];
    }
    route_candidates(vendor_id, codec, pref)
}

/// 原厂解码器运行期错误是否属于应触发 MF 兜底的硬错误（排除超时等瞬态信号）。
fn should_fallback_on_error(err: &Error) -> bool {
    matches!(err, Error::Decoder(_) | Error::InvalidConfig(_))
}

/// 将 `MfDecoder` 运行期返回的 `Error::InvalidConfig` 归一化为 `Error::Decoder`，
/// 确保 `codec_choice_v1` 命中 `recoverable_decode_errors` 平滑降级编解码格式而非触发致命断连。
fn normalize_mf_runtime_error(err: Error) -> Error {
    match err {
        Error::InvalidConfig(msg) => Error::Decoder(msg),
        other => other,
    }
}

type MfFallbackFactory = Box<dyn FnOnce() -> Result<Box<dyn Decoder>> + Send>;

/// 运行期原厂硬解 → Media Foundation 单向兜底包装器（零锁、零 `unsafe`、防抖动）。
///
/// NVDEC（`cuvidCreateDecoder`）与 oneVPL（`DecodeHeader/Init`）会将实际硬件解码会话初始化延迟到首帧
/// `decode()`，AMF 在异常表面布局等路径也可能于运行期返回 `Error::Decoder`。本包装器在原厂解码器
/// 发生硬错误时**先释放原厂实例（回收硬件会话并推进 `decoder_epoch`）**再于同设备构建 MF 兜底：
/// - `decode()` 失败：IDR 当场交由 MF 重放（若重放报错则先 `flush()` 复位 `waiting_keyframe` 并归一化为 `Error::Decoder`）；
///   P 帧返回 `Ok(DecodeOutput::NeedKeyframe)` 且 `needs_keyframe() == true`；
/// - `flush()` 失败：**惰性释放**失效原厂实例但不立即构造 MF（避免关停 / `codec_swap` 期间抢占全局 `mf::lock_transform_setup()`），
///   待后续真正收到 IDR 时再按需构建 MF；
/// - 切至 MF 后永久清空 `mf_fallback`（单向不可逆），普通丢包返回 `Ok(NeedKeyframe/Nothing)` 绝不误切。
pub(crate) struct NativeWithMfFallbackDecoder {
    inner: Option<Box<dyn Decoder>>,
    backend_name: &'static str,
    mf_fallback: Option<MfFallbackFactory>,
    switched_to_mf: bool,
    /// 在途流水线原厂实例发生 `submit_decode` 回退后置位，待上层经 `recv_decoded()`/`flush()`
    /// 完成旧在途 token 收割前暂停向新 MF 投喂，防止同轮排队 IDR 先恢复随后被收割逻辑误置 `waiting_keyframe`。
    pending_orphan_drain: bool,
}

impl NativeWithMfFallbackDecoder {
    pub(crate) fn new(
        native: Box<dyn Decoder>,
        backend_name: &'static str,
        mf_fallback: impl FnOnce() -> Result<Box<dyn Decoder>> + Send + 'static,
    ) -> Self {
        Self {
            inner: Some(native),
            backend_name,
            mf_fallback: Some(Box::new(mf_fallback)),
            switched_to_mf: false,
            pending_orphan_drain: false,
        }
    }

    fn switch_to_mf(&mut self, trigger: &str, err: &Error) -> Result<&mut Box<dyn Decoder>> {
        let Some(make_mf) = self.mf_fallback.take() else {
            return Err(Error::Decoder(format!(
                "{} {} 失败且无可用 MF 兜底：{err}",
                self.backend_name, trigger
            )));
        };
        tracing::warn!(
            backend = self.backend_name,
            trigger,
            error = ?err,
            "原厂解码器运行期失败，释放原厂实例并单向切换至 Media Foundation 兜底"
        );
        // 先释放失效原厂实例（回收硬件会话、纹理环并推进 decoder_epoch），避免与 MF 争用显存/会话配额。
        drop(self.inner.take());
        match make_mf() {
            Ok(mf) => {
                tracing::info!(
                    previous_backend = self.backend_name,
                    trigger,
                    "已无缝切换至 Media Foundation 兜底解码"
                );
                self.backend_name = DecoderBackendKind::MfHardware.name();
                self.switched_to_mf = true;
                Ok(self.inner.insert(mf))
            }
            Err(mf_err) => {
                tracing::warn!(
                    previous_backend = self.backend_name,
                    trigger,
                    native_error = ?err,
                    mf_error = ?mf_err,
                    "Media Foundation 运行期兜底创建失败，错误交由上层处理"
                );
                Err(Error::Decoder(format!(
                    "{} 运行期失败（{err}），MF 兜底同样失败（{mf_err}）",
                    self.backend_name
                )))
            }
        }
    }
}

impl Decoder for NativeWithMfFallbackDecoder {
    fn decode(
        &mut self,
        data: &[u8],
        kind: FrameKind,
        deadline_ts: Timestamp,
    ) -> Result<DecodeOutput> {
        if self.pending_orphan_drain {
            return Ok(DecodeOutput::NeedKeyframe);
        }
        let err = match self.inner.as_mut() {
            Some(dec) => match dec.decode(data, kind, deadline_ts) {
                Ok(out) => return Ok(out),
                Err(e) => e,
            },
            None => {
                // `flush()` 惰性释放了失效原厂实例：仅在收到 IDR 时才按需构造 MF，P 帧直接请求关键帧（零构造开销）。
                if self.mf_fallback.is_some() {
                    if kind != FrameKind::Idr {
                        return Ok(DecodeOutput::NeedKeyframe);
                    }
                    let trigger_err = Error::Decoder("原厂解码器已在 flush 阶段失效".into());
                    let mf = self.switch_to_mf("decode_after_flush", &trigger_err)?;
                    return match mf.decode(data, kind, deadline_ts) {
                        Ok(out) => {
                            // 同步原厂切至异步流水线 MF 时，若 `mf.decode()` 返回 `Nothing` 且滞留了占位 token 0，
                            // 必须立即 `flush()` 清零并请求关键帧，避免切入 `submit_decode` 后出现幽灵 token 失步。
                            if mf.supports_pipelined_decode() && mf.in_flight_count() > 0 {
                                mf.flush().map_err(normalize_mf_runtime_error)?;
                                return Ok(DecodeOutput::NeedKeyframe);
                            }
                            Ok(out)
                        }
                        Err(e) => {
                            let _ = mf.flush();
                            Err(normalize_mf_runtime_error(e))
                        }
                    };
                }
                return Err(Error::Decoder("解码器已失效且运行期 MF 兜底不可用".into()));
            }
        };
        if !should_fallback_on_error(&err) || self.mf_fallback.is_none() {
            return Err(if self.switched_to_mf {
                normalize_mf_runtime_error(err)
            } else {
                err
            });
        }
        let mf = self.switch_to_mf("decode", &err)?;
        if kind == FrameKind::Idr {
            match mf.decode(data, kind, deadline_ts) {
                Ok(out) => {
                    if mf.supports_pipelined_decode() && mf.in_flight_count() > 0 {
                        mf.flush().map_err(normalize_mf_runtime_error)?;
                        return Ok(DecodeOutput::NeedKeyframe);
                    }
                    Ok(out)
                }
                Err(e) => {
                    // `MfDecoder::feed` 在 ProcessInput 前会先清 `waiting_keyframe`，报错时显式 flush 复位。
                    let _ = mf.flush();
                    Err(normalize_mf_runtime_error(e))
                }
            }
        } else {
            // 新建 MF 解码器初始处于 `waiting_keyframe == true`，满足 `NeedKeyframe` 双置位契约。
            Ok(DecodeOutput::NeedKeyframe)
        }
    }

    fn needs_keyframe(&self) -> bool {
        self.pending_orphan_drain || self.inner.as_ref().is_none_or(|dec| dec.needs_keyframe())
    }

    fn flush(&mut self) -> Result<()> {
        self.pending_orphan_drain = false;
        let err = match self.inner.as_mut() {
            Some(dec) => match dec.flush() {
                Ok(()) => return Ok(()),
                Err(e) => e,
            },
            None => return Ok(()),
        };
        if !should_fallback_on_error(&err) || self.mf_fallback.is_none() {
            return Err(if self.switched_to_mf {
                normalize_mf_runtime_error(err)
            } else {
                err
            });
        }
        // 惰性回退：立即释放失效原厂实例（回收会话并推进 decoder_epoch），但不在此处构造 MF，
        // 避免 shutdown / codec_swap 路径无谓抢占全局 `mf::lock_transform_setup()`。
        tracing::warn!(
            backend = self.backend_name,
            error = ?err,
            "原厂解码器 flush 失败，已释放原厂实例并延后至下一 IDR 按需切换至 MF 兜底"
        );
        drop(self.inner.take());
        Ok(())
    }

    fn supports_pipelined_decode(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|dec| dec.supports_pipelined_decode())
    }

    fn submit_decode(
        &mut self,
        token: u64,
        data: &[u8],
        kind: FrameKind,
        deadline_ts: Timestamp,
    ) -> Result<DecodeSubmitStatus> {
        if self.pending_orphan_drain {
            return Ok(DecodeSubmitStatus::NeedKeyframe);
        }
        let (had_in_flight, err) = match self.inner.as_mut() {
            Some(dec) => {
                let in_flight_before = dec.in_flight_count();
                match dec.submit_decode(token, data, kind, deadline_ts) {
                    Ok(status) => return Ok(status),
                    Err(e) => (in_flight_before > 0, e),
                }
            }
            None => {
                if self.mf_fallback.is_some() {
                    if kind != FrameKind::Idr {
                        return Ok(DecodeSubmitStatus::NeedKeyframe);
                    }
                    let trigger_err = Error::Decoder("原厂解码器已在 flush 阶段失效".into());
                    let mf = self.switch_to_mf("submit_decode_after_flush", &trigger_err)?;
                    if !mf.supports_pipelined_decode() {
                        // 同步 MF MFT 不走异步在途队列：请求关键帧，下一帧由调用方按
                        // `supports_pipelined_decode() == false` 自动切回同步 `decode()`。
                        return Ok(DecodeSubmitStatus::NeedKeyframe);
                    }
                    return match mf.submit_decode(token, data, kind, deadline_ts) {
                        Ok(status) => Ok(status),
                        Err(e) => {
                            let _ = mf.flush();
                            Err(normalize_mf_runtime_error(e))
                        }
                    };
                }
                return Err(Error::Decoder("解码器已失效且运行期 MF 兜底不可用".into()));
            }
        };
        if !should_fallback_on_error(&err) || self.mf_fallback.is_none() {
            return Err(if self.switched_to_mf {
                normalize_mf_runtime_error(err)
            } else {
                err
            });
        }
        let mf = self.switch_to_mf("submit_decode", &err)?;
        if had_in_flight {
            // 阻止同轮后续排队 IDR 抢在 `recv_decoded()` 收割旧在途 token 之前投入新 MF，
            // 避免旧 token 收割时反手把已恢复的 `waiting_keyframe` 重新置位引发 IDR 风暴。
            self.pending_orphan_drain = true;
            return Ok(DecodeSubmitStatus::NeedKeyframe);
        }
        // 本帧非 IDR 或新 MF 为同步 MFT：请求关键帧，下一帧自动切回同步或重新送 IDR。
        if kind != FrameKind::Idr || !mf.supports_pipelined_decode() {
            return Ok(DecodeSubmitStatus::NeedKeyframe);
        }
        match mf.submit_decode(token, data, kind, deadline_ts) {
            Ok(status) => Ok(status),
            Err(e) => {
                let _ = mf.flush();
                Err(normalize_mf_runtime_error(e))
            }
        }
    }

    fn recv_decoded(&mut self, timeout: Duration) -> Result<Option<(u64, Result<DecodeOutput>)>> {
        if self.pending_orphan_drain {
            self.pending_orphan_drain = false;
            return Ok(None);
        }
        let Some(dec) = self.inner.as_mut() else {
            return Ok(None);
        };
        match dec.recv_decoded(timeout) {
            Ok(None) => Ok(None),
            Ok(Some((token, Ok(out)))) => Ok(Some((token, Ok(out)))),
            Ok(Some((token, Err(err)))) => {
                if should_fallback_on_error(&err) && self.mf_fallback.is_some() {
                    self.switch_to_mf("recv_decoded_frame", &err)?;
                    return Ok(Some((token, Ok(DecodeOutput::NeedKeyframe))));
                }
                Ok(Some((
                    token,
                    Err(if self.switched_to_mf {
                        normalize_mf_runtime_error(err)
                    } else {
                        err
                    }),
                )))
            }
            Err(err) => {
                if should_fallback_on_error(&err) && self.mf_fallback.is_some() {
                    self.switch_to_mf("recv_decoded", &err)?;
                    // 切至新 MF 后 `in_flight_count() == 0`，返回 `Ok(None)` 触发上层
                    // 排空收割旧在途项并请求关键帧，避免误触发整编解码降级。
                    return Ok(None);
                }
                Err(if self.switched_to_mf {
                    normalize_mf_runtime_error(err)
                } else {
                    err
                })
            }
        }
    }

    fn in_flight_count(&self) -> usize {
        self.inner.as_ref().map_or(0, |dec| dec.in_flight_count())
    }
}

fn mf_decoder_acceleration_evidence(
    codec: rc_encode::Codec,
    info: &rc_decode_mf::DecoderInfo,
    device: &SharedDevice,
) -> CodecAccelerationEvidence {
    // 0) WARP / 非硬件设备恒为 Software，绝不复用此前硬件设备的全局探测快照误判为 VerifiedHardware。
    if device.kind() != rc_d3d11::DeviceKind::Hardware {
        return CodecAccelerationEvidence::Software;
    }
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
    if info.d3d11_aware {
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
    let frame_size = initial_frame_size(cfg.resolution);
    let dec = rc_decode_mf::new_decoder_on(
        rc_decode_mf::MfDecoderConfig {
            codec: cfg.codec,
            frame_size,
            max_resolution: Resolution::new(
                frame_size.width.max(4096),
                frame_size.height.max(4096),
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

/// 在指定 `SharedDevice` 上按统一路由与尝试策略创建解码器（原厂硬解优先 + 运行期 MF 兜底，不缓存、不持锁）。
pub(crate) fn create_decoder_for_attempt_on_device(
    cfg: &PipelineConfig,
    shared: Arc<SharedDevice>,
    pref: DecoderPreference,
    policy: &CodecAttemptPolicy,
) -> Result<CreatedDecoder> {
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
    let allow_native = pref.is_native_first();
    let routed = route_candidates_for_attempt(vendor_id, cfg.codec, pref, allow_native);
    let candidates = select_available(&routed, implemented);
    let has_mf_fallback = candidates.contains(&DecoderBackendKind::MfHardware);

    let ((decoder, acceleration), label) = try_candidates(&candidates, |kind| {
        let (raw_dec, accel) = match kind {
            DecoderBackendKind::MfHardware => {
                create_mf_with_evidence(cfg, Arc::clone(&shared), policy.require_hardware)?
            }
            DecoderBackendKind::Nvdec => (
                create_nvdec(cfg, Arc::clone(&shared))?,
                CodecAccelerationEvidence::VerifiedHardware,
            ),
            DecoderBackendKind::Vpl => (
                create_vpl(cfg, Arc::clone(&shared))?,
                CodecAccelerationEvidence::VerifiedHardware,
            ),
            DecoderBackendKind::Amf => (
                create_amf(cfg, Arc::clone(&shared))?,
                CodecAccelerationEvidence::VerifiedHardware,
            ),
        };
        let decoder: Box<dyn Decoder> =
            if !matches!(kind, DecoderBackendKind::MfHardware) && has_mf_fallback {
                let fallback_cfg = cfg.clone();
                let fallback_shared = Arc::clone(&shared);
                let require_hw = policy.require_hardware;
                Box::new(NativeWithMfFallbackDecoder::new(
                    raw_dec,
                    kind.name(),
                    move || {
                        create_mf_with_evidence(&fallback_cfg, fallback_shared, require_hw)
                            .map(|(d, _)| d)
                    },
                ))
            } else {
                raw_dec
            };
        Ok((decoder, accel))
    })?;
    Ok(CreatedDecoder {
        decoder,
        label,
        acceleration,
    })
}

/// 经工厂按单会话尝试策略创建解码器并返回结构化硬件加速证据（不缓存、不持锁）。
pub(crate) fn create_decoder_for_attempt(
    cfg: &PipelineConfig,
    pref: DecoderPreference,
    policy: &CodecAttemptPolicy,
) -> Result<CreatedDecoder> {
    let shared = SharedDevice::for_decode().map_err(Error::InvalidConfig)?;
    create_decoder_for_attempt_on_device(cfg, shared, pref, policy)
}

/// 经工厂创建解码器。每次调用都重新取适配器信息并路由，不缓存、不持锁。
///
/// 偏好由调用方传入；`PlatformMediaProvider` 传 [`preference_from_env`]。
pub(crate) fn create_decoder_via_factory(
    cfg: &PipelineConfig,
    pref: DecoderPreference,
) -> Result<(Box<dyn Decoder>, &'static str)> {
    let created = create_decoder_for_attempt(cfg, pref, &CodecAttemptPolicy::auto(false))?;
    Ok((created.decoder, created.label))
}

/// 在指定 `SharedDevice` 上按统一解码路由（原厂优先 + 运行期 MF 兜底）创建解码器（供窗口模式等独立流复用）。
pub(crate) fn create_decoder_on_device(
    codec: rc_encode::Codec,
    frame_size: Resolution,
    shared: Arc<SharedDevice>,
    pref: DecoderPreference,
) -> Result<(Box<dyn Decoder>, &'static str)> {
    let cfg = PipelineConfig {
        codec,
        resolution: initial_frame_size(frame_size),
        prefer_hardware: true,
        ..PipelineConfig::default()
    };
    let created =
        create_decoder_for_attempt_on_device(&cfg, shared, pref, &CodecAttemptPolicy::auto(false))?;
    Ok((created.decoder, created.label))
}

#[cfg(test)]
#[path = "decoder_factory_tests.rs"]
mod tests;
