//! NVDEC 同步解码后端：cuvid parser（回调同线程同步触发）→ CUDA 显存 → D3D11 Y/UV 分平面纹理环。
//!
//! # 契约（方案文档 §3.2“同步后端契约”）
//! - `supports_pipelined_decode() == false`，只经 [`Decoder::decode`] 工作；
//! - 每次 `decode()` 恰好返回一个结果：0 张→`Nothing`/`NeedKeyframe`；多张→最新一张，其余丢弃并计数；
//!   裁决逻辑在平台无关的 `rc_decode_sync::output_queue`（有单测），本文件只负责 FFI 接线；
//! - `decode()` 入口先清空输出队列，任何错误路径都不留孤儿输出；
//! - `deadline_ts`：本后端没有任何等待点（`cuvidParseVideoData` 与 `cuvidMapVideoFrame64` 都是同步完成的，
//!   不存在“有界等待”可与之挂钩），且 `deadline_ts` 来自会话时钟、与本地主机时钟不可比，所以与 MF 一致：
//!   不读取、不比较，也就不产生 `Error::Timeout`；延迟由管线自己的截止逻辑兜底。
//!
//! # 线程模型
//! - `Decoder: Send`：创建线程与使用/Drop 线程可以不同。所有 CUDA / cuvid 调用都发生在
//!   `cuCtxPushCurrent … cuCtxPopCurrent` 之间（[`CtxGuard`]，RAII）；`decode()` 在整个 parse 期间持有一次 push，
//!   三个 parser 回调因此直接运行在“当前上下文已就绪”的前提下，不再重复 push；
//! - parser 的三个回调**只在 `decode()` 内的 `cuvidParseVideoData` 调用线程上同步触发**，不新增线程，
//!   所以回调状态 [`CbState`] 无需任何锁（见该结构的安全性说明）。
//!
//! # Drop 顺序（有测试覆盖的纯逻辑部分见 `rc-decode-sync` 的 `output_queue_tests.rs`；完整顺序由真机 `#[ignore]` 用例覆盖）
//! 0. push 失败则跳过 2–4、6，仅 `cuCtxDestroy_v2`（见 `Drop` 文档）。
//! 1. `cuCtxPushCurrent`；置 `shutting_down`（回调变空操作）；
//! 2. `cuvidDestroyVideoParser`；
//! 3. `cuvidDestroyDecoder`；
//! 4. 全部 `cuGraphicsUnregisterResource`；
//! 5. 释放 `PlanarTextureRing`（环纹理对）与输出队列里的纹理引用；
//! 6. `cuStreamDestroy_v2`；
//! 7. `cuCtxPopCurrent`，`cuCtxDestroy_v2`（上下文由本解码器独占创建）；
//! 8. 释放回调状态；最后 `rc_d3d11::bump_decoder_epoch()`（渲染器据此清 SRV 缓存）。
//!
//! Drop 不阻塞、不持锁（仅有本解码器私有且无竞争的注册表互斥）、不 panic（全部错误只记日志）。
//!
//! # CUDA → D3D11 拷贝（真机高风险点，D2b 在 3080 Ti 上验证）
//! 见 [`crate::interop`] 的模块文档：UV 平面起点依据与目的 `CUarray` 形状的运行时查询/分类。

#![allow(unsafe_code)]

use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex};

use rc_d3d11::{PlanarTextureRing, SharedDevice};
use rc_decode::{DecodeOutput, DecodedFrame, Decoder};
use rc_decode_sync::output_queue::{Admit, SyncGate, Verdict};
use rc_types::{Error, FrameKind, Result, Timestamp};
use windows::core::Interface;
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};

use crate::abi::*;
use crate::callbacks::{cb_decode, cb_display, cb_sequence, CbState};
use crate::codec::codec_to_cuvid;
use crate::cuda_util::{lock, CbError, CtxGuard, Regs};
use crate::diag::{
    admit_payload, finalize_parse_output, flush_cb_drops, log_due, DisplayMode, LogDue,
    PacketClock, Tuning,
};
use crate::error::{check, classify_device_error, is_device_fatal, NvdecError};
use crate::keyed_handles::KeyedHandles;
use crate::loader::{self, NvdecLib};
use crate::{probe_nvdec, NvdecConfig};

