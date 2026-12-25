//! RabbitControl Windows 平台能力总成。
//!
//! 统一将 Windows 原生后端（DXGI/WGC 采集、Media Foundation 编解码、
//! D3D11 渲染、SendInput 输入、WASAPI 音频、Win32 剪贴板与显示器控制）
//! 注册至 rabbitcontrol-core 的抽象提供者槽位。
//!
//! 主程序 / 被控代理 / CLI 入口最早阶段调用 [`register_all`] 即可。
//! 编解码能力（H.264 / HEVC / AV1 各有哪些档）由 [`media_caps`] 真建真试探出来再上报。
//! 各后端共享 [`rc_d3d11::SharedDevice`] 设备与 [`rc_win32core`] 的
//! COM/消息/时钟设施，由本 crate 保证初始化顺序。

#![deny(missing_docs)]
#![deny(unsafe_code)]

mod codec_evidence;
mod decoder_factory;
mod desktop_unlock;
pub mod media_caps;
mod net_iface_win;
mod power_hooks;
mod probe_runner;
mod virtual_display_injector;
mod window_mode;

use std::any::Any;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rc_capture::CaptureBackend;
use rc_client_core::platform::{
    ClientPlatformHooks, DesktopUnlockOutcome, DeviceHardwareInfo, DisplayModeSessionGuard,
    HardwareRendererOutput, HostCursorSnapshot, PlatformDisplayInfo, PlatformDisplayMode,
    PreallocatedRenderSurface, VirtualDisplayCapability,
};
use rc_decode::Decoder;
use rc_encode::{Encoder, EncoderConfig};
use rc_encode_amf::{AmfEncoder, AmfErr};
use rc_encode_nvenc::{NvencEncoder, NvencErr};
use rc_encode_vpl::{VplEncoder, VplErr};
use rc_encode_win::{
    select_backend_order, BackendKind, EncoderBackendChoice, GuardedEncoder, SessionBudget,
    SessionPermit, SessionPriority,
};
use rc_input::InputInjector;
use rc_pipeline::{
    CodecAccelerationEvidence, CodecAttemptPolicy, CodecCapability, CodecEvidenceSnapshot,
    CreatedDecoder, CreatedEncoder, PipelineConfig, PlatformMediaProvider, RefinementCapability,
    WindowCaptureConfig,
};
use rc_render::Renderer;
use rc_types::{Error, Resolution, Result};
use virtual_display_injector::VirtualDisplayScaleInjector;

/// 进程级无锁编码后端覆盖槽（`0 = 未覆盖，回退读取 RC_ENCODER`；`1..=5` 对应各 `EncoderBackendChoice`）。
static ENCODER_BACKEND_OVERRIDE: AtomicU8 = AtomicU8::new(0);

/// 设置进程内编码后端覆盖（供诊断 CLI `--encoder` 参数使用，线程安全、免改环境变量）。
pub fn set_encoder_backend_override(choice: EncoderBackendChoice) {
    let code = match choice {
        EncoderBackendChoice::Auto => 1,
        EncoderBackendChoice::Nvenc => 2,
        EncoderBackendChoice::Vpl => 3,
        EncoderBackendChoice::Amf => 4,
        EncoderBackendChoice::Mf => 5,
    };
    ENCODER_BACKEND_OVERRIDE.store(code, Ordering::Release);
}

pub use rc_d3d11::{AdapterSelector, GpuTargetChange, HardwareAdapterDesc};

/// 应用被控端编码显卡与控制端解码显卡偏好；若实际生效的目标硬件卡发生变化，
/// 立即清掉陈旧内存能力快照并尝试从多显卡磁盘仓 0ms 命中新组合缓存。
///
/// 返回 `(编码卡变更, 解码卡变更, 是否已 0ms 命中磁盘缓存)`。
pub fn apply_gpu_preferences(
    encode: Option<rc_d3d11::AdapterSelector>,
    decode: Option<rc_d3d11::AdapterSelector>,
) -> (rc_d3d11::GpuTargetChange, rc_d3d11::GpuTargetChange, bool) {
    let enc_change = rc_d3d11::set_encode_gpu_selector(encode);
    let dec_change = rc_d3d11::set_decode_gpu_selector(decode);
    let cache_hit = if enc_change.effective_gpu_changed() || dec_change.effective_gpu_changed() {
        media_caps::on_gpu_preference_changed()
    } else {
        media_caps::probed().is_some()
    };
    (enc_change, dec_change, cache_hit)
}

/// 读取当前生效的编码后端偏好（进程覆盖优先于 `RC_ENCODER` 环境变量）。
pub fn active_encoder_backend_choice() -> EncoderBackendChoice {
    match ENCODER_BACKEND_OVERRIDE.load(Ordering::Acquire) {
        1 => EncoderBackendChoice::Auto,
        2 => EncoderBackendChoice::Nvenc,
        3 => EncoderBackendChoice::Vpl,
        4 => EncoderBackendChoice::Amf,
        5 => EncoderBackendChoice::Mf,
        _ => EncoderBackendChoice::from_env(),
    }
}

/// 构造软件 Media Foundation 兜底编码器（仅限 `H.264`，窗口流硬编配额满或驱动限流时平滑降级；
/// 严禁把 HEVC/AV1 静默穿透至高 CPU 软件 MFT）。
fn create_sw_mf_guarded(
    enc_cfg: EncoderConfig,
    shared: Option<Arc<rc_d3d11::SharedDevice>>,
) -> Result<(Box<dyn Encoder>, &'static str)> {
    if enc_cfg.codec != rc_encode::Codec::H264 {
        return Err(Error::Encoder(format!(
            "软件 Media Foundation 编码兜底仅允许 H.264，拒绝 {:?} 软编穿透",
            enc_cfg.codec
        )));
    }
    let enc = rc_encode_mf::MfEncoder::with_tier_on_device(
        enc_cfg,
        rc_encode_mf::EncoderTier::Software,
        shared,
    )?;
    Ok((
        Box::new(GuardedEncoder::new(enc, None)),
        "mediafoundation-sw",
    ))
}

