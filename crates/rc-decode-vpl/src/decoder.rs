//! oneVPL 同步解码后端（仅 Windows）：`mfxBitstream` → oneVPL 2.x D3D11 内部表面 → `TextureRing`。
//!
//! # 同步后端契约（方案文档 §3.2）
//! - `supports_pipelined_decode() == false`，仅经 [`Decoder::decode`] 工作；
//! - `decode()` 入口先清空 `OutputQueue`，杜绝孤儿输出；多帧产出只交出最新一张并计数丢弃；
//! - `_deadline_ts` 忽略（与 MF / NVDEC 一致：会话时钟与本地时钟不可比，由 `SyncOperation(100ms)` 有界超时兜底）；
//! - `flush()` 调 `MFXVideoDECODE_Reset`（若已初始化；失败则 `Close` 留待重新 `DecodeHeader`），清空输出队列并置 `waiting_keyframe = true`。
//!
//! # Drop 顺序（严格无 panic、无阻塞）
//! 1. 打诊断汇总日志（`tracing::info!`）；
//! 2. 若已初始化则 `MFXVideoDECODE_Close`；
//! 3. 释放 `VplSession`（先 `MFXClose` 再 `MFXUnload`）；
//! 4. 清空 `OutputQueue` 并释放 `TextureRing`（其持有 `Arc<SharedDevice>`，确保 D3D11 设备活到 VPL 会话完全关闭之后）；
//! 5. `rc_d3d11::bump_decoder_epoch()`（通知渲染器失效旧环纹理 SRV 缓存）。

#![allow(unsafe_code)]

use std::ptr;
use std::sync::Arc;

use rc_d3d11::{SharedDevice, TextureRing};
use rc_decode::{DecodeOutput, DecodedFrame, Decoder};
use rc_decode_sync::output_queue::{Admit, OutputQueue, SyncGate, Verdict};
use rc_encode::Codec;
use rc_types::{Error, FrameKind, Result, Timestamp};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

use crate::abi_dec::*;
use crate::diag::{log_due, LogDue, VplCounters, VplTuning};
use crate::error::{check, is_device_fatal_status, status_name, VplDecError};
use crate::loader::{self, open_d3d11_session_for_codec, VplDecLib, VplSession};
use crate::probe::{codec_to_mfx, probe_vpl, VplCaps};
use crate::state_machine::{
    bitstream_bounds_ok, classify_sync_status, DecodeLoopState, StepDecision, SyncDecision,
    SYNC_TIMEOUT_MS,
};
use crate::surface::{copy_surface_to_ring, CopySurfaceError, OwnedSurface};
use crate::VplDecoderConfig;

/// 一张已拷入纹理环的画面。
struct Produced {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
}

/// `init_from_bitstream` 的结果。
enum InitOutcome {
    /// 已完成 `DecodeHeader` + `Init`，可进入 `DecodeFrameAsync`。
    Ready,
    /// `DecodeHeader` 返回 `MFX_ERR_MORE_DATA`，等待后续包含 VPS/SPS/PPS 的包。
    NeedMoreData,
}

/// `init_from_bitstream` 失败分级。
enum InitError {
    /// 致命错误（设备丢失或码流格式/尺寸超出硬件能力上限）。
    Fatal(Error),
    /// 可经关键帧恢复的码流错误。
    Stream(String),
}

/// Intel oneVPL / QuickSync 同步硬件解码器（`rc_decode::Decoder`）。
pub struct VplDecoder {
    lib: &'static VplDecLib,
    codec: Codec,
    codec_id: u32,
    caps: VplCaps,
    tuning: VplTuning,
    /// VPL 会话与 loader：必须在 `ring`（持有 `Arc<SharedDevice>`）之前释放。
    session: Option<VplSession>,
    /// 是否已完成 `MFXVideoDECODE_Init`（尚未 `Close`）。
    initialized: bool,
    /// 当前生效的 `MFXVideoDECODE_Init` 参数（`flush` 时传给 `MFXVideoDECODE_Reset`）。
    video_param: mfxVideoParamDec,
    /// 已拷入环纹理的待交出画面队列（同步后端每包收口为至多 1 张）。
    out: OutputQueue<Produced>,
    /// 4 槽 NV12 纹理环（持有 `Arc<SharedDevice>`，负责保活 `ID3D11Device` 直到会话关闭）。
    ring: Option<TextureRing>,
    gate: SyncGate,
    cnt: VplCounters,
    warned_array_tex: bool,
}

