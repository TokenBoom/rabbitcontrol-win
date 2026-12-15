//! AMD AMF 同步解码后端（仅 Windows）：宿主 `AMFBuffer` → AMF DX11 NV12 `AMFSurface` → `TextureRing`。
//!
//! # 同步后端契约（方案文档 §3.2）
//! - `supports_pipelined_decode() == false`，仅经 [`Decoder::decode`] 工作；
//! - `decode()` 入口先清空 `OutputQueue`，杜绝孤儿输出；多帧产出只交出最新一张并计数丢弃；
//! - `_deadline_ts` 忽略（与 MF / NVDEC / oneVPL 一致：会话时钟与本地时钟不可比，由本包墙钟超时
//!   普通帧 50 ms / IDR 100 ms + 迭代上限双重兜底，全程零 `sleep`，仅 `yield_now`）；
//! - **超时与流错误无孤儿保证**：一旦提交或轮询超时或发生流错误，必须调用 `AMFComponent::Flush()`、
//!   清空 `OutputQueue`、置 `waiting_keyframe = true` 并返回 `Ok(DecodeOutput::NeedKeyframe)`，
//!   绝不留下孤儿输出到下一次 `decode()`；
//! - `flush()` 调用 `AMFComponent::Flush()`（设备致命错返回 `Err`），清空 `OutputQueue` 并置 `waiting_keyframe = true`。
//!
//! # Drop 顺序（严格无 panic、无阻塞）
//! 1. 输出诊断汇总（`tracing::info!`）；
//! 2. 销毁 `AMFComponent`（`Terminate` + `Release`）；
//! 3. 销毁 `AMFContext`（`Terminate` + `Release`）；
//! 4. 清空 `OutputQueue` 并释放 `TextureRing`（其持有 `Arc<SharedDevice>`，保活 `ID3D11Device` 到 AMF 销毁后）；
//! 5. `rc_d3d11::bump_decoder_epoch()`（通知渲染器失效旧环纹理 SRV 缓存）。

#![allow(unsafe_code)]

use std::sync::Arc;
use std::time::Instant;

use rc_d3d11::{SharedDevice, TextureRing};
use rc_decode::{DecodeOutput, DecodedFrame, Decoder};
use rc_decode_sync::output_queue::{Admit, OutputQueue, SyncGate, Verdict, OUTPUT_QUEUE_CAP};
use rc_encode::Codec;
use rc_types::{Error, FrameKind, Result, Timestamp};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

use crate::abi_dec::*;
use crate::diag::{log_due, AmfCounters, AmfTuning, LogDue};
use crate::error::{is_device_fatal_code, status_name, AmfDecError};
use crate::loader::{self, AmfContextGuard, AmfOwnedComponent, AmfPtr};
use crate::probe::{probe_amf_decode, AmfDecodeCaps};
use crate::state_machine::{
    on_timeout_or_error, resolve_reinit_size, AmfLoopState, DrainQueryDecision, QueryDecision,
    SubmitDecision,
};
use crate::surface::{copy_output_to_ring, CopySurfaceError};
use crate::AmfDecoderConfig;

/// 一张已拷入纹理环的画面。
struct Produced {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
}

/// 分辨率切换重建结果。
enum ReinitOutcome {
    Ok,
    Fatal(Error),
    Stream(String),
}

/// 背压抽帧结果。
enum DrainOutcome {
    /// 成功抽出一帧并拷入输出队列。
    GotFrame,
    /// 当前无更多就绪输出（`AMF_REPEAT` / `AMF_NEED_MORE_INPUT` / `AMF_OK + NULL`）。
    Empty,
    ReinitAndResubmit,
    Fatal(Error),
    Stream(String),
}

/// 无阻塞睡眠轮询的轻量自旋退避：先短批次 `spin_loop` 降低对 AMF 内部互斥锁的紧循环争抢，再让出时间片。
#[inline]
fn backoff_yield() {
    for _ in 0..48 {
        std::hint::spin_loop();
    }
    std::thread::yield_now();
}