/// 按 GPU 厂商路由、并发硬编配额与跨端码流卫兵统一构造 Windows 编码器。
///
/// - `PrimaryDesktop`：主桌面流永久保底硬编（不受窗口流配额挤占）；
/// - `WindowMode`：遵守按目标卡 LUID 隔离的 `SessionBudget` 并发配额，超限或命中消费卡驱动会话上限时
///   平滑回落至软件 MF 编码，避免限流风暴或打断主桌面会话；
/// - 全部后端输出均经 [`GuardedEncoder`] 统一执行 M1–M7 跨端（macOS VT）码流卫兵校验。
pub fn create_encoder_for_config(
    enc_cfg: EncoderConfig,
    priority: SessionPriority,
) -> Result<(Box<dyn Encoder>, &'static str)> {
    create_encoder_for_config_on_device(
        rc_d3d11::SharedDevice::for_encode().ok(),
        enc_cfg,
        priority,
    )
}

/// 在指定 `SharedDevice` 上按统一厂商路由与单会话尝试策略创建编码器，并返回结构化硬件加速证据。
pub fn create_encoder_for_attempt_on_device(
    shared: Option<Arc<rc_d3d11::SharedDevice>>,
    enc_cfg: EncoderConfig,
    priority: SessionPriority,
    policy: &CodecAttemptPolicy,
) -> Result<CreatedEncoder> {
    enc_cfg.validate()?;

    let choice = active_encoder_backend_choice();
    let hw_shared = shared
        .as_ref()
        .filter(|d| d.kind() == rc_d3d11::DeviceKind::Hardware)
        .cloned();
    let vendor_id = hw_shared.as_ref().map_or(0, |d| d.adapter_info().vendor_id);
    let adapter_luid = hw_shared.as_ref().map_or(0, |d| d.adapter_info().luid);

    let budget = SessionBudget::for_luid(adapter_luid);
    let mut permit: Option<SessionPermit> = match priority {
        SessionPriority::PrimaryDesktop => budget.try_acquire(SessionPriority::PrimaryDesktop),
        SessionPriority::WindowMode => {
            if let Some(p) = budget.try_acquire(SessionPriority::WindowMode) {
                Some(p)
            } else if policy.require_hardware
                || (choice == EncoderBackendChoice::Auto && enc_cfg.codec != rc_encode::Codec::H264)
            {
                return Err(Error::Encoder(format!(
                    "窗口流并发硬件编码配额已满（{}/{}），拒绝 {:?} 软编或抢占主桌面硬编配额",
                    budget.active_count(),
                    budget.effective_limit(),
                    enc_cfg.codec
                )));
            } else if choice == EncoderBackendChoice::Auto {
                tracing::info!(
                    active = budget.active_count(),
                    limit = budget.effective_limit(),
                    "窗口流并发硬件编码配额已满，平滑回落软件 MF 编码"
                );
                let (encoder, label) = create_sw_mf_guarded(enc_cfg, shared.clone())?;
                return Ok(CreatedEncoder {
                    encoder,
                    label,
                    acceleration: CodecAccelerationEvidence::Software,
                });
            } else {
                budget.try_acquire(SessionPriority::PrimaryDesktop)
            }
        }
    };

    let candidates = select_backend_order(vendor_id, choice);
    let mut last_err: Option<Error> = None;

    for backend in candidates {
        match backend {
            BackendKind::Nvenc => {
                let Some(dev) = hw_shared.as_ref() else {
                    last_err = Some(Error::Encoder("无硬件 D3D11 设备，无法启用 NVENC".into()));
                    continue;
                };
                if permit.is_none() && priority == SessionPriority::PrimaryDesktop {
                    permit = budget.try_acquire(SessionPriority::PrimaryDesktop);
                }
                match NvencEncoder::try_new_with_device(Arc::clone(dev), enc_cfg) {
                    Ok(enc) => {
                        let guarded = GuardedEncoder::new(enc, permit.take());
                        return Ok(CreatedEncoder {
                            encoder: Box::new(guarded),
                            label: backend.as_str(),
                            acceleration: CodecAccelerationEvidence::VerifiedHardware,
                        });
                    }
                    Err(NvencErr::SessionLimit(msg)) => {
                        tracing::warn!(
                            priority = ?priority,
                            "NVENC 命中驱动并发会话上限，收紧配额：{msg}"
                        );
                        if let Some(p) = permit.take() {
                            p.reject_for_driver_limit();
                        } else {
                            budget.note_driver_session_limit();
                        }
                        if priority == SessionPriority::WindowMode
                            && choice == EncoderBackendChoice::Auto
                            && !policy.require_hardware
                            && enc_cfg.codec == rc_encode::Codec::H264
                        {
                            let (encoder, label) = create_sw_mf_guarded(enc_cfg, shared.clone())?;
                            return Ok(CreatedEncoder {
                                encoder,
                                label,
                                acceleration: CodecAccelerationEvidence::Software,
                            });
                        }
                        last_err = Some(Error::Encoder(msg));
                        if priority == SessionPriority::WindowMode {
                            break;
                        }
                    }
                    Err(err) => {
                        tracing::warn!("NVENC 编码器初始化失败，尝试后续候选：{err:?}");
                        last_err = Some(err.into_rc_error());
                    }
                }
            }
            BackendKind::Vpl => {
                let Some(dev) = hw_shared.as_ref() else {
                    last_err = Some(Error::Encoder(
                        "无硬件 D3D11 设备，无法启用 Intel oneVPL".into(),
                    ));
                    continue;
                };
                if permit.is_none() && priority == SessionPriority::PrimaryDesktop {
                    permit = budget.try_acquire(SessionPriority::PrimaryDesktop);
                }
                match VplEncoder::new(Arc::clone(dev), enc_cfg) {
                    Ok(enc) => {
                        let guarded = GuardedEncoder::new(enc, permit.take());
                        return Ok(CreatedEncoder {
                            encoder: Box::new(guarded),
                            label: backend.as_str(),
                            acceleration: CodecAccelerationEvidence::VerifiedHardware,
                        });
                    }
                    Err(VplErr::SessionLimit(msg)) => {
                        tracing::warn!(
                            priority = ?priority,
                            "Intel oneVPL 命中并发/显存上限，收紧配额：{msg}"
                        );
                        if let Some(p) = permit.take() {
                            p.reject_for_driver_limit();
                        } else {
                            budget.note_driver_session_limit();
                        }
                        if priority == SessionPriority::WindowMode
                            && choice == EncoderBackendChoice::Auto
                            && !policy.require_hardware
                            && enc_cfg.codec == rc_encode::Codec::H264
                        {
                            let (encoder, label) = create_sw_mf_guarded(enc_cfg, shared.clone())?;
                            return Ok(CreatedEncoder {
                                encoder,
                                label,
                                acceleration: CodecAccelerationEvidence::Software,
                            });
                        }
                        last_err = Some(Error::Encoder(msg));
                        if priority == SessionPriority::WindowMode {
                            break;
                        }
                    }
                    Err(err) => {
                        tracing::warn!("Intel oneVPL 编码器初始化失败，尝试后续候选：{err:?}");
                        last_err = Some(err.into_rc_error());
                    }
                }
            }
            BackendKind::Amf => {
                let Some(dev) = hw_shared.as_ref() else {
                    last_err = Some(Error::Encoder("无硬件 D3D11 设备，无法启用 AMD AMF".into()));
                    continue;
                };
                if permit.is_none() && priority == SessionPriority::PrimaryDesktop {
                    permit = budget.try_acquire(SessionPriority::PrimaryDesktop);
                }
                match AmfEncoder::new(Arc::clone(dev), enc_cfg) {
                    Ok(enc) => {
                        let guarded = GuardedEncoder::new(enc, permit.take());
                        return Ok(CreatedEncoder {
                            encoder: Box::new(guarded),
                            label: backend.as_str(),
                            acceleration: CodecAccelerationEvidence::VerifiedHardware,
                        });
                    }
                    Err(AmfErr::SessionLimit(msg)) => {
                        tracing::warn!(
                            priority = ?priority,
                            "AMD AMF 命中并发/显存上限，收紧配额：{msg}"
                        );
                        if let Some(p) = permit.take() {
                            p.reject_for_driver_limit();
                        } else {
                            budget.note_driver_session_limit();
                        }
                        if priority == SessionPriority::WindowMode
                            && choice == EncoderBackendChoice::Auto
                            && !policy.require_hardware
                            && enc_cfg.codec == rc_encode::Codec::H264
                        {
                            let (encoder, label) = create_sw_mf_guarded(enc_cfg, shared.clone())?;
                            return Ok(CreatedEncoder {
                                encoder,
                                label,
                                acceleration: CodecAccelerationEvidence::Software,
                            });
                        }
                        last_err = Some(Error::Encoder(msg));
                        if priority == SessionPriority::WindowMode {
                            break;
                        }
                    }
                    Err(err) => {
                        tracing::warn!("AMD AMF 编码器初始化失败，尝试后续候选：{err:?}");
                        last_err = Some(err.into_rc_error());
                    }
                }
            }
            BackendKind::MediaFoundation => {
                let tier = if policy.require_hardware || enc_cfg.codec != rc_encode::Codec::H264 {
                    rc_encode_mf::EncoderTier::Hardware
                } else {
                    rc_encode_mf::EncoderTier::Auto
                };
                match rc_encode_mf::MfEncoder::with_tier_on_device(enc_cfg, tier, shared.clone()) {
                    Ok(enc) => {
                        let is_hw = enc.info().hardware;
                        if policy.require_hardware && !is_hw {
                            last_err = Some(Error::Encoder(format!(
                                "Media Foundation {:?} 未返回硬件编码 MFT",
                                enc_cfg.codec
                            )));
                            continue;
                        }
                        let held = if is_hw {
                            permit.take().or_else(|| {
                                (priority == SessionPriority::PrimaryDesktop)
                                    .then(|| budget.try_acquire(SessionPriority::PrimaryDesktop))
                                    .flatten()
                            })
                        } else {
                            drop(permit.take());
                            None
                        };
                        let (label, acceleration) = if is_hw {
                            (
                                backend.as_str(),
                                CodecAccelerationEvidence::VerifiedHardware,
                            )
                        } else {
                            ("mediafoundation-sw", CodecAccelerationEvidence::Software)
                        };
                        let guarded = GuardedEncoder::new(enc, held);
                        return Ok(CreatedEncoder {
                            encoder: Box::new(guarded),
                            label,
                            acceleration,
                        });
                    }
                    Err(err) => {
                        tracing::warn!("Media Foundation 编码器初始化失败：{err}");
                        last_err = Some(err);
                    }
                }
            }
        }
    }

    drop(permit);
    if priority == SessionPriority::WindowMode
        && choice == EncoderBackendChoice::Auto
        && !policy.require_hardware
        && enc_cfg.codec == rc_encode::Codec::H264
    {
        if let Ok((encoder, label)) = create_sw_mf_guarded(enc_cfg, shared) {
            return Ok(CreatedEncoder {
                encoder,
                label,
                acceleration: CodecAccelerationEvidence::Software,
            });
        }
    }

    Err(last_err.unwrap_or_else(|| Error::Encoder("无可用 Windows 视频编码器".into())))
}