// SAFETY: `VplDecoder` 同一时刻只由单一线程经 `&mut self` 访问或 `Drop`（符合 `rc_decode::Decoder: Send`
// 的线程移交语义）；`VplSession` 是 `Send`（oneVPL 允许跨线程移交且不并发使用），`SharedDevice` 是
// `Send + Sync`（已启用 `ID3D11Multithread::SetMultithreadProtected(true)`），`TextureRing` 仅含
// COM 接口指针与 `Arc<SharedDevice>`，无任何线程亲和状态。
unsafe impl Send for VplDecoder {}

impl VplDecoder {
    /// 在进程共享 D3D11 设备上创建 oneVPL 硬件解码器。
    pub fn new(cfg: VplDecoderConfig) -> Result<Self> {
        let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
        Self::new_on(cfg, shared)
    }

    /// 在指定 D3D11 设备上创建 oneVPL 硬件解码器（按设备 LUID 选卡，校验能力并绑定 D3D11 句柄）。
    pub fn new_on(cfg: VplDecoderConfig, shared: Arc<SharedDevice>) -> Result<Self> {
        let lib = loader::lib().map_err(Error::from)?;
        // 内部分配路径要求 oneVPL 2.x 运行时导出 `MFXMemory_GetSurfaceForDecode`；
        // 缺失说明不是完整的 2.x 内部分配运行时，返回 Unsupported 让工厂降级 MF。
        if lib.memory_get_surface_for_decode.is_none() {
            return Err(VplDecError::Unsupported(
                "oneVPL 运行时缺少 MFXMemory_GetSurfaceForDecode（不支持 2.x 内部分配）".into(),
            )
            .into());
        }

        let luid = shared.adapter_info().luid;
        let caps = probe_vpl(cfg.codec, luid).map_err(Error::from)?;
        if !caps.supported {
            return Err(VplDecError::Unsupported(format!(
                "oneVPL 不支持在 LUID 0x{luid:016x} 上硬解 {:?}",
                cfg.codec
            ))
            .into());
        }
        if cfg.frame_size.width > caps.max_width || cfg.frame_size.height > caps.max_height {
            return Err(VplDecError::Unsupported(format!(
                "声明尺寸 {}x{} 超出 oneVPL 上限 {}x{}",
                cfg.frame_size.width, cfg.frame_size.height, caps.max_width, caps.max_height
            ))
            .into());
        }
        let _ = cfg.max_resolution;

        let session = open_d3d11_session_for_codec(luid, cfg.codec).map_err(Error::from)?;
        // 必须在任何 DecodeHeader / Init 之前绑定 D3D11 设备句柄。
        // SAFETY: `session.session()` 有效；`shared.device()` 由本结构的 `TextureRing` 保活至会话关闭后，
        // 且 `SharedDevice` 已开启 `ID3D11Multithread::SetMultithreadProtected(true)`。
        let st = unsafe {
            (lib.core_set_handle)(
                session.session(),
                MFX_HANDLE_D3D11_DEVICE,
                shared.device().as_raw(),
            )
        };
        check("MFXVideoCORE_SetHandle", st).map_err(Error::from)?;

        let tuning = VplTuning::from_env();
        tracing::info!("oneVPL 调参：{tuning:?}");
        tracing::info!(
            "oneVPL 解码器就绪：{:?}，适配器 LUID 0x{luid:016x}，上限 {}x{}，DecodedOrder={}",
            cfg.codec,
            caps.max_width,
            caps.max_height,
            u16::from(tuning.decoded_order && matches!(cfg.codec, Codec::H264 | Codec::Hevc))
        );

        Ok(Self {
            lib,
            codec: cfg.codec,
            codec_id: codec_to_mfx(cfg.codec),
            caps,
            tuning,
            session: Some(session),
            initialized: false,
            video_param: mfxVideoParamDec::default(),
            out: OutputQueue::new(),
            ring: Some(TextureRing::new(shared)),
            gate: SyncGate::new(),
            cnt: VplCounters::default(),
            warned_array_tex: false,
        })
    }