/// AMD AMF 同步硬件解码器（`rc_decode::Decoder`）。
pub struct AmfDecoder {
    codec: Codec,
    caps: AmfDecodeCaps,
    tuning: AmfTuning,
    /// AMF 解码组件（字段顺序严格先于 `ctx` 与 `ring`，确保即使未走显式 `Drop` 也逆序安全）。
    comp: Option<AmfOwnedComponent>,
    /// AMF 上下文（字段顺序严格先于 `ring`）。
    ctx: Option<AmfContextGuard>,
    /// 组件是否处于已 `Init` 可提交状态；不变量 `!initialized => gate.waiting_keyframe()`。
    initialized: bool,
    /// 已拷入环纹理的待交出画面队列（同步后端每包收口为至多 1 张）。
    out: OutputQueue<Produced>,
    /// 4 槽 NV12 纹理环（持有 `Arc<SharedDevice>`，保活共享 `ID3D11Device` 到 AMF 释放后）。
    ring: Option<TextureRing>,
    gate: SyncGate,
    cnt: AmfCounters,
}

// SAFETY: `AmfDecoder` 遵守 `rc_decode::Decoder: Send` 的单线程移交语义（同一时刻仅由单一线程经
// `&mut self` 调用或 `Drop`，不存在跨线程并发访问同一 `AMFComponent`/`AMFContext` 实例）；
// 共享的 `SharedDevice` 已启用 `ID3D11Multithread::SetMultithreadProtected(true)`，且拷贝期间
// 额外经 `AMFContext::LockDX11` 保护；`TextureRing` 仅含 COM 接口与 `Arc<SharedDevice>`，无线程亲和状态。
unsafe impl Send for AmfDecoder {}

impl AmfDecoder {
    /// 在进程共享 D3D11 设备上创建 AMD AMF 硬件解码器。
    pub fn new(cfg: AmfDecoderConfig) -> Result<Self> {
        let shared = SharedDevice::for_decode().map_err(Error::InvalidConfig)?;
        Self::new_on(cfg, shared)
    }

    /// 在指定 D3D11 设备上创建 AMD AMF 硬件解码器（校验 AMD 适配器与硬件 NV12/DX11 能力，
    /// 绑定共享设备、应用低延迟属性并执行 `AMFComponent::Init`）。
    pub fn new_on(cfg: AmfDecoderConfig, shared: Arc<SharedDevice>) -> Result<Self> {
        let caps = probe_amf_decode(cfg.codec, &shared).map_err(Error::from)?;
        if !caps.supported {
            return Err(AmfDecError::Unsupported(format!(
                "AMD AMF 不支持在适配器 '{}' 上硬解 {:?}",
                shared.adapter_info().description,
                cfg.codec
            ))
            .into());
        }
        let init_size = cfg.frame_size.to_even();
        if init_size.width == 0 || init_size.height == 0 {
            return Err(AmfDecError::Unsupported(format!(
                "声明尺寸非法：{}x{}",
                cfg.frame_size.width, cfg.frame_size.height
            ))
            .into());
        }
        if init_size.width > caps.max_width
            || init_size.height > caps.max_height
            || (caps.min_width > 0 && init_size.width < caps.min_width)
            || (caps.min_height > 0 && init_size.height < caps.min_height)
        {
            return Err(AmfDecError::Unsupported(format!(
                "声明尺寸 {}x{} 超出 AMF 硬件解码能力范围 {}x{}..={}x{}",
                init_size.width,
                init_size.height,
                caps.min_width,
                caps.min_height,
                caps.max_width,
                caps.max_height
            ))
            .into());
        }
        let _ = cfg.max_resolution;

        let lib = loader::lib().map_err(Error::from)?;
        let ctx = lib.create_context().map_err(Error::from)?;
        // SAFETY: `shared.device()` 由下方 `TextureRing` 保活至 `ctx` 完全销毁后。
        unsafe { ctx.init_dx11(shared.device().as_raw()) }.map_err(Error::from)?;
        let comp = lib
            .create_decoder_component_owned(&ctx, cfg.codec)
            .map_err(Error::from)?;

        let tuning = AmfTuning::from_env();
        tracing::info!("AMF 调参：{tuning:?}");
        comp.apply_decoder_properties(tuning).map_err(Error::from)?;

        comp.init(
            AMF_SURFACE_NV12,
            init_size.width as i32,
            init_size.height as i32,
        )
        .map_err(Error::from)?;

        tracing::info!(
            "AMF 解码器就绪：{:?} ({})，适配器 '{}'，初始化 {}x{}，上限 {}x{}，low_latency={}",
            cfg.codec,
            decoder_component_id_str(cfg.codec),
            shared.adapter_info().description,
            init_size.width,
            init_size.height,
            caps.max_width,
            caps.max_height,
            tuning.low_latency,
        );

        Ok(Self {
            codec: cfg.codec,
            caps,
            tuning,
            comp: Some(comp),
            ctx: Some(ctx),
            initialized: true,
            out: OutputQueue::new(),
            ring: Some(TextureRing::new(shared)),
            gate: SyncGate::new(),
            cnt: AmfCounters::default(),
        })
    }