/// 在指定 `SharedDevice` 上按统一厂商路由创建编码器（供 CLI 双显卡显式指定后端压测复用）。
pub fn create_encoder_for_config_on_device(
    shared: Option<Arc<rc_d3d11::SharedDevice>>,
    enc_cfg: EncoderConfig,
    priority: SessionPriority,
) -> Result<(Box<dyn Encoder>, &'static str)> {
    let created = create_encoder_for_attempt_on_device(
        shared,
        enc_cfg,
        priority,
        &CodecAttemptPolicy::auto(false),
    )?;
    Ok((created.encoder, created.label))
}

/// 在指定共享 D3D11 设备上按统一解码路由（三厂原厂硬解优先 + 运行期 MF 兜底）创建解码器，
/// 供单应用窗口模式等独立流复用，避免硬编码 Media Foundation 导致缺少商店扩展时黑屏。
pub fn create_decoder_on_device(
    codec: rc_encode::Codec,
    frame_size: Resolution,
    shared: Arc<rc_d3d11::SharedDevice>,
) -> Result<(Box<dyn Decoder>, &'static str)> {
    decoder_factory::create_decoder_on_device(
        codec,
        frame_size,
        shared,
        decoder_factory::preference_from_env(),
    )
}

struct WinMediaProvider;