    /// 累计被丢弃的画面数（多产出 / 入口孤儿 / flush 或错误丢弃）。
    pub fn dropped_frames(&self) -> u64 {
        self.gate.dropped_total()
    }

    fn raw_session(&self) -> Result<mfxSession> {
        self.session
            .as_ref()
            .map(VplSession::session)
            .ok_or_else(|| Error::Decoder("oneVPL 会话已释放".into()))
    }

    fn close_decoder(&mut self) {
        if !self.initialized {
            return;
        }
        if let Some(sess) = &self.session {
            // SAFETY: 会话有效且之前成功完成过 `MFXVideoDECODE_Init`。
            let st = unsafe { (self.lib.decode_close)(sess.session()) };
            if st != MFX_ERR_NONE {
                tracing::warn!(
                    "oneVPL：MFXVideoDECODE_Close 返回 {} ({st})",
                    status_name(st)
                );
            }
        }
        self.initialized = false;
    }

    fn fail_state(&mut self) {
        self.gate.fail(&mut self.out);
    }

    fn maybe_log_diag(&self) {
        match log_due(self.cnt.packets) {
            LogDue::Info => tracing::info!("{}", self.cnt.summary()),
            LogDue::Debug => tracing::debug!("{}", self.cnt.summary()),
            LogDue::No => {}
        }
    }

    fn desired_decoded_order(&self) -> u16 {
        // 依据 `mfxstructures.h` `mfxInfoMFX::DecodedOrder` 注释：
        // "For AVC and HEVC, used to instruct the decoder to return output frames in the decoded order.
        //  Must be zero for all other decoders."
        if self.tuning.decoded_order && matches!(self.codec, Codec::H264 | Codec::Hevc) {
            1
        } else {
            0
        }
    }