/// parser 的 `ulMaxNumDecodeSurfaces` 初值：取最小，由 SequenceCallback 返回协商值覆盖。
const PARSER_INITIAL_SURFACES: u32 = 1;
/// parser 时钟频率（Hz）。时间戳仅作透传（零重排、`ulMaxDisplayDelay = 0` 不依赖其排序）。
const PARSER_CLOCK_RATE: u32 = 1_000_000;

/// NVDEC 同步解码器（`rc_decode::Decoder`）。构造见 [`NvdecDecoder::new`]。
pub struct NvdecDecoder {
    lib: &'static NvdecLib,
    ctx: CUcontext,
    stream: CUstream,
    parser: CUvideoparser,
    state: NonNull<CbState>,
    gate: SyncGate,
    clock: PacketClock,
}

// SAFETY: 解码器可被移交给别的线程使用/Drop：CUDA 上下文是进程级对象，所有 CUDA 调用都经
// `CtxGuard` push/pop 绑定到当前线程；`CbState` 只在持有 `&mut self` 时被访问；
// D3D11 COM 指针来自带多线程保护的 `SharedDevice`。
unsafe impl Send for NvdecDecoder {}

impl NvdecDecoder {
    /// 创建解码器：校验适配器 LUID 与 NVDEC 能力，建独占 CUDA 上下文/流/parser（解码器本体在首个序列头到来时创建）。
    pub fn new(cfg: NvdecConfig) -> Result<Self> {
        let shared = SharedDevice::for_decode().map_err(Error::InvalidConfig)?;
        Self::new_on(cfg, shared)
    }