impl PlatformMediaProvider for WinMediaProvider {
    fn host_clock_us(&self) -> Option<u64> {
        Some(rc_win32core::host_time_us())
    }

    fn promote_current_thread_qos(&self) {
        rc_win32core::promote_current_thread_qos();
    }

    fn create_capture(
        &self,
        cfg: &PipelineConfig,
    ) -> Result<(Box<dyn CaptureBackend>, &'static str)> {
        let dxgi = rc_capture_win::new_backend(rc_capture_win::DxgiConfig {
            // 目标显示器：core 的 `None` 是主显示器（被控端以 0 表示），`Some(id)` 是控制端
            // 切过去的副屏，ID 与 `list_displays` 报上去的是同一个
            display: cfg.display_id.unwrap_or(0),
            fps: cfg.fps,
            resolution: Some(cfg.resolution.to_even()),
            origin_us: cfg.clock_origin_us,
            // 控制端的鼠标模式：选「使用被控端鼠标」时指针画进画面
            shows_cursor: cfg.shows_cursor,
        })?;
        Ok((Box::new(dxgi), "dxgi"))
    }

    fn create_encoder(&self, cfg: &PipelineConfig) -> Result<(Box<dyn Encoder>, &'static str)> {
        create_encoder_for_config(
            rc_pipeline::default_encoder_config(cfg),
            SessionPriority::PrimaryDesktop,
        )
    }

    fn create_encoder_for_attempt(
        &self,
        cfg: &PipelineConfig,
        policy: &CodecAttemptPolicy,
    ) -> Result<CreatedEncoder> {
        create_encoder_for_attempt_on_device(
            rc_d3d11::SharedDevice::for_encode().ok(),
            rc_pipeline::default_encoder_config(cfg),
            SessionPriority::PrimaryDesktop,
            policy,
        )
    }

    fn create_decoder(&self, cfg: &PipelineConfig) -> Result<(Box<dyn Decoder>, &'static str)> {
        // 与 `create_decoder_for_attempt` 共用统一路由（Auto / Native 均为三厂原厂优先 + MF 运行期兜底）。
        decoder_factory::create_decoder_via_factory(cfg, decoder_factory::preference_from_env())
    }

    fn create_decoder_for_attempt(
        &self,
        cfg: &PipelineConfig,
        policy: &CodecAttemptPolicy,
    ) -> Result<CreatedDecoder> {
        decoder_factory::create_decoder_for_attempt(
            cfg,
            decoder_factory::preference_from_env(),
            policy,
        )
    }

    fn hardware_cache_fingerprint(&self) -> Option<(String, String)> {
        media_caps::hardware_cache_fingerprint()
    }

    fn prepare_forced_reprobe(&self) {
        media_caps::mark_forced_reprobe_pending();
        rc_encode_mf::clear_transient_mft_rejections();
    }

    fn codec_evidence_snapshot(&self) -> CodecEvidenceSnapshot {
        let probed = media_caps::probed();
        let (enc, dec) = match probed.as_deref() {
            Some(c) => (c.encode.as_slice(), c.decode.as_slice()),
            None => (&[][..], &[][..]),
        };
        codec_evidence::build_codec_evidence_snapshot(probed.as_deref(), enc, dec, 1)
    }

    fn codec_evidence_snapshot_with_caps(
        &self,
        encode_caps: &[CodecCapability],
        decode_caps: &[CodecCapability],
    ) -> CodecEvidenceSnapshot {
        let probed = media_caps::probed();
        codec_evidence::build_codec_evidence_snapshot(
            probed.as_deref(),
            encode_caps,
            decode_caps,
            1,
        )
    }

    /// 建连热路径会调：只读探测好的结果，探测没做完就当不支持（不在这里等探测）。
    fn supports_hevc(&self) -> bool {
        media_caps::supports_hevc()
    }

    fn supports_host_clock_wrap(&self) -> bool {
        true
    }

    fn supports_client_clock_wrap(&self) -> bool {
        true
    }

    /// 被控端热路径只读已探测的 HEVC 硬件编码能力（与本机解码能力解耦，O(1) 非阻塞）。
    fn supports_hevc_encode(&self) -> bool {
        media_caps::supports_hevc_encode()
    }

    /// 控制端热路径只读已探测的 HEVC 硬件解码能力（与本机编码能力解耦，O(1) 非阻塞）。
    fn supports_hevc_decode(&self) -> bool {
        media_caps::supports_hevc_decode()
    }

    /// 只有 core 的后台探测线程会调，在这里真建编码器 / 真编几帧是可以的。
    fn encode_capabilities(&self) -> Vec<CodecCapability> {
        media_caps::probed_or_probe().encode.clone()
    }

    fn decode_capabilities(&self) -> Vec<CodecCapability> {
        media_caps::probed_or_probe().decode.clone()
    }

    /// 静止画面无损文字锐化（core v0.2.17）：两头都实装了才报支持——
    /// 被控端抓静止快照（`rc_capture_win::dxgi::StillSnapshot`：直接取转换成 NV12 之前的桌面，
    /// 是 RGB 原图，所以 `true_rgb_capture` 如实为真），控制端的 D3D11 渲染器把补丁块叠上去。
    /// 报了支持，对端就会开始发补丁块：渲染器叠不了的话等于白占带宽。
    fn refinement_capability(&self) -> RefinementCapability {
        RefinementCapability {
            supported: true,
            true_rgb_capture: true,
            formats: vec!["qoi".into()],
        }
    }

    fn create_renderer(&self, cfg: &PipelineConfig) -> Result<(Box<dyn Renderer>, &'static str)> {
        let renderer = rc_render_win::D3d11Renderer::new(rc_render_win::D3d11RendererConfig {
            size: (cfg.resolution.width, cfg.resolution.height),
            vsync: false,
            session_start: None,
            cursor_compositing: true,
        })?;
        Ok((Box::new(renderer), "d3d11"))
    }