    /// 用 `bs` 执行 `DecodeHeader` → 能力校验 → `MFXVideoDECODE_Init`。
    fn init_from_bitstream(
        &mut self,
        bs: &mut mfxBitstream,
    ) -> std::result::Result<InitOutcome, InitError> {
        let sess = self.raw_session().map_err(InitError::Fatal)?;
        let mut param = mfxVideoParamDec {
            AsyncDepth: 1,
            IOPattern: MFX_IOPATTERN_OUT_VIDEO_MEMORY,
            ..Default::default()
        };
        param.mfx.CodecId = self.codec_id;
        param.mfx.DecodedOrder = self.desired_decoded_order();

        // SAFETY: `sess` 有效；`bs` 指向调用方存活的码流切片；`param` 为有效输出结构。
        let st = unsafe { (self.lib.decode_header)(sess, bs, &mut param) };
        if !bitstream_bounds_ok(bs.DataOffset, bs.DataLength, bs.MaxLength) {
            return Err(InitError::Stream(
                "DecodeHeader 写回非法 bitstream 偏移".into(),
            ));
        }
        if st == MFX_ERR_MORE_DATA {
            self.cnt.header_more_data += 1;
            return Ok(InitOutcome::NeedMoreData);
        }
        if let Err(e) = check("MFXVideoDECODE_DecodeHeader", st) {
            return Err(if e.is_device_fatal() {
                InitError::Fatal(e.into())
            } else {
                InitError::Stream(e.to_string())
            });
        }

        // 校验解码头声明的格式与尺寸在当前 8bit 4:2:0 / 硬件上限范围内。
        let fi = param.mfx.FrameInfo;
        if fi.ChromaFormat != 0 && fi.ChromaFormat != MFX_CHROMAFORMAT_YUV420 {
            return Err(InitError::Fatal(
                VplDecError::Unsupported(format!(
                    "仅支持 4:2:0 码流：ChromaFormat={}",
                    fi.ChromaFormat
                ))
                .into(),
            ));
        }
        if fi.BitDepthLuma > 8 || fi.BitDepthChroma > 8 {
            return Err(InitError::Fatal(
                VplDecError::Unsupported(format!(
                    "仅支持 8bit 码流：BitDepthLuma={} BitDepthChroma={}",
                    fi.BitDepthLuma, fi.BitDepthChroma
                ))
                .into(),
            ));
        }
        let check_w = u32::from(if fi.CropW > 0 { fi.CropW } else { fi.Width });
        let check_h = u32::from(if fi.CropH > 0 { fi.CropH } else { fi.Height });
        if check_w > self.caps.max_width || check_h > self.caps.max_height {
            return Err(InitError::Fatal(
                VplDecError::Unsupported(format!(
                    "码流尺寸 {check_w}x{check_h} 超出 oneVPL 能力上限 {}x{}",
                    self.caps.max_width, self.caps.max_height
                ))
                .into(),
            ));
        }

        // 明确强制低延迟与视频内存输出参数（防止 DecodeHeader 清空或覆写）。
        param.AsyncDepth = 1;
        param.IOPattern = MFX_IOPATTERN_OUT_VIDEO_MEMORY;
        param.mfx.CodecId = self.codec_id;
        param.mfx.DecodedOrder = self.desired_decoded_order();
        if param.mfx.FrameInfo.FourCC == 0 {
            param.mfx.FrameInfo.FourCC = MFX_FOURCC_NV12;
        }

        // SAFETY: `sess` 有效，`param` 经 `DecodeHeader` 填充并校准。
        let st_init = unsafe { (self.lib.decode_init)(sess, &mut param) };
        if let Err(e) = check("MFXVideoDECODE_Init", st_init) {
            return Err(if e.is_device_fatal() {
                InitError::Fatal(e.into())
            } else {
                InitError::Stream(e.to_string())
            });
        }
        if st_init > MFX_ERR_NONE {
            tracing::warn!(
                "oneVPL：MFXVideoDECODE_Init 返回警告 {} ({st_init})",
                status_name(st_init)
            );
        }

        self.initialized = true;
        self.video_param = param;
        tracing::info!(
            "oneVPL：解码器已初始化 {:?} coded={}x{} crop={}x{} DecodedOrder={}",
            self.codec,
            param.mfx.FrameInfo.Width,
            param.mfx.FrameInfo.Height,
            param.mfx.FrameInfo.CropW,
            param.mfx.FrameInfo.CropH,
            param.mfx.DecodedOrder,
        );
        Ok(InitOutcome::Ready)
    }