    /// 在**指定**的 D3D11 设备上创建解码器（设备所在适配器必须有 CUDA 设备且 LUID 一致）。
    ///
    /// 生产路径始终经 [`NvdecDecoder::new`]（进程共享设备）；本入口仅供诊断工具在
    /// 主屏接核显、独显为副卡的机器上，用 `SharedDevice::create_for_vendor` 创建的 NVIDIA 设备
    /// 单独压测 NVDEC。
    pub fn new_on(cfg: NvdecConfig, shared: Arc<SharedDevice>) -> Result<Self> {
        let lib = loader::ready().map_err(Error::from)?;
        let luid = shared.adapter_info().luid;
        // 复用 D2a 探测：LUID 一致性校验 + 能力（含 NV12/8bit/4:2:0）。
        let caps = probe_nvdec(cfg.codec, luid).map_err(Error::from)?;
        if !caps.supported {
            return Err(NvdecError::Unsupported(format!("NVDEC 不支持 {:?}", cfg.codec)).into());
        }
        if cfg.frame_size.width > caps.max_width || cfg.frame_size.height > caps.max_height {
            return Err(NvdecError::Unsupported(format!(
                "声明尺寸 {}x{} 超出 NVDEC 上限 {}x{}",
                cfg.frame_size.width, cfg.frame_size.height, caps.max_width, caps.max_height
            ))
            .into());
        }
        let _ = cfg.max_resolution;

        let dev = cuda_device_of(lib, &shared)?;
        let mut ctx: CUcontext = ptr::null_mut();
        // SAFETY: `ctx` 为有效输出槽；`dev` 来自 `cuD3D11GetDevice`。成功后上下文被压入当前线程栈。
        check("cuCtxCreate_v2", unsafe {
            (lib.cuda.cu_ctx_create)(&mut ctx, 0, dev)
        })
        .map_err(Error::from)?;
        let mut popped: CUcontext = ptr::null_mut();
        // SAFETY: 弹出刚由 create 压入的上下文，保持线程上下文栈中性；`popped` 为有效输出槽。
        let pop = unsafe { (lib.cuda.cu_ctx_pop_current)(&mut popped) };
        if pop != CUDA_SUCCESS {
            // SAFETY: 上下文刚创建、无其它引用。
            unsafe {
                (lib.cuda.cu_ctx_destroy)(ctx);
            }
            return Err(check("cuCtxPopCurrent_v2", pop).unwrap_err().into());
        }

        let tuning = Tuning::from_env();
        tracing::info!("NVDEC 调参：{tuning:?}");
        let regs = Arc::new(Mutex::new(Regs {
            lib,
            handles: KeyedHandles::new(),
        }));
        let mut ring = PlanarTextureRing::new(Arc::clone(&shared));
        {
            let regs = Arc::clone(&regs);
            // 重建前钩子：旧纹理被丢弃之前先注销其 CUDA 注册（首次建环不触发，故新纹理另走惰性注册）。
            // 钩子只会在 display 回调内 `next_target` 里触发，此时上下文已 push。
            ring.set_before_rebuild(Box::new(move |_old| lock(&regs).unregister_all()));
        }
        let state = Box::new(CbState::new(
            lib,
            codec_to_cuvid(cfg.codec),
            caps,
            ring,
            regs,
            tuning,
        ));
        // 此后任何失败都靠 Drop 兜底清理（Drop 对空句柄安全）。
        let mut dec = Self {
            lib,
            ctx,
            stream: ptr::null_mut(),
            parser: ptr::null_mut(),
            state: NonNull::from(Box::leak(state)),
            gate: SyncGate::new(),
            clock: PacketClock::default(),
        };

        let _guard = CtxGuard::push(lib, ctx).map_err(Error::from)?;
        let mut stream: CUstream = ptr::null_mut();
        // SAFETY: `stream` 为有效输出槽；上下文已 push。
        check("cuStreamCreate", unsafe {
            (lib.cuda.cu_stream_create)(&mut stream, CU_STREAM_NON_BLOCKING)
        })
        .map_err(Error::from)?;
        dec.stream = stream;
        // SAFETY: 构造期单线程，尚无回调；`dec.state` 指向存活的 `CbState`。
        unsafe { (*dec.state.as_ptr()).stream = stream };

        let mut params = CUVIDPARSERPARAMS {
            CodecType: codec_to_cuvid(cfg.codec),
            ulMaxNumDecodeSurfaces: PARSER_INITIAL_SURFACES,
            ulClockRate: PARSER_CLOCK_RATE,
            ulErrorThreshold: 0,
            // 0 延迟：收到一个 picture 即回调 display，不为重排缓存。
            ulMaxDisplayDelay: tuning.max_display_delay,
            flags: pack_parser_flags(false, false),
            pUserData: dec.state.as_ptr().cast(),
            pfnSequenceCallback: Some(cb_sequence),
            pfnDecodePicture: Some(cb_decode),
            pfnDisplayPicture: Some(cb_display),
            ..Default::default()
        };
        let mut parser: CUvideoparser = ptr::null_mut();
        // SAFETY: `params` 完整初始化；`pUserData` 指向由本结构持有、地址固定的 `CbState`；
        // 三个回调均为 `extern "system"` 且不会让 panic 穿越；`parser` 为有效输出槽。
        check("cuvidCreateVideoParser", unsafe {
            (lib.cuvid.create_video_parser)(&mut parser, &mut params)
        })
        .map_err(Error::from)?;
        dec.parser = parser;
        tracing::info!(
            "NVDEC 解码器就绪：{:?}，适配器 LUID 0x{luid:016x}，NVDEC 引擎 {} 个，上限 {}x{}",
            cfg.codec,
            caps.num_nvdecs,
            caps.max_width,
            caps.max_height
        );
        drop(_guard);
        Ok(dec)
    }

    /// 累计被丢弃的画面数（多产出 / 队列溢出 / 解码序覆写 / 入口孤儿 / flush 丢弃）。
    pub fn dropped_frames(&self) -> u64 {
        self.gate.dropped_total()
    }

    fn state(&mut self) -> &mut CbState {
        // SAFETY: `state` 指向本结构独占持有的存活分配；`&mut self` 保证此刻没有回调在运行
        // （回调只在 `decode()` 的 parse 调用期间触发，且那时不会经此函数取引用）。
        unsafe { &mut *self.state.as_ptr() }
    }