    fn create_window_capture(
        &self,
        window_id: u32,
        cfg: &WindowCaptureConfig,
    ) -> Result<Box<dyn CaptureBackend>> {
        let on_content_inset: Option<rc_capture_win::WindowContentInsetCallback> =
            cfg.on_content_inset.as_ref().map(|cb| {
                let cb = Arc::clone(cb);
                Arc::new(
                    move |wid: u32, rect: rc_capture_win::WindowContentInsetRect| {
                        cb(
                            wid,
                            rc_pipeline::RectF {
                                x: rect.x,
                                y: rect.y,
                                width: rect.width,
                                height: rect.height,
                            },
                        );
                    },
                ) as rc_capture_win::WindowContentInsetCallback
            });
        rc_capture_win::new_window_backend(rc_capture_win::WindowCaptureConfigWin {
            window_id,
            target_fps: cfg.target_fps,
            max_long_edge: cfg.max_long_edge,
            clock_origin_us: cfg.clock_origin_us,
            is_floating_popover: cfg.is_floating_popover,
            window_layer: cfg.window_layer,
            on_content_inset,
        })
    }

    fn create_window_encoder(
        &self,
        cfg: &PipelineConfig,
    ) -> Result<(Box<dyn Encoder>, &'static str)> {
        create_encoder_for_config(
            rc_pipeline::default_encoder_config(cfg),
            SessionPriority::WindowMode,
        )
    }

    fn create_window_encoder_for_attempt(
        &self,
        cfg: &PipelineConfig,
        policy: &CodecAttemptPolicy,
    ) -> Result<CreatedEncoder> {
        create_encoder_for_attempt_on_device(
            rc_d3d11::SharedDevice::for_encode().ok(),
            rc_pipeline::default_encoder_config(cfg),
            SessionPriority::WindowMode,
            policy,
        )
    }
}

struct WinDisplayModeGuardWrapper(rc_capture_win::DisplayModeGuard);

impl DisplayModeSessionGuard for WinDisplayModeGuardWrapper {
    fn original_resolution(&self) -> Resolution {
        self.0.original_resolution()
    }

    fn switch_to(
        &mut self,
        target_w: u32,
        target_h: u32,
    ) -> std::result::Result<Resolution, String> {
        self.0.switch_to(target_w, target_h)
    }

    fn restore(&mut self) {
        self.0.restore();
    }
}

struct WinClientPlatformHooks;

/// 会话级性能守卫：统一保持电源唤醒、关闭后台节流并锁定 1ms 系统定时器精度。
struct SessionPerfGuard {
    _power: Option<rc_win32core::PowerRequest>,
    _throttling: rc_win32core::PowerThrottlingGuard,
    _timer: rc_win32core::HighResTimerGuard,
}

impl ClientPlatformHooks for WinClientPlatformHooks {
    fn promote_current_thread_qos(&self) {
        rc_win32core::promote_current_thread_qos();
    }

    fn begin_latency_critical_activity(
        &self,
        reason: &str,
        interactive: bool,
    ) -> Option<Box<dyn Any + Send>> {
        let guard = SessionPerfGuard {
            _power: rc_win32core::PowerRequest::begin(reason, interactive).ok(),
            _throttling: rc_win32core::PowerThrottlingGuard::opt_out(),
            _timer: rc_win32core::HighResTimerGuard::new(1),
        };
        Some(Box::new(guard))
    }

    fn main_display_logical_resolution(&self) -> Option<Resolution> {
        rc_capture_win::main_display_logical_resolution()
    }

    fn main_display_backing_resolution(&self) -> Option<Resolution> {
        rc_capture_win::main_display_backing_resolution()
    }

    /// 面板的原生像素分辨率（EDID 首选模式）：DSR / VSR 超采样时帧缓冲大于面板像素，
    /// core 据此把自动 HiDPI 流软封顶到面板原生尺寸。虚拟屏 / 镜像屏 / 问不出首选模式时
    /// 返回 `None`，core 回退到 [`Self::main_display_backing_resolution`]。
    fn display_native_resolution(&self, display_id: Option<u32>) -> Option<Resolution> {
        rc_capture_win::display_native_resolution(display_id)
    }

    fn list_main_display_modes(&self) -> Vec<PlatformDisplayMode> {
        rc_capture_win::list_main_display_modes()
            .into_iter()
            .map(|m| PlatformDisplayMode {
                width: m.width,
                height: m.height,
                is_hidpi: m.is_hidpi,
            })
            .collect()
    }

    fn capture_display_mode_guard(&self) -> Option<Box<dyn DisplayModeSessionGuard>> {
        rc_capture_win::DisplayModeGuard::capture_current()
            .map(|g| Box::new(WinDisplayModeGuardWrapper(g)) as Box<dyn DisplayModeSessionGuard>)
    }

    fn capture_wallpaper_jpeg(&self, max_width: u32, max_height: u32) -> Option<Vec<u8>> {
        rc_capture_win::main_display_wallpaper_jpeg(max_width, max_height)
    }

    /// 接入桌面的显示器：被控端据此向控制端通告可切换的屏幕，切屏后 [`Self::create_capture`]
    /// 按同一个 ID 重建采集。
    ///
    /// - 物理显示器沿用物理像素尺寸（与既有逻辑 100% 保持一致）；
    /// - 本进程托管的虚拟显示器上报逻辑尺寸（对齐 macOS 语义，使 `core` 的 2× HiDPI 推流与缩放逻辑无需修改即可精确生效），
    ///   坐标映射时由 [`VirtualDisplayScaleInjector`] 实时还原至物理像素边界。
    fn list_displays(&self) -> Vec<PlatformDisplayInfo> {
        rc_capture_win::list_online_displays()
            .into_iter()
            .map(|display| PlatformDisplayInfo {
                id: display.id,
                name: display.name,
                width: if display.is_virtual {
                    display.logical_width
                } else {
                    display.width
                },
                height: if display.is_virtual {
                    display.logical_height
                } else {
                    display.height
                },
                origin_x: display.origin_x,
                origin_y: display.origin_y,
                is_main: display.is_main,
                is_virtual: display.is_virtual,
            })
            .collect()
    }