    /// 同步单张已解出的表面并零拷贝进 `TextureRing`，完成后立即释放 `surface`。
    fn sync_and_copy(
        &mut self,
        sess: mfxSession,
        syncp: mfxSyncPoint,
        surface: OwnedSurface,
    ) -> std::result::Result<(), CopySurfaceError> {
        // SAFETY: `sess` 与 `syncp` 有效；100 ms 有界等待，绝不无限阻塞。
        let st = unsafe { (self.lib.core_sync_operation)(sess, syncp, SYNC_TIMEOUT_MS) };
        match classify_sync_status(st) {
            SyncDecision::Ready => {}
            SyncDecision::Timeout => {
                self.cnt.sync_timeouts += 1;
                return Err(CopySurfaceError::Stream(format!(
                    "MFXVideoCORE_SyncOperation 超时（{SYNC_TIMEOUT_MS}ms，MFX_WRN_IN_EXECUTION）"
                )));
            }
            SyncDecision::DeviceFatal(code) => {
                return Err(CopySurfaceError::Fatal(
                    VplDecError::Vpl {
                        call: "MFXVideoCORE_SyncOperation",
                        status: code,
                    }
                    .into(),
                ));
            }
            SyncDecision::Error(code) => {
                return Err(CopySurfaceError::Stream(format!(
                    "MFXVideoCORE_SyncOperation 返回 {} ({code})",
                    status_name(code)
                )));
            }
        }

        let ring = self
            .ring
            .as_mut()
            .ok_or_else(|| CopySurfaceError::Fatal(Error::Decoder("oneVPL 纹理环已释放".into())))?;
        let copy_res = copy_surface_to_ring(&surface, ring, &mut self.warned_array_tex);
        // 无论拷贝成功或失败，此处立刻释放 `surface`（归还内部表面池）。
        drop(surface);

        match copy_res {
            Ok((texture, width, height)) => {
                self.cnt.copy_ok += 1;
                let evicted = self.out.push(Produced {
                    texture,
                    width,
                    height,
                });
                if evicted > 0 {
                    tracing::debug!("oneVPL：输出队列溢出，丢弃 {evicted} 张最旧画面");
                }
                Ok(())
            }
            Err(e) => {
                self.cnt.copy_err += 1;
                Err(e)
            }
        }
    }
}