    /// 累计被丢弃的画面数（多产出 / 入口孤儿 / 超时、flush 或错误丢弃）。
    pub fn dropped_frames(&self) -> u64 {
        self.gate.dropped_total()
    }

    fn maybe_log_diag(&self) {
        match log_due(self.cnt.packets) {
            LogDue::Info => tracing::info!("{}", self.cnt.summary()),
            LogDue::Debug => tracing::debug!("{}", self.cnt.summary()),
            LogDue::No => {}
        }
    }

    fn flush_component(&self) -> Result<()> {
        if !self.initialized {
            return Ok(());
        }
        if let Some(comp) = &self.comp {
            let st = comp.flush();
            if st != AMF_OK {
                if is_device_fatal_code(st) {
                    return Err(AmfDecError::Amf {
                        call: "AMFComponent::Flush",
                        code: st,
                    }
                    .into());
                }
                tracing::warn!("AMF：AMFComponent::Flush 返回 {} ({st})", status_name(st));
            }
        }
        Ok(())
    }

    /// 超时或码流错误统一收口：清队列、置 `waiting_keyframe = true`、强制 `AMFComponent::Flush()`、
    /// 返回 `Ok(DecodeOutput::NeedKeyframe)`（若 `Flush` 遇设备致命错返回 `Err`）。
    fn reset_and_fail_state(&mut self) -> Result<DecodeOutput> {
        let (_verdict, plan) = on_timeout_or_error(&mut self.gate, &mut self.out);
        if plan.dropped_outputs > 0 {
            tracing::debug!(
                "AMF：复位收口丢弃 {} 张在途输出，确保零孤儿",
                plan.dropped_outputs
            );
        }
        if plan.must_flush_component {
            self.flush_component()?;
        }
        self.maybe_log_diag();
        Ok(DecodeOutput::NeedKeyframe)
    }