    fn virtual_display_capability(&self) -> VirtualDisplayCapability {
        if rc_win32core::is_prelogin_mode() || rc_win32core::screen_is_locked() {
            return VirtualDisplayCapability::Unavailable {
                detail: "锁屏或登录界面下不支持自动创建虚拟显示器".to_string(),
            };
        }
        let snap = rc_vdd_win::refresh_status_fast();
        match snap.state {
            rc_vdd_win::types::VddDriverState::Ready => VirtualDisplayCapability::Ready,
            rc_vdd_win::types::VddDriverState::NotInstalled => {
                VirtualDisplayCapability::DriverNotInstalled {
                    detail: snap
                        .detail
                        .unwrap_or_else(|| "未检测到 Parsec VDD 虚拟显示器驱动".to_string()),
                }
            }
            rc_vdd_win::types::VddDriverState::BusyByOtherApp => {
                VirtualDisplayCapability::Unavailable {
                    detail: snap
                        .detail
                        .unwrap_or_else(|| "虚拟显示器驱动正被其他进程占用".to_string()),
                }
            }
            rc_vdd_win::types::VddDriverState::PermissionDenied
            | rc_vdd_win::types::VddDriverState::Unavailable => {
                VirtualDisplayCapability::Unavailable {
                    detail: snap
                        .detail
                        .unwrap_or_else(|| "虚拟显示器驱动当前不可用或权限不足".to_string()),
                }
            }
        }
    }

    fn create_virtual_display(
        &self,
        width: u32,
        height: u32,
        hidpi: bool,
    ) -> std::result::Result<PlatformDisplayInfo, String> {
        if rc_win32core::is_prelogin_mode() || rc_win32core::screen_is_locked() {
            return Err("锁屏或登录界面下不支持创建虚拟显示器，请解锁后再试".to_string());
        }
        let rec = rc_vdd_win::create_virtual_display(width, height, hidpi)?;
        Ok(PlatformDisplayInfo {
            id: rec.display_id,
            name: rec.name,
            width: rec.logical_width,
            height: rec.logical_height,
            origin_x: rec.origin_x,
            origin_y: rec.origin_y,
            is_main: rec.is_main,
            is_virtual: true,
        })
    }

    fn destroy_virtual_display(&self, display_id: u32) -> bool {
        rc_vdd_win::destroy_virtual_display(display_id)
    }

    fn destroy_all_virtual_displays(&self) {
        rc_vdd_win::destroy_all_virtual_displays();
    }

    fn lock_screen_now(&self) -> bool {
        rc_capture_win::lock_screen_now()
    }

    fn current_system_username(&self) -> Option<String> {
        if rc_win32core::is_prelogin_mode() {
            return None;
        }
        rc_win32core::auth_win::current_system_username()
    }

    fn verify_system_password(
        &self,
        username: Option<&str>,
        password: &str,
    ) -> std::result::Result<bool, String> {
        if rc_win32core::is_prelogin_mode() {
            return Ok(false);
        }
        rc_win32core::auth_win::verify_system_password(username, password)
    }

    fn set_privacy_curtain(
        &self,
        mode: &str,
        preset: &str,
        custom_image_bytes: Option<&[u8]>,
    ) -> std::result::Result<(), String> {
        rc_win32core::privacy_curtain::set_privacy_curtain(mode, preset, custom_image_bytes)
    }

    fn clear_privacy_curtain(&self) {
        rc_win32core::privacy_curtain::clear_privacy_curtain();
    }

    fn set_host_system_muted(&self, muted: bool) -> std::result::Result<bool, String> {
        rc_audio_win::set_host_system_muted(muted)
    }

    fn restore_host_system_audio(&self) {
        rc_audio_win::restore_host_system_audio();
    }

    fn clear_host_audio_snapshot(&self) {
        rc_audio_win::clear_host_audio_snapshot();
    }

    // 熄屏/锁屏出帧与远程密码解锁钩子（见 `rc_capture_win::dxgi` 与 `desktop_unlock`）。
    fn wake_display_if_asleep(&self) -> std::result::Result<Option<Box<dyn Any + Send>>, String> {
        rc_win32core::wake_display_if_asleep(
            "RabbitControl 被控会话唤醒显示器",
            Duration::from_millis(2500),
        )
        .map(|guard| guard.map(|guard| Box::new(guard) as Box<dyn Any + Send>))
    }

    fn is_display_asleep(&self) -> bool {
        rc_win32core::display_is_asleep()
    }

    fn is_screen_locked(&self) -> bool {
        rc_win32core::screen_is_locked()
    }

    fn is_login_window_session(&self) -> bool {
        rc_win32core::is_prelogin_mode()
    }

    fn supports_desktop_unlock(&self) -> bool {
        desktop_unlock::supports_desktop_unlock()
    }