impl Decoder for VplDecoder {
    fn decode(
        &mut self,
        data: &[u8],
        kind: FrameKind,
        _deadline_ts: Timestamp,
    ) -> Result<DecodeOutput> {
        // 入口先清空：任何上一次留下的画面都不得错配给本次输入。
        let orphans = self.out.clear();
        self.gate.note_orphans(orphans);
        if orphans > 0 {
            tracing::warn!("oneVPL：decode 入口发现 {orphans} 个孤儿输出，已丢弃");
        }

        let was_waiting = self.gate.waiting_keyframe();
        match self.gate.admit(kind == FrameKind::Idr, data.is_empty()) {
            Admit::Feed => {}
            Admit::SkipNeedKeyframe => return Ok(DecodeOutput::NeedKeyframe),
            Admit::SkipNothing => return Ok(DecodeOutput::Nothing),
        }
        // oneVPL 不在 mfxBitstream 上设置任何 DISCONTINUITY 标志（避免首 IDR 被丢），只清掉门控位。
        let _ = self.gate.take_discontinuity();

        let data_len = u32::try_from(data.len())
            .map_err(|_| Error::InvalidFrame("码流包超过 4 GiB".into()))?;
        self.cnt.packets += 1;

        let mut bs = mfxBitstream {
            CodecId: self.codec_id,
            // oneVPL 仅读取 `Data[DataOffset..DataOffset+DataLength]`，不写入数据缓冲。
            Data: data.as_ptr().cast_mut(),
            DataOffset: 0,
            DataLength: data_len,
            MaxLength: data_len,
            DataFlag: MFX_BITSTREAM_COMPLETE_FRAME,
            ..Default::default()
        };

        if !self.initialized {
            match self.init_from_bitstream(&mut bs) {
                Ok(InitOutcome::Ready) => {}
                Ok(InitOutcome::NeedMoreData) => {
                    // 尚未解出过序列头且原本在等关键帧时，保持 waiting_keyframe，同时本包返回 Nothing。
                    if was_waiting {
                        self.fail_state();
                    }
                    self.maybe_log_diag();
                    return Ok(DecodeOutput::Nothing);
                }
                Err(InitError::Fatal(e)) => {
                    self.fail_state();
                    self.maybe_log_diag();
                    return Err(e);
                }
                Err(InitError::Stream(msg)) => {
                    self.fail_state();
                    tracing::warn!("oneVPL：DecodeHeader/Init 码流错误，等待关键帧：{msg}");
                    self.maybe_log_diag();
                    return Ok(DecodeOutput::NeedKeyframe);
                }
            }
        }

        let sess = self.raw_session()?;
        let mut loop_state = DecodeLoopState::new();
        let mut continue_on_empty = false;

        loop {
            if bs.DataLength == 0 && !continue_on_empty {
                break;
            }
            continue_on_empty = false;

            let mut raw_surface_out: *mut mfxFrameSurface1 = ptr::null_mut();
            let mut syncp: mfxSyncPoint = ptr::null_mut();

            self.cnt.decode_calls += 1;
            // SAFETY: `sess` 已初始化；`bs` 指向本函数内有效切片；`surface_work = NULL` 启用
            // oneVPL 2.x 内部分配（依据见 `surface.rs` 模块文档）；输出槽均有效。
            let st = unsafe {
                (self.lib.decode_frame_async)(
                    sess,
                    &mut bs,
                    ptr::null_mut(),
                    &mut raw_surface_out,
                    &mut syncp,
                )
            };
            // 立刻用 RAII 守卫接管任何非空 `surface_out`，保证所有后续分支都不会泄漏表面引用。
            // SAFETY: `raw_surface_out` 由 `DecodeFrameAsync` 刚返回（非空时调用方持有一份引用）。
            let out_surface = unsafe { OwnedSurface::from_raw(raw_surface_out) };

            if !bitstream_bounds_ok(bs.DataOffset, bs.DataLength, bs.MaxLength) {
                drop(out_surface);
                self.fail_state();
                tracing::warn!("oneVPL：DecodeFrameAsync 写回非法 bitstream 偏移，等待关键帧");
                self.maybe_log_diag();
                return Ok(DecodeOutput::NeedKeyframe);
            }

            let has_output = out_surface.is_some() && !syncp.is_null();
            match loop_state.on_decode_status(st, has_output) {
                StepDecision::SyncAndCopy { param_changed } => {
                    if param_changed {
                        self.cnt.params_changed += 1;
                    }
                    let Some(surface) = out_surface else {
                        self.fail_state();
                        self.maybe_log_diag();
                        return Ok(DecodeOutput::NeedKeyframe);
                    };
                    if let Err(err) = self.sync_and_copy(sess, syncp, surface) {
                        match err {
                            CopySurfaceError::Fatal(e) => {
                                self.fail_state();
                                tracing::warn!("oneVPL：同步/拷贝致命失败：{e}");
                                self.maybe_log_diag();
                                return Err(e);
                            }
                            CopySurfaceError::Stream(msg) => {
                                self.fail_state();
                                tracing::warn!("oneVPL：同步/拷贝失败，等待关键帧：{msg}");
                                self.maybe_log_diag();
                                return Ok(DecodeOutput::NeedKeyframe);
                            }
                        }
                    }
                }
                StepDecision::NeedMoreData => {
                    drop(out_surface);
                    break;
                }
                StepDecision::RetryMoreSurface => {
                    self.cnt.more_surface += 1;
                    drop(out_surface);
                    continue_on_empty = true;
                }
                StepDecision::YieldRetryBusy => {
                    self.cnt.device_busy_retries += 1;
                    drop(out_surface);
                    std::thread::yield_now();
                    continue_on_empty = true;
                }
                StepDecision::ContinueParamChanged => {
                    self.cnt.params_changed += 1;
                    drop(out_surface);
                    continue_on_empty = true;
                }
                StepDecision::ReinitFromBitstream => {
                    self.cnt.params_changed += 1;
                    drop(out_surface);
                    self.close_decoder();
                    match self.init_from_bitstream(&mut bs) {
                        Ok(InitOutcome::Ready) => {}
                        Ok(InitOutcome::NeedMoreData) => break,
                        Err(InitError::Fatal(e)) => {
                            self.fail_state();
                            self.maybe_log_diag();
                            return Err(e);
                        }
                        Err(InitError::Stream(msg)) => {
                            self.fail_state();
                            tracing::warn!(
                                "oneVPL：INCOMPATIBLE_VIDEO_PARAM 重建失败，等待关键帧：{msg}"
                            );
                            self.maybe_log_diag();
                            return Ok(DecodeOutput::NeedKeyframe);
                        }
                    }
                }
                StepDecision::DeviceFatal(code) => {
                    drop(out_surface);
                    self.fail_state();
                    let err = VplDecError::Vpl {
                        call: "MFXVideoDECODE_DecodeFrameAsync",
                        status: code,
                    };
                    tracing::warn!("oneVPL：设备致命错误：{err}");
                    self.maybe_log_diag();
                    return Err(err.into());
                }
                StepDecision::StreamFail { reason, status } => {
                    drop(out_surface);
                    self.fail_state();
                    tracing::warn!(
                        "oneVPL：{reason}（{} / {status}），等待关键帧",
                        status_name(status)
                    );
                    self.maybe_log_diag();
                    return Ok(DecodeOutput::NeedKeyframe);
                }
            }
        }

        let (verdict, dropped) = self.gate.finish(&mut self.out);
        self.maybe_log_diag();
        if dropped > 0 {
            tracing::debug!("oneVPL：一个包产出多张画面，丢弃 {dropped} 张旧画面，仅交出最新");
        }
        Ok(match verdict {
            Verdict::Frame(p) => DecodeOutput::Frame(DecodedFrame {
                // 纹理由 TextureRing 持有：只交出借用指针，不转移 COM 引用计数（与 MF / NVDEC 一致）。
                texture: rc_capture::FrameTexture::D3D11(p.texture.as_raw()),
                decode_done_ts: Timestamp(rc_win32core::host_time_us() as u32),
                width: p.width,
                height: p.height,
            }),
            Verdict::NeedKeyframe => DecodeOutput::NeedKeyframe,
            Verdict::Nothing => DecodeOutput::Nothing,
        })
    }