    fn fail_state(&mut self) {
        // SAFETY: 无回调在运行（见 `state()`）；这里需要同时借用 `gate` 与 `CbState`，故直接经指针取引用。
        let st = unsafe { &mut *self.state.as_ptr() };
        flush_cb_drops(&mut self.gate, &mut st.dropped_in_cb);
        self.gate.fail(&mut st.out);
    }
}

/// 经 DXGI 适配器取对应的 CUDA 设备（`cuD3D11GetDevice`）。
fn cuda_device_of(lib: &NvdecLib, shared: &SharedDevice) -> Result<CUdevice> {
    let dxgi: IDXGIDevice = shared
        .device()
        .cast()
        .map_err(|e| Error::InvalidConfig(format!("D3D11 设备转 IDXGIDevice 失败：{e}")))?;
    // SAFETY: 对有效的 DXGI 设备取其适配器。
    let adapter: IDXGIAdapter = unsafe { dxgi.GetAdapter() }
        .map_err(|e| Error::InvalidConfig(format!("IDXGIDevice::GetAdapter 失败：{e}")))?;
    let mut dev: CUdevice = -1;
    // SAFETY: `adapter` 存活，其裸指针在调用期间有效；`dev` 为有效输出槽。
    let code = unsafe { (lib.cuda.cu_d3d11_get_device)(&mut dev, adapter.as_raw()) };
    if code != CUDA_SUCCESS {
        return Err(classify_device_error("cuD3D11GetDevice", code).into());
    }
    Ok(dev)
}