    /// 分配宿主 `AMFBuffer` 并拷入本包码流（由 `AmfPtr` RAII 守卫管理）。
    fn alloc_input_buffer(&self, data: &[u8]) -> Result<AmfPtr> {
        let ctx = self
            .ctx
            .as_ref()
            .ok_or_else(|| Error::Decoder("AMF 上下文已释放".into()))?;
        let buf = ctx.alloc_host_buffer(data.len()).map_err(Error::from)?;
        // SAFETY: `buf.as_raw()` 为刚分配的有效 `AMFBuffer*`（槽 24 `GetSize`、槽 25 `GetNative`）。
        let (native, cap) = unsafe {
            let get_native: FnBufferGetNative = vtbl_fn(buf.as_raw(), VTBL_BUFFER_GET_NATIVE);
            let get_size: FnBufferGetSize = vtbl_fn(buf.as_raw(), VTBL_BUFFER_GET_SIZE);
            (get_native(buf.as_raw()), get_size(buf.as_raw()))
        };
        if native.is_null() || cap < data.len() {
            return Err(Error::Decoder(format!(
                "AMFBuffer 宿主内存无效：ptr_null={} cap={cap} need={}",
                native.is_null(),
                data.len()
            )));
        }
        // SAFETY: `native` 非空且容量 `cap >= data.len()`，两段内存不重叠。
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), native.cast::<u8>(), data.len());
            let set_pts: FnDataSetPts = vtbl_fn(buf.as_raw(), VTBL_DATA_SET_PTS);
            set_pts(buf.as_raw(), self.cnt.packets as amf_pts);
        }
        Ok(buf)
    }

    /// 若上一次 `Terminate + Init` 回退未能完成初始化，在收到新关键帧时重新初始化组件。
    fn ensure_initialized(&mut self) -> ReinitOutcome {
        if self.initialized {
            return ReinitOutcome::Ok;
        }
        let Some(comp) = self.comp.as_ref() else {
            return ReinitOutcome::Fatal(Error::Decoder("AMF 解码组件已释放".into()));
        };
        if let Err(e) = comp.apply_decoder_properties(self.tuning) {
            return if e.is_device_fatal() {
                ReinitOutcome::Fatal(e.into())
            } else {
                ReinitOutcome::Stream(e.to_string())
            };
        }
        match comp.init(AMF_SURFACE_NV12, 0, 0) {
            Ok(()) => {
                self.initialized = true;
                ReinitOutcome::Ok
            }
            Err(e) if e.is_device_fatal() => ReinitOutcome::Fatal(e.into()),
            Err(e) => ReinitOutcome::Stream(e.to_string()),
        }
    }

    /// 响应 `AMF_RESOLUTION_CHANGED`：
    /// 1. 在 `Flush()` 之前优先读取 `AMF_VIDEO_DECODER_CURRENT_SIZE`（避免部分驱动 `Flush` 后清零尺寸），
    ///    若缺失/非正则在 `Flush()` 后补读一次；
    /// 2. 依 `AMF_API_Reference.md:4372` 先 `Flush()` 清空旧分辨率在途帧并清空 `OutputQueue`；
    /// 3. 校验能力上下限后调用 `AMFComponent::ReInit(w, h)`，失败依次尝试 `ReInit(0, 0)` 与
    ///    `Terminate + 重新设属性 + Init`（对齐 `core/Result.h:91`），保持 `!initialized => waiting_keyframe`。
    fn reinit_for_resolution_change(&mut self) -> ReinitOutcome {
        let Some(comp) = self.comp.as_ref() else {
            return ReinitOutcome::Fatal(Error::Decoder("AMF 解码组件已释放".into()));
        };
        let fatal = |call, code| ReinitOutcome::Fatal(AmfDecError::Amf { call, code }.into());

        let pre_size = comp
            .get_size_property(AMF_VIDEO_DECODER_CURRENT_SIZE_W)
            .filter(|s| s.width > 0 && s.height > 0);

        let st_flush = comp.flush();
        if st_flush != AMF_OK && is_device_fatal_code(st_flush) {
            return fatal("AMFComponent::Flush", st_flush);
        }
        let dropped = self.out.clear();
        self.gate.note_orphans(dropped);

        let cur_size =
            pre_size.or_else(|| comp.get_size_property(AMF_VIDEO_DECODER_CURRENT_SIZE_W));
        let (target_w, target_h) = match resolve_reinit_size(
            cur_size,
            self.caps.min_width,
            self.caps.min_height,
            self.caps.max_width,
            self.caps.max_height,
        ) {
            Ok(sz) => sz,
            Err(msg) => return ReinitOutcome::Fatal(AmfDecError::Unsupported(msg).into()),
        };

        for (w, h, label) in [
            (target_w, target_h, "AMFComponent::ReInit"),
            (0, 0, "AMFComponent::ReInit(0,0)"),
        ] {
            if label.ends_with("(0,0)") && (target_w, target_h) == (0, 0) {
                break;
            }
            let st = comp.reinit(w, h);
            if st == AMF_OK {
                tracing::info!(codec = ?self.codec, width = w, height = h, "AMF：{label} 重建完成");
                return ReinitOutcome::Ok;
            }
            if is_device_fatal_code(st) {
                return fatal(label, st);
            }
        }

        // 回退至 `core/Result.h:91` 路径：Terminate → 重设属性 → Init
        let st_term = comp.terminate();
        self.initialized = false;
        if st_term != AMF_OK && is_device_fatal_code(st_term) {
            return fatal("AMFComponent::Terminate", st_term);
        }
        if let Err(e) = comp.apply_decoder_properties(self.tuning) {
            return if e.is_device_fatal() {
                ReinitOutcome::Fatal(e.into())
            } else {
                ReinitOutcome::Stream(e.to_string())
            };
        }
        match comp.init(AMF_SURFACE_NV12, target_w, target_h) {
            Ok(()) => {
                self.initialized = true;
                tracing::info!(
                    codec = ?self.codec,
                    width = target_w,
                    height = target_h,
                    "AMF：AMF_RESOLUTION_CHANGED 经 Terminate+Init 重建完成"
                );
                ReinitOutcome::Ok
            }
            Err(e) if e.is_device_fatal() => ReinitOutcome::Fatal(e.into()),
            Err(e) => ReinitOutcome::Stream(e.to_string()),
        }
    }

    /// 把单张 `QueryOutput` 返回的 `AMFData` 拷进 `TextureRing` 并推入 `OutputQueue`。
    fn accept_output(&mut self, data: AmfPtr) -> std::result::Result<(), CopySurfaceError> {
        let ctx = self
            .ctx
            .as_ref()
            .ok_or_else(|| CopySurfaceError::Fatal(Error::Decoder("AMF 上下文已释放".into())))?;
        let ring = self
            .ring
            .as_mut()
            .ok_or_else(|| CopySurfaceError::Fatal(Error::Decoder("AMF 纹理环已释放".into())))?;
        match copy_output_to_ring(data, ctx, ring) {
            Ok((texture, width, height)) => {
                self.cnt.copy_ok += 1;
                let evicted = self.out.push(Produced {
                    texture,
                    width,
                    height,
                });
                if evicted > 0 {
                    self.gate.note_orphans(evicted);
                    tracing::debug!("AMF：输出队列溢出，丢弃 {evicted} 张最旧画面");
                }
                Ok(())
            }
            Err(e) => {
                self.cnt.copy_err += 1;
                Err(e)
            }
        }
    }

    /// 在 `SubmitInput` 遇到 `AMF_INPUT_FULL` / `AMF_DECODER_NO_FREE_SURFACES` / `AMF_REPEAT` 时，
    /// 执行一次非阻塞 `QueryOutput` 释放输出池，防止单线程同步解码死锁。
    fn try_drain_one_output(&mut self, loop_state: &mut AmfLoopState) -> DrainOutcome {
        let Some(comp) = self.comp.as_ref() else {
            return DrainOutcome::Fatal(Error::Decoder("AMF 解码组件已释放".into()));
        };
        let (st, data_opt) = comp.query_output();
        match loop_state.on_drain_query_result(st, data_opt.is_some()) {
            DrainQueryDecision::OutputReady { res_updated } => {
                if res_updated {
                    self.cnt.res_changes += 1;
                }
                let Some(data) = data_opt else {
                    return DrainOutcome::Empty;
                };
                match self.accept_output(data) {
                    Ok(()) => DrainOutcome::GotFrame,
                    Err(CopySurfaceError::Fatal(e)) => DrainOutcome::Fatal(e),
                    Err(CopySurfaceError::Stream(msg)) => DrainOutcome::Stream(msg),
                }
            }
            DrainQueryDecision::NoOutputYet => {
                drop(data_opt);
                DrainOutcome::Empty
            }
            DrainQueryDecision::ReinitAndResubmit => {
                self.cnt.res_changes += 1;
                drop(data_opt);
                DrainOutcome::ReinitAndResubmit
            }
            DrainQueryDecision::DeviceFatal(code) => {
                drop(data_opt);
                DrainOutcome::Fatal(
                    AmfDecError::Amf {
                        call: "AMFComponent::QueryOutput",
                        code,
                    }
                    .into(),
                )
            }
            DrainQueryDecision::StreamFail { reason, code } => {
                drop(data_opt);
                DrainOutcome::Stream(format!("{reason}：{} ({code})", status_name(code)))
            }
        }
    }

    fn fail_fatal(&mut self, err: Error) -> Result<DecodeOutput> {
        let _ = on_timeout_or_error(&mut self.gate, &mut self.out);
        self.maybe_log_diag();
        Err(err)
    }

    /// 触发分辨率重建；成功返回 `Ok(())` 让调用方重交本包，否则返回待直接透传的 `DecodeOutput` 结果。
    fn handle_reinit(
        &mut self,
        stage: &'static str,
    ) -> std::result::Result<(), Result<DecodeOutput>> {
        match self.reinit_for_resolution_change() {
            ReinitOutcome::Ok => Ok(()),
            ReinitOutcome::Fatal(e) => Err(self.fail_fatal(e)),
            ReinitOutcome::Stream(msg) => {
                tracing::warn!("AMF：{stage} 分辨率重建失败，等待关键帧：{msg}");
                Err(self.reset_and_fail_state())
            }
        }
    }

    /// 执行一次背压抽帧：`Ok(true)` 表示触发了分辨率重建须从 `'packet` 重交，`Ok(false)` 继续当前提交循环，
    /// `Err(res)` 表示本包立即收口返回。
    fn handle_drain_step(
        &mut self,
        loop_state: &mut AmfLoopState,
        stage: &'static str,
    ) -> std::result::Result<bool, Result<DecodeOutput>> {
        match self.try_drain_one_output(loop_state) {
            DrainOutcome::GotFrame | DrainOutcome::Empty => Ok(false),
            DrainOutcome::ReinitAndResubmit => {
                self.handle_reinit(stage)?;
                Ok(true)
            }
            DrainOutcome::Fatal(e) => Err(self.fail_fatal(e)),
            DrainOutcome::Stream(msg) => {
                tracing::warn!("AMF：{stage} 抽帧失败，复位等待关键帧：{msg}");
                Err(self.reset_and_fail_state())
            }
        }
    }

    /// 单缓冲触发 `AMF_REPEAT`（多帧包）时，拿到首张输出后做一次有界非阻塞抽空（最多 `OUTPUT_QUEUE_CAP` 次），
    /// 避免剩余帧滞留到下一次 `decode()` 导致错位 1 帧；后续由 `SyncGate::finish` 仅交出最新帧并计数丢弃。
    fn drain_multi_frame_tail(
        &mut self,
        loop_state: &mut AmfLoopState,
    ) -> std::result::Result<bool, Result<DecodeOutput>> {
        for _ in 0..OUTPUT_QUEUE_CAP {
            match self.try_drain_one_output(loop_state) {
                DrainOutcome::GotFrame => {}
                DrainOutcome::Empty => break,
                DrainOutcome::ReinitAndResubmit => {
                    self.handle_reinit("多帧尾抽空")?;
                    return Ok(true);
                }
                DrainOutcome::Fatal(e) => return Err(self.fail_fatal(e)),
                DrainOutcome::Stream(msg) => {
                    tracing::warn!("AMF：多帧尾抽空失败，复位等待关键帧：{msg}");
                    return Err(self.reset_and_fail_state());
                }
            }
        }
        Ok(false)
    }
}