    fn needs_keyframe(&self) -> bool {
        self.gate.waiting_keyframe()
    }

    fn flush(&mut self) -> Result<()> {
        self.gate.flush(&mut self.out);
        if self.initialized {
            if let Some(sess) = &self.session {
                let mut par = self.video_param;
                // SAFETY: 会话已初始化，`par` 为当前生效的 `mfxVideoParamDec`。
                let st = unsafe { (self.lib.decode_reset)(sess.session(), &mut par) };
                if let Err(e) = check("MFXVideoDECODE_Reset", st) {
                    if is_device_fatal_status(st) {
                        self.close_decoder();
                        return Err(e.into());
                    }
                    tracing::warn!(
                        "oneVPL：flush 时 Reset 失败（{e}），关闭解码器留待重新 DecodeHeader"
                    );
                    self.close_decoder();
                }
            }
        }
        Ok(())
    }
}

impl Drop for VplDecoder {
    /// Drop 顺序（无 panic、无阻塞）：
    /// 1. 输出诊断汇总（`tracing::info!`）；
    /// 2. `MFXVideoDECODE_Close`（若已初始化）；
    /// 3. 释放 `VplSession`（先 `MFXClose` 再 `MFXUnload`）；
    /// 4. 清空输出队列并释放 `TextureRing`（其持有 `Arc<SharedDevice>`，确保 D3D11 设备活到会话关闭后）；
    /// 5. `rc_d3d11::bump_decoder_epoch()`（通知渲染器清 SRV 缓存）。
    fn drop(&mut self) {
        tracing::info!("{}", self.cnt.summary());
        self.close_decoder();
        drop(self.session.take());
        self.out.clear();
        drop(self.ring.take());
        rc_d3d11::bump_decoder_epoch();
    }
}

#[cfg(test)]
#[path = "decoder_tests.rs"]
mod tests;