    fn unlock_desktop_screen(
        &self,
        username: Option<&str>,
        password: &str,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> DesktopUnlockOutcome {
        desktop_unlock::unlock_desktop_screen(username, password, cancel)
    }

    fn create_main_display_injector(&self) -> Option<Box<dyn InputInjector>> {
        rc_input_win::InputBridge::for_main_display()
            .ok()
            .map(|b| Box::new(VirtualDisplayScaleInjector::new(b)) as Box<dyn InputInjector>)
    }

    fn create_hardware_renderer(
        &self,
        width: u32,
        height: u32,
        session_start: Instant,
        preallocated: Option<&PreallocatedRenderSurface>,
    ) -> std::result::Result<HardwareRendererOutput, String> {
        let cfg = rc_render_win::D3d11RendererConfig {
            size: (width, height),
            vsync: false,
            session_start: Some(session_start),
            cursor_compositing: true,
        };
        let renderer = match preallocated {
            Some(surface) => {
                rc_render_win::D3d11Renderer::from_registered_panel(surface.raw_ptr(), cfg)
                    .map_err(|e| e.to_string())?
            }
            None => rc_render_win::D3d11Renderer::new(cfg).map_err(|e| e.to_string())?,
        };
        // Windows 桌面会话使用 `PreallocatedRenderSurface` + `PanelSurfaceState` 管理交换链生命周期，
        // 不走 macOS 的 `SessionHandle::layer_lease` 离屏层托管；保持 `layer_addr = 0` 确保会话退出时
        // 渲染线程立即释放 `RendererWin`（避免拖住受管面板持有权或沉浸式 HWND 退役）。
        Ok(HardwareRendererOutput {
            renderer: Box::new(renderer),
            layer_addr: 0,
            label: "d3d11",
        })
    }

    /// Windows 的系统代理：「Internet 选项 → 连接 → 局域网设置」里手动配置的代理服务器。
    ///
    /// 没开、或只配了自动配置脚本（PAC）时返回 `None`，core 会回退到环境变量。
    fn resolve_system_proxy(&self) -> Option<rc_client_core::proxy::ProxyConfig> {
        let found = rc_win32core::net::system_proxy()?;
        Some(rc_client_core::proxy::ProxyConfig {
            mode: rc_client_core::proxy::ProxyMode::Manual,
            protocol: Some(if found.socks5 {
                rc_client_core::proxy::ProxyProtocol::Socks5
            } else {
                rc_client_core::proxy::ProxyProtocol::Http
            }),
            host: found.host,
            port: found.port,
            ..Default::default()
        })
    }

    /// 本机主网卡 MAC。
    ///
    /// 始终返回，不看「允许远程唤醒本机」开没开：core 建信令客户端时读它一次，之后每次
    /// 注册帧、以及开关变化时发的那一帧都带着它；这台设备能不能被唤醒由帧里的
    /// `wol_enabled` 决定（服务端按「开关打开**且**有网卡地址」判定）。所以开关一打开
    /// 立刻就能被唤醒，不用等网卡地址报上去。设备清单里展示的也是它（`device_hardware_info`）。
    fn primary_mac_address(&self) -> Option<String> {
        rc_win32core::net::primary_mac_address()
    }

    /// 本机硬件与系统版本（设备清单里展示的处理器 / 内存 / 系统版本 / 显卡）。
    ///
    /// 上报不用管：core 在登录、绑定设备、信令注册时自动附带。硬件不会变，进程内取一次。
    fn device_hardware_info(&self) -> DeviceHardwareInfo {
        static INFO: OnceLock<DeviceHardwareInfo> = OnceLock::new();
        INFO.get_or_init(collect_hardware_info).clone()
    }

    /// 此刻系统光标的可见性与形状（「智能鼠标」，core v0.2.16）：core 每 40 ms 问一次，形状
    /// 标识变了才把位图推给控制端，所以这里的活只有一个光标那么重。锁屏 / 安全桌面上读不到，
    /// 返回 `None`（core 当作没有变化）。
    ///
    /// 形状标识是像素的哈希而不是光标句柄：同一个形状句柄可能被应用重建，句柄变了形状没变，
    /// 控制端就该继续用它缓存的那一张。
    fn poll_host_cursor_shape(&self) -> Option<HostCursorSnapshot> {
        let cursor = rc_win32core::cursor::current_cursor()?;
        if !cursor.visible {
            return Some(HostCursorSnapshot {
                visible: false,
                shape_id: 0,
                width: 0,
                height: 0,
                hotspot_x: 0,
                hotspot_y: 0,
                scale_pct: 0,
                bgra: Vec::new(),
            });
        }
        let image = cursor.image?;
        // core 只收 512×512 以内、长度正好 `宽 × 高 × 4` 的位图
        if image.width == 0 || image.height == 0 || image.width > 512 || image.height > 512 {
            return None;
        }
        let scale_pct = rc_win32core::cursor::system_dpi_scale_pct();
        Some(HostCursorSnapshot {
            visible: true,
            shape_id: image.shape_id_with_scale(scale_pct),
            width: image.width,
            height: image.height,
            hotspot_x: image.hotspot_x,
            hotspot_y: image.hotspot_y,
            scale_pct,
            bgra: image.bgra,
        })
    }

    fn display_max_refresh_hz(&self, display_id: Option<u32>) -> Option<u32> {
        rc_capture_win::display_max_refresh_hz(display_id)
    }

    /// 上报的应用版本：本工作区的版本号（登录、信令注册、更新检测都用它）。
    ///
    /// core 的默认实现返回的是 `rc-client-core` 自己的版本号，不是本应用的。
    fn current_app_version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_string()
    }

    fn power_action_capability(&self) -> rc_client_core::platform::PowerActionCapability {
        power_hooks::power_action_capability()
    }

    fn execute_power_action(
        &self,
        action: rc_client_core::platform::PowerActionKind,
        force: bool,
    ) -> std::result::Result<(), String> {
        power_hooks::execute_power_action(action, force)
    }
}

/// 取一遍本机硬件信息；哪一项取不到就留空（服务端对空值保留旧值）。
fn collect_hardware_info() -> DeviceHardwareInfo {
    DeviceHardwareInfo {
        cpu_model: rc_win32core::sysinfo::cpu_model().unwrap_or_default(),
        // 与「远程开机」用的是同一块网卡
        mac_address: rc_win32core::net::primary_mac_address().unwrap_or_default(),
        total_memory_mb: rc_win32core::sysinfo::total_memory_mb().unwrap_or(0),
        os_version: rc_win32core::sysinfo::os_version().unwrap_or_default(),
        // 共享设备所在的适配器（渲染 / 编解码用的那块显卡）
        gpu_model: rc_d3d11::probe::probe_device()
            .map(|device| device.adapter_description)
            .unwrap_or_default(),
    }
}

/// 桥接 `rc-vdd-win` 至 Session 0 `rc-daemon` 命名管道单点仲裁代理（P1-4）。
struct DaemonVddProxyBridge;

impl DaemonVddProxyBridge {
    fn map_daemon_status(
        status: rc_appcore::daemon_ipc::DaemonVddStatus,
    ) -> rc_vdd_win::types::VddStatusSnapshot {
        let state = match status.state.as_str() {
            "ready" => rc_vdd_win::types::VddDriverState::Ready,
            "not_installed" => rc_vdd_win::types::VddDriverState::NotInstalled,
            "permission_denied" => rc_vdd_win::types::VddDriverState::PermissionDenied,
            "busy_by_other_app" => rc_vdd_win::types::VddDriverState::BusyByOtherApp,
            _ => rc_vdd_win::types::VddDriverState::Unavailable,
        };
        rc_vdd_win::types::VddStatusSnapshot {
            state,
            backend: status.backend,
            driver_version: status.driver_version,
            via_daemon: true,
            driver_installed: status.driver_installed,
            active_count: status.active_count,
            detail: status.detail,
        }
    }
}