impl Decoder for AmfDecoder {
    fn decode(
        &mut self,
        data: &[u8],
        kind: FrameKind,
        _deadline_ts: Timestamp,
    ) -> Result<DecodeOutput> {
        // 1. 入口先清孤儿输出，杜绝上一帧残留错配
        let orphans = self.out.clear();
        self.gate.note_orphans(orphans);
        if orphans > 0 {
            tracing::warn!("AMF：decode 入口发现 {orphans} 个孤儿输出，已丢弃");
        }

        // 2. 先于 `gate.admit` 校验包长上限，避免非法巨包提前清掉 `waiting_keyframe`
        let _ = u32::try_from(data.len())
            .map_err(|_| Error::InvalidFrame("码流包超过 4 GiB".into()))?;

        let is_idr = kind == FrameKind::Idr;
        match self.gate.admit(is_idr, data.is_empty()) {
            Admit::Feed => {}
            Admit::SkipNeedKeyframe => return Ok(DecodeOutput::NeedKeyframe),
            Admit::SkipNothing => return Ok(DecodeOutput::Nothing),
        }
        let _ = self.gate.take_discontinuity();
        self.cnt.packets += 1;

        if !self.initialized {
            match self.ensure_initialized() {
                ReinitOutcome::Ok => {}
                ReinitOutcome::Fatal(e) => return self.fail_fatal(e),
                ReinitOutcome::Stream(msg) => {
                    tracing::warn!("AMF：延迟重新初始化失败，保持等待关键帧：{msg}");
                    let _ = on_timeout_or_error(&mut self.gate, &mut self.out);
                    self.maybe_log_diag();
                    return Ok(DecodeOutput::NeedKeyframe);
                }
            }
        }

        let input_buf = match self.alloc_input_buffer(data) {
            Ok(b) => b,
            Err(e) => return self.fail_fatal(e),
        };
        let started = Instant::now();
        let mut loop_state = AmfLoopState::new(is_idr);

        'packet: loop {
            // --- 阶段 A：SubmitInput（遇 INPUT_FULL / NO_FREE_SURFACES 先抽输出防死锁）---
            let mut submit_null = false;
            loop {
                self.cnt.submit_calls += 1;
                let st = {
                    let comp = self
                        .comp
                        .as_ref()
                        .ok_or_else(|| Error::Decoder("AMF 解码组件已释放".into()))?;
                    comp.submit_input(if submit_null { None } else { Some(&input_buf) })
                };
                match loop_state.on_submit_result(st, started.elapsed()) {
                    SubmitDecision::Submitted { res_updated } => {
                        if res_updated {
                            self.cnt.res_changes += 1;
                        }
                        break;
                    }
                    SubmitDecision::NeedMoreInput => break 'packet,
                    SubmitDecision::DrainAndRetrySubmit => {
                        self.cnt.input_full_retries += 1;
                        match self.handle_drain_step(&mut loop_state, "背压") {
                            Ok(true) => continue 'packet,
                            Ok(false) => backoff_yield(),
                            Err(res) => return res,
                        }
                    }
                    SubmitDecision::DrainAndSubmitNull => {
                        match self.handle_drain_step(&mut loop_state, "AMF_REPEAT") {
                            Ok(true) => continue 'packet,
                            Ok(false) => {
                                submit_null = true;
                                backoff_yield();
                            }
                            Err(res) => return res,
                        }
                    }
                    SubmitDecision::ReinitAndRetrySubmit => {
                        self.cnt.res_changes += 1;
                        match self.handle_reinit("SubmitInput") {
                            Ok(()) => continue 'packet,
                            Err(res) => return res,
                        }
                    }
                    SubmitDecision::Timeout { code } => {
                        self.cnt.sync_timeouts += 1;
                        tracing::warn!(
                            "AMF：SubmitInput 超时（{} / {code}，耗时 {:?}），Flush 并等待关键帧",
                            status_name(code),
                            started.elapsed()
                        );
                        return self.reset_and_fail_state();
                    }
                    SubmitDecision::DeviceFatal(code) => {
                        let err = AmfDecError::Amf {
                            call: "AMFComponent::SubmitInput",
                            code,
                        };
                        tracing::warn!("AMF：设备致命错误：{err}");
                        return self.fail_fatal(err.into());
                    }
                    SubmitDecision::StreamFail { reason, code } => {
                        tracing::warn!(
                            "AMF：{reason}（{} / {code}），Flush 并等待关键帧",
                            status_name(code)
                        );
                        return self.reset_and_fail_state();
                    }
                }
            }

            // --- 阶段 B：QueryOutput（有界 yield 轮询，超时必 Flush 防孤儿）---
            loop {
                let (st, data_opt) = {
                    let comp = self
                        .comp
                        .as_ref()
                        .ok_or_else(|| Error::Decoder("AMF 解码组件已释放".into()))?;
                    comp.query_output()
                };
                match loop_state.on_query_result(st, data_opt.is_some(), started.elapsed()) {
                    QueryDecision::OutputReady { res_updated } => {
                        if res_updated {
                            self.cnt.res_changes += 1;
                        }
                        let Some(out_data) = data_opt else {
                            return self.reset_and_fail_state();
                        };
                        match self.accept_output(out_data) {
                            Ok(()) => {
                                if loop_state.repeat_submits() > 0 {
                                    match self.drain_multi_frame_tail(&mut loop_state) {
                                        Ok(true) => continue 'packet,
                                        Ok(false) => {}
                                        Err(res) => return res,
                                    }
                                }
                                break 'packet;
                            }
                            Err(CopySurfaceError::Fatal(e)) => {
                                tracing::warn!("AMF：表面提取/拷贝致命失败：{e}");
                                return self.fail_fatal(e);
                            }
                            Err(CopySurfaceError::Stream(msg)) => {
                                tracing::warn!("AMF：表面提取/拷贝失败，Flush 并等待关键帧：{msg}");
                                return self.reset_and_fail_state();
                            }
                        }
                    }
                    QueryDecision::YieldRetryQuery { res_updated } => {
                        if res_updated {
                            self.cnt.res_changes += 1;
                        }
                        self.cnt.query_repeats += 1;
                        drop(data_opt);
                        backoff_yield();
                    }
                    QueryDecision::NeedMoreInput => {
                        drop(data_opt);
                        break 'packet;
                    }
                    QueryDecision::ReinitAndResubmit => {
                        self.cnt.res_changes += 1;
                        drop(data_opt);
                        match self.handle_reinit("QueryOutput") {
                            Ok(()) => continue 'packet,
                            Err(res) => return res,
                        }
                    }
                    QueryDecision::Timeout { code } => {
                        self.cnt.sync_timeouts += 1;
                        drop(data_opt);
                        tracing::warn!(
                            "AMF：QueryOutput 超时（{} / {code}，耗时 {:?}），Flush 并等待关键帧",
                            status_name(code),
                            started.elapsed()
                        );
                        return self.reset_and_fail_state();
                    }
                    QueryDecision::DeviceFatal(code) => {
                        drop(data_opt);
                        let err = AmfDecError::Amf {
                            call: "AMFComponent::QueryOutput",
                            code,
                        };
                        tracing::warn!("AMF：设备致命错误：{err}");
                        return self.fail_fatal(err.into());
                    }
                    QueryDecision::StreamFail { reason, code } => {
                        drop(data_opt);
                        tracing::warn!(
                            "AMF：{reason}（{} / {code}），Flush 并等待关键帧",
                            status_name(code)
                        );
                        return self.reset_and_fail_state();
                    }
                }
            }
        }