impl Decoder for NvdecDecoder {
    fn decode(
        &mut self,
        data: &[u8],
        kind: FrameKind,
        _deadline_ts: Timestamp,
    ) -> Result<DecodeOutput> {
        // 入口先清空：任何上一次留下的画面都不得被本次错配（正常情况下恒为 0）。
        let orphans = self.state().out.clear();
        self.gate.note_orphans(orphans);
        if orphans > 0 {
            tracing::warn!("NVDEC：decode 入口发现 {orphans} 个孤儿输出，已丢弃");
        }

        // 先校验包长上限再准入：即使遇到 >4 GiB 非法包也不会提前清除 `waiting_keyframe`。
        let (payload_size, admit) =
            admit_payload(&mut self.gate, kind == FrameKind::Idr, data.len())?;
        match admit {
            Admit::Feed => {}
            Admit::SkipNeedKeyframe => return Ok(DecodeOutput::NeedKeyframe),
            Admit::SkipNothing => return Ok(DecodeOutput::Nothing),
        }

        let _ctx = CtxGuard::push(self.lib, self.ctx).map_err(Error::from)?;
        self.state().err = None;

        // 依据：cuviddec.h——ENDOFPICTURE 表示包恰含一幅完整画面（本项目每包 = 一个 access unit）；
        // TIMESTAMP 下时间戳取单调递增的合成值（永不为 0），parser 不会把画面当成同一时刻。
        let mut flags = CUVID_PKT_TIMESTAMP;
        if self.state().tuning.end_of_picture {
            flags |= CUVID_PKT_ENDOFPICTURE;
        }
        // flush / 错误后只会放行 IDR（见 SyncGate::admit），而带 DISCONTINUITY 的 IDR 包会被 parser
        // 丢弃（真机实测），所以该标志只在非 IDR 包上才生效；IDR 本身就会让 parser 重置参考链。
        let discontinuity = self.gate.take_discontinuity();
        if discontinuity && kind != FrameKind::Idr {
            flags |= CUVID_PKT_DISCONTINUITY;
        }
        let ts = self.clock.advance();
        {
            let st = self.state();
            st.pending = None;
            st.cnt.packets += 1;
        }
        let mut packet = CUVIDSOURCEDATAPACKET {
            flags,
            payload_size,
            payload: data.as_ptr(),
            timestamp: ts,
        };
        // SAFETY: `parser` 有效；`packet` 在调用期间存活且 `payload` 指向 `data` 的 `payload_size` 字节；
        // 上下文已 push。回调经 `pUserData` 访问 `CbState`——此处只持有裸指针 `state_ptr`，
        // 没有活跃的 `&mut CbState`，满足 `CbState` 的无锁访问前提。
        let code = unsafe { (self.lib.cuvid.parse_video_data)(self.parser, &mut packet) };

        if code == CUDA_SUCCESS && self.state().tuning.display_mode == DisplayMode::DecodeOrder {
            self.state().show_pending();
        }
        if code != CUDA_SUCCESS {
            self.state().cnt.parse_nonzero += 1;
        }
        let err = self.state().err.take();
        match err {
            Some(CbError::Fatal(e)) => {
                self.fail_state();
                tracing::warn!("NVDEC：解码失败（致命）：{e}");
                return Err(e.into());
            }
            Some(CbError::Stream(msg)) => {
                self.fail_state();
                tracing::warn!("NVDEC：码流错误，等待关键帧：{msg}");
                return Ok(DecodeOutput::NeedKeyframe);
            }
            None => {}
        }
        if code != CUDA_SUCCESS {
            // 回调没报错但 parser 返回失败：码流损坏，按参考链断裂处理。
            self.fail_state();
            if is_device_fatal(code) {
                return Err(NvdecError::Cuda {
                    call: "cuvidParseVideoData",
                    code,
                }
                .into());
            }
            tracing::warn!(
                "NVDEC：cuvidParseVideoData 返回 {}，等待关键帧",
                crate::error::cuda_result_name(code)
            );
            return Ok(DecodeOutput::NeedKeyframe);
        }

        // SAFETY: 回调已全部返回；与 `state()` 同理取得唯一引用。
        let st = unsafe { &mut *self.state.as_ptr() };
        let initialized = !st.decoder.is_null();
        let (verdict, dropped) = finalize_parse_output(
            &mut self.gate,
            &mut st.out,
            initialized,
            &mut st.dropped_in_cb,
        );
        if !initialized {
            tracing::warn!(
                "NVDEC：parser 尚未建立 CUvideodecoder（未收到完整序列头），保持等待关键帧"
            );
        }
        if matches!(verdict, Verdict::Nothing | Verdict::NeedKeyframe) {
            st.cnt.empty_packets += 1;
        }
        match log_due(st.cnt.packets) {
            LogDue::Info => tracing::info!("{}", st.cnt.summary()),
            LogDue::Debug => tracing::debug!("{}", st.cnt.summary()),
            LogDue::No => {}
        }
        if dropped > 0 {
            if initialized {
                tracing::debug!("NVDEC：一个包产出多张画面，丢弃 {dropped} 张旧画面，仅交出最新");
            } else {
                tracing::debug!("NVDEC：解码器未就绪，清空 {dropped} 张残留输出");
            }
        }
        Ok(match verdict {
            Verdict::Frame(p) => DecodeOutput::Frame(DecodedFrame {
                // 纹理由纹理环持有：只交出借用指针，不转移引用计数（与 MF 一致）。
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
        // 同步后端没有在途硬件工作：丢弃已排队输出并置 `waiting_keyframe = true`（以及 `discontinuity` 标记）。
        // 随后 `SyncGate::admit` 仅放行下一个 IDR；IDR 包本身不发 `CUVID_PKT_DISCONTINUITY`
        // （真机实测带该标志的 IDR 会被 parser 丢弃，IDR 自身即复位参考链；该标志仅保留给非 IDR 路径）。
        self.fail_state();
        Ok(())
    }
}

impl Drop for NvdecDecoder {
    /// 顺序见模块文档“Drop 顺序”。不 panic、不阻塞。
    ///
    /// 若 `cuCtxPushCurrent` 失败（上下文已失效等），**跳过一切依赖当前上下文的调用**
    /// （parser/decoder/注销/stream 的销毁），只做 `cuCtxDestroy_v2`（不要求上下文为当前，
    /// 会连带回收其下全部 CUDA 资源），再释放 Rust 侧内存并 bump epoch。
    fn drop(&mut self) {
        let lib = self.lib;
        // SAFETY: `ctx` 是本解码器创建的上下文，尚未销毁。
        let pushed = unsafe { (lib.cuda.cu_ctx_push_current)(self.ctx) } == CUDA_SUCCESS;
        if !pushed {
            tracing::warn!(
                "NVDEC：Drop 时 cuCtxPushCurrent_v2 失败，跳过依赖上下文的清理，仅销毁上下文"
            );
        }
        self.state().shutting_down = true;
        tracing::info!("{}", self.state().cnt.summary());
        // 2. parser：宿主侧对象，销毁不依赖当前 CUDA 上下文，故 push 失败时也尽力销毁
        // （`shutting_down` 已置位，销毁期间若再触发回调也是空操作）。失败只记日志，
        // 最坏泄漏这一个宿主侧 parser 对象，不会产生悬垂回调（回调状态在其后才释放，
        // 且 parser 不会再被喂数据）。
        if !self.parser.is_null() {
            // SAFETY: `parser` 由 `cuvidCreateVideoParser` 创建且仅在此销毁一次。
            let code = unsafe { (lib.cuvid.destroy_video_parser)(self.parser) };
            if code != CUDA_SUCCESS {
                tracing::warn!(
                    "NVDEC：cuvidDestroyVideoParser 返回 {}（pushed={pushed}），可能泄漏一个 parser",
                    crate::error::cuda_result_name(code)
                );
            }
        }
        if pushed {
            let st = self.state();
            // 3. decoder
            st.destroy_decoder();
            // 4. 全部注销（环纹理释放之前）
            lock(&st.regs).unregister_all();
            // 6. stream（先于 pop；环纹理在下面第 5 步之后释放，与文档顺序等价：注销已完成）
            if !self.stream.is_null() {
                // SAFETY: `stream` 由 `cuStreamCreate` 创建且仅在此销毁一次；上下文已 push。
                let code = unsafe { (lib.cuda.cu_stream_destroy)(self.stream) };
                if code != CUDA_SUCCESS {
                    tracing::warn!(
                        "NVDEC：cuStreamDestroy_v2 返回 {}",
                        crate::error::cuda_result_name(code)
                    );
                }
            }
            let mut popped: CUcontext = ptr::null_mut();
            // SAFETY: 与上面成功的 push 配对。
            unsafe {
                (lib.cuda.cu_ctx_pop_current)(&mut popped);
            }
        }
        // 句柄已失效/已销毁：置空，之后只剩 Rust 侧释放。
        self.parser = ptr::null_mut();
        self.stream = ptr::null_mut();
        let destroy_ctx = |ctx| {
            // SAFETY: 上下文不再是当前，且其下资源已按上面分支销毁或将随之回收；只销毁这一次。
            let code = unsafe { (lib.cuda.cu_ctx_destroy)(ctx) };
            if code != CUDA_SUCCESS {
                tracing::warn!(
                    "NVDEC：cuCtxDestroy_v2 返回 {}",
                    crate::error::cuda_result_name(code)
                );
            }
        };
        if !pushed {
            // push 失败路径：先销毁上下文（连带回收其下 CUDA 资源与注册），再释放 D3D 环纹理，
            // 避免在“注册仍存活”的状态下先释放 D3D 资源。
            destroy_ctx(self.ctx);
        }
        {
            let st = self.state();
            if !pushed {
                st.decoder = ptr::null_mut();
                lock(&st.regs).forget_all();
            }
            // 5. 输出队列与环纹理（成功路径：CUDA 侧注册已注销；失败路径：上下文已销毁）
            st.out.clear();
            st.ring = None;
        }
        if pushed {
            destroy_ctx(self.ctx);
        }
        // 8. 回调状态与世代号
        // SAFETY: `state` 来自 `Box::leak`，此处唯一一次收回；parser 已销毁（或随上下文失效），不会再有回调。
        drop(unsafe { Box::from_raw(self.state.as_ptr()) });
        rc_d3d11::bump_decoder_epoch();
    }
}

#[cfg(test)]
#[path = "decoder_tests.rs"]
mod tests;