impl rc_vdd_win::VddDaemonProxy for DaemonVddProxyBridge {
    fn probe_status(
        &self,
    ) -> Option<std::result::Result<rc_vdd_win::types::VddStatusSnapshot, String>> {
        rc_appcore::daemon_ipc::vdd_status().map(|res| res.map(Self::map_daemon_status))
    }

    fn probe_status_detailed(&self) -> rc_vdd_win::DaemonProbeResult {
        match rc_appcore::daemon_ipc::vdd_status_outcome() {
            rc_appcore::daemon_ipc::VddProbeOutcome::Status(status) => {
                rc_vdd_win::DaemonProbeResult::Status(Self::map_daemon_status(status))
            }
            rc_appcore::daemon_ipc::VddProbeOutcome::NotRunning => {
                rc_vdd_win::DaemonProbeResult::NotRunning
            }
            rc_appcore::daemon_ipc::VddProbeOutcome::LegacyUnsupported => {
                rc_vdd_win::DaemonProbeResult::LegacyUnsupported
            }
            rc_appcore::daemon_ipc::VddProbeOutcome::Error(err) => {
                rc_vdd_win::DaemonProbeResult::Error(err)
            }
        }
    }

    fn plug_slot(&self) -> Option<std::result::Result<(u32, u32), String>> {
        rc_appcore::daemon_ipc::vdd_plug_slot().map(|res| res.map(|slot| (slot.slot, slot.serial)))
    }

    fn unplug_slot(&self, slot: u32) -> Option<std::result::Result<(), String>> {
        rc_appcore::daemon_ipc::vdd_unplug_slot(slot)
    }

    fn unplug_all_owned(&self) -> Option<std::result::Result<(), String>> {
        rc_appcore::daemon_ipc::vdd_unplug_all_owned()
    }
}

/// 进程启动时执行单应用虚拟屏崩溃防失踪恢复：检查残留救援日志并将掉出屏幕外的窗口救回主屏。
pub fn recover_window_mode_on_startup() -> usize {
    if rc_win32core::is_prelogin_mode() {
        return 0;
    }
    window_mode::window_ops::recover_window_mode_on_startup()
}

/// 应急一键救回全部位于托管虚拟屏上的共享窗口至主物理显示器（供托盘应急入口与会话退场复用）。
pub fn rescue_all_windows_to_main() -> std::result::Result<usize, String> {
    window_mode::window_ops::rescue_all_windows_to_main()
}

/// 启动期检查上次异常退出是否遗留被控端系统静音恢复日志，若原宿主已退出则自动恢复默认输出静音状态。
pub fn recover_host_audio_mute_on_startup() {
    rc_audio_win::recover_host_audio_mute_on_startup();
}

/// 幂等注册全部 Windows 硬件提供者与原生钩子（应在主程序/Agent/CLI 入口最早阶段调用）。
pub fn register_all() {
    // 必须先注册 PlatformMediaProvider 再执行旧缓存迁移检查，确保 `HardwareCapsCacheKey::current_default()`
    // 与 `win_caps_cache_key()` 在首次启动与后续运行使用完全一致的指纹键。
    let _ = rc_pipeline::register_platform_provider(Arc::new(WinMediaProvider));
    media_caps::invalidate_legacy_cache_if_migrating();
    let _ = rc_audio_win::register();
    let _ = rc_clipboard_win::register();
    let _ = rc_pty_win::register();
    let _ = rc_vdd_win::register_daemon_proxy(Arc::new(DaemonVddProxyBridge));
    rc_win32core::privacy_curtain::register_virtual_monitor_filter(Arc::new(
        rc_vdd_win::registry::is_managed_device_name,
    ));
    let _ = rc_client_core::platform::register_platform_hooks(Arc::new(WinClientPlatformHooks));
    let _ = rc_client_core::window_platform::register_window_platform_hooks(Arc::new(
        window_mode::WinWindowPlatformHooks::new(),
    ));
    let _ = rc_win32core::register_wake_display_nudge(rc_input_win::wake_display_nudge_via_helper);
    net_iface_win::register();
    register_outbound_interface_binder();
}

/// 注册出向网卡绑定钩子（core v0.2.28 Route C 的 Track B 旁路）。
///
/// Windows 上 core 的内置实现（socket2 的 `bind_device*`）不可用，会返回
/// `Unsupported`——本机的等价物是 `IP_UNICAST_IF` / `IPV6_UNICAST_IF` 套接字选项。
/// 网卡索引按 IP 反查（core 的 `LocalInterface` 在 Windows 上只有 IP 没有索引，
/// `ipconfig` 的输出里不带 ifindex）。TUN / VPN 虚拟接口劫持默认路由时，core
/// 会把打洞与探测套接字经这条钩子指回真实物理网卡，消除「开了 TUN 就 P2P
/// 假黑洞」。解析不出索引就报错，core 自己退回默认路由轨（Track A）。
fn register_outbound_interface_binder() {
    let binder: rc_client_core::platform::OutboundInterfaceBinder =
        Arc::new(|socket, iface, is_ipv6| {
            let candidate: Option<std::net::IpAddr> = if is_ipv6 {
                iface
                    .ipv6
                    .map(std::net::IpAddr::V6)
                    .or(iface.ipv4.map(std::net::IpAddr::V4))
            } else {
                iface
                    .ipv4
                    .map(std::net::IpAddr::V4)
                    .or(iface.ipv6.map(std::net::IpAddr::V6))
            };
            let Some(ip) = candidate else {
                let family = if is_ipv6 { "IPv6" } else { "IPv4" };
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("网卡 {} 没有{family}", iface.name),
                ));
            };
            let Some(index) = rc_win32core::net::interface_index_for_ip(ip) else {
                let name = iface.name.clone();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("找不到拥有 {ip} 的网卡（{name}）"),
                ));
            };
            use std::os::windows::io::AsRawSocket;
            let raw = socket.as_raw_socket();
            rc_win32core::net::bind_outbound_unicast_iface(raw, index, is_ipv6)
        });
    rc_client_core::platform::register_outbound_interface_binder(binder);
}

#[cfg(test)]
mod tests;