        let (verdict, dropped) = self.gate.finish(&mut self.out);
        self.maybe_log_diag();
        if dropped > 0 {
            tracing::debug!("AMF：单包产出多张画面，丢弃 {dropped} 张旧画面，仅交出最新");
        }
        Ok(match verdict {
            Verdict::Frame(p) => DecodeOutput::Frame(DecodedFrame {
                // 纹理由 TextureRing 持有：仅交出借用指针，不转移 COM 引用计数（与 MF / NVDEC / oneVPL 一致）。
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
        self.flush_component()
    }
}

impl Drop for AmfDecoder {
    /// Drop 顺序（无 panic、无阻塞）：
    /// 1. 输出诊断汇总（`tracing::info!`）；
    /// 2. 销毁 `AMFComponent`（`Terminate` + `Release`）；
    /// 3. 销毁 `AMFContext`（`Terminate` + `Release`）；
    /// 4. 清空 `OutputQueue` 并释放 `TextureRing`（保活 `Arc<SharedDevice>` 到 AMF 销毁之后）；
    /// 5. `rc_d3d11::bump_decoder_epoch()`（通知渲染器清 SRV 缓存）。
    fn drop(&mut self) {
        tracing::info!("{}", self.cnt.summary());
        drop(self.comp.take());
        drop(self.ctx.take());
        self.out.clear();
        drop(self.ring.take());
        rc_d3d11::bump_decoder_epoch();
    }
}

#[cfg(test)]
#[path = "decoder_tests.rs"]
mod tests;
