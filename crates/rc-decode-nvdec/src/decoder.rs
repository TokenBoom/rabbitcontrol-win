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

use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex};

use rc_d3d11::{PlanarTextureRing, SharedDevice};
use rc_decode::{DecodeOutput, DecodedFrame, Decoder};
use rc_types::{Error, FrameKind, Result, Timestamp};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};

use crate::abi::*;
use crate::codec::codec_to_cuvid;
use crate::cuda_util::{fatal_or_stream, lock, CbError, CtxGuard, MappedFrame, Regs};
use crate::diag::{log_due, Counters, DisplayMode, LogDue, PacketClock, Pending, Tuning};
use crate::error::{check, classify_device_error, is_device_fatal, NvdecError};
use crate::frame_copy::copy_into_pair;
use crate::interop::{ceil_even, visible_rect, SourceLayout};
use crate::keyed_handles::KeyedHandles;
use crate::loader::{self, NvdecLib};
use crate::{probe_nvdec, NvdecCaps, NvdecConfig};
use rc_decode_sync::output_queue::{Admit, OutputQueue, SyncGate, Verdict};

/// parser 的 `ulMaxNumDecodeSurfaces` 初值：取最小，由 SequenceCallback 返回协商值覆盖。
const PARSER_INITIAL_SURFACES: u32 = 1;
/// parser 时钟频率（Hz）。时间戳仅作透传（零重排、`ulMaxDisplayDelay = 0` 不依赖其排序）。
const PARSER_CLOCK_RATE: u32 = 1_000_000;
/// `cuvidCreateDecoder` 的输出表面数（每帧在 display 回调内同步映射→拷贝→解映射，2 足够）。
const OUTPUT_SURFACES: u32 = 2;
/// cuvid 允许的解码表面数上限。
const MAX_DECODE_SURFACES: u32 = 32;

/// 一张已拷进环纹理的画面。
struct Produced {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
}

/// 序列参数键：相同则复用 decoder，不同则销毁重建。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SeqKey {
    coded_w: u32,
    coded_h: u32,
    surfaces: u32,
    rect: (u32, u32, u32, u32),
}

/// 回调共享状态。
///
/// # 安全性（无锁访问的依据）
/// 该结构由 [`NvdecDecoder`] 通过 `Box::into_raw` 持有（地址固定），以裸指针作为 `pUserData` 交给 parser。
/// 它被访问的时刻只有两种：
/// 1. 三个回调——只在 `decode()` 里 `cuvidParseVideoData` 的调用线程上同步触发，此时 `decode()` 自己
///    不持有任何指向该结构的引用（只持裸指针）；
/// 2. `decode()` / `flush()` / `Drop` 在 parse 调用之外——这些方法要求 `&mut self`，与回调互斥。
///
/// 因此任一时刻至多一个活跃的 `&mut CbState`。
struct CbState {
    lib: &'static NvdecLib,
    cuvid_codec: u32,
    stream: CUstream,
    caps: NvdecCaps,
    decoder: CUvideodecoder,
    seq: Option<SeqKey>,
    ring: Option<PlanarTextureRing>,
    regs: Arc<Mutex<Regs>>,
    out: OutputQueue<Produced>,
    err: Option<CbError>,
    /// 当前可见区域 `(left, top, width, height)` 与表面高度（`ceil_even(coded_h)`）。
    visible: Option<((u32, u32, u32, u32), u32)>,
    shutting_down: bool,
    /// 诊断计数器（decode 线程私有）。
    cnt: Counters,
    /// 运行期调参（默认值即生产默认）。
    tuning: Tuning,
    /// 解码顺序模式：本包最近一次 PictureDecode 解出的画面。
    pending: Option<Pending>,
}

impl CbState {
    fn fail(&mut self, e: CbError) {
        if self.err.is_none() {
            self.err = Some(e);
        }
    }

    fn destroy_decoder(&mut self) {
        if !self.decoder.is_null() {
            // SAFETY: `decoder` 由 `cuvidCreateDecoder` 创建且仅在此销毁一次；调用方已 push 上下文。
            let code = unsafe { (self.lib.cuvid.destroy_decoder)(self.decoder) };
            if code != CUDA_SUCCESS {
                tracing::warn!(
                    "NVDEC：cuvidDestroyDecoder 返回 {}",
                    crate::error::cuda_result_name(code)
                );
            }
            self.decoder = ptr::null_mut();
        }
        self.seq = None;
        self.visible = None;
    }

    /// SequenceCallback：创建/重建 `CUvideodecoder`。返回 0 失败，≥1 为协商的解码表面数。
    fn on_sequence(&mut self, f: &CUVIDEOFORMAT) -> i32 {
        if self.shutting_down {
            return 0;
        }
        self.cnt.sequence_cb += 1;
        if f.codec != self.cuvid_codec {
            self.fail(CbError::Fatal(NvdecError::Unsupported(format!(
                "码流 codec {} 与解码器 codec {} 不符",
                f.codec, self.cuvid_codec
            ))));
            return 0;
        }
        if f.chroma_format != CUDA_VIDEO_CHROMA_FORMAT_420
            || f.bit_depth_luma_minus8 != 0
            || f.bit_depth_chroma_minus8 != 0
        {
            self.fail(CbError::Fatal(NvdecError::Unsupported(format!(
                "仅支持 8bit 4:2:0：chroma_format={} luma_bd={} chroma_bd={}",
                f.chroma_format,
                f.bit_depth_luma_minus8 as u32 + 8,
                f.bit_depth_chroma_minus8 as u32 + 8
            ))));
            return 0;
        }
        let caps = self.caps;
        if f.coded_width > caps.max_width
            || f.coded_height > caps.max_height
            || f.coded_width < caps.min_width
            || f.coded_height < caps.min_height
        {
            self.fail(CbError::Fatal(NvdecError::Unsupported(format!(
                "码流尺寸 {}x{} 超出 NVDEC 能力 {}x{}..{}x{}",
                f.coded_width,
                f.coded_height,
                caps.min_width,
                caps.min_height,
                caps.max_width,
                caps.max_height
            ))));
            return 0;
        }
        let da = f.display_area;
        let rect = match visible_rect(
            da.left,
            da.top,
            da.right,
            da.bottom,
            f.coded_width,
            f.coded_height,
        ) {
            Ok(r) => r,
            Err(e) => {
                self.fail(CbError::Stream(e));
                return 0;
            }
        };
        // 至少 2 个解码表面（1 个表面在 `ulMaxDisplayDelay = 0` 下没有余量）；
        // 这个值既用于创建 decoder，也原样作为回调返回值交还 parser，二者必须一致。
        let surfaces = u32::from(f.min_num_decode_surfaces).clamp(2, MAX_DECODE_SURFACES);
        let key = SeqKey {
            coded_w: f.coded_width,
            coded_h: f.coded_height,
            surfaces,
            rect,
        };
        if !self.decoder.is_null() && self.seq == Some(key) {
            // 每个 IDR 前都会重复序列头：参数没变就复用，避免无谓重建。
            return surfaces as i32;
        }
        // 分辨率/格式变化：先销毁旧解码器再建新的（旧 decoder 的输出表面已全部映射/解映射完毕）。
        self.destroy_decoder();

        // 创建信息里 `display_area` 取整张编码表面、目标尺寸 = 编码尺寸：输出表面就是完整的
        // `coded_w × coded_h`（不缩放、不由驱动裁剪），可见区域由拷贝阶段自行裁剪
        // （与 NVIDIA 官方 NvDecoder 示例及 FFmpeg nvdec 的做法一致）。
        let mut info = CUVIDDECODECREATEINFO {
            ulWidth: f.coded_width,
            ulHeight: f.coded_height,
            ulNumDecodeSurfaces: surfaces,
            CodecType: self.cuvid_codec,
            ChromaFormat: CUDA_VIDEO_CHROMA_FORMAT_420,
            ulCreationFlags: CUDA_VIDEO_CREATE_PREFER_CUVID,
            bitDepthMinus8: 0,
            ulMaxWidth: f.coded_width,
            ulMaxHeight: f.coded_height,
            display_area: CuvidRect16 {
                left: 0,
                top: 0,
                right: f.coded_width.min(i16::MAX as u32) as i16,
                bottom: f.coded_height.min(i16::MAX as u32) as i16,
            },
            OutputFormat: CUDA_VIDEO_SURFACE_FORMAT_NV12,
            DeinterlaceMode: CUDA_VIDEO_DEINTERLACE_WEAVE,
            ulTargetWidth: f.coded_width,
            ulTargetHeight: f.coded_height,
            ulNumOutputSurfaces: OUTPUT_SURFACES,
            ..Default::default()
        };
        let mut dec: CUvideodecoder = ptr::null_mut();
        // SAFETY: `info` 是完整初始化的 `CUVIDDECODECREATEINFO`；`dec` 为有效输出槽；
        // `decode()` 在 parse 期间已 push 本解码器的上下文，`vidLock` 为空（单线程使用）。
        let code = unsafe { (self.lib.cuvid.create_decoder)(&mut dec, &mut info) };
        if let Err(e) = check("cuvidCreateDecoder", code) {
            self.fail(CbError::Fatal(e));
            return 0;
        }
        self.decoder = dec;
        self.seq = Some(key);
        self.visible = Some((rect, ceil_even(f.coded_height)));
        tracing::info!(
            "NVDEC：创建解码器 coded {}x{} 可见 {}x{}@({},{}) 解码表面 {} 输出表面 {OUTPUT_SURFACES}",
            f.coded_width,
            f.coded_height,
            rect.2,
            rect.3,
            rect.0,
            rect.1,
            surfaces
        );
        // 返回值 = 实际创建的 `ulNumDecodeSurfaces`（≥2，parser 据此覆盖初始的 1）。
        info.ulNumDecodeSurfaces as i32
    }

    /// PictureDecode 回调：把 parser 给出的图片参数原样交给 `cuvidDecodePicture`。
    fn on_decode(&mut self, pic: *mut CUVIDPICPARAMS) -> i32 {
        if self.shutting_down {
            return 0;
        }
        self.cnt.decode_cb += 1;
        if self.decoder.is_null() {
            self.fail(CbError::Stream("尚未收到序列头（缺 SPS/VPS）".into()));
            return 0;
        }
        // SAFETY: `decoder` 有效；`pic` 由 parser 提供，在本回调期间有效且可写。
        let code = unsafe { (self.lib.cuvid.decode_picture)(self.decoder, pic) };
        if code == CUDA_SUCCESS {
            // SAFETY: `pic` 在回调期间有效（见上）。
            let p = unsafe { &*pic };
            self.pending = Some(Pending {
                picture_index: p.CurrPicIdx,
                progressive: p.field_pic_flag == 0,
                top_field_first: p.bottom_field_flag == 0,
            });
            return 1;
        }
        let e = NvdecError::Cuda {
            call: "cuvidDecodePicture",
            code,
        };
        self.fail(if is_device_fatal(code) {
            CbError::Fatal(e)
        } else {
            CbError::Stream(e.to_string())
        });
        0
    }

    /// PictureDisplay 回调：映射 → 拷贝进环纹理 → 解映射（所有路径成对）→ 入有界输出队列。
    fn on_display(&mut self, info: &CUVIDPARSERDISPINFO) -> i32 {
        if self.shutting_down {
            return 0;
        }
        self.cnt.display_cb += 1;
        if info.picture_index < 0 {
            // parser 的“跳过帧”通知，没有可映射的表面。
            self.cnt.display_negative += 1;
            return 1;
        }
        if self.tuning.display_mode == DisplayMode::DecodeOrder {
            // 解码顺序模式：画面由 `show_pending` 在 parse 返回后输出，parser 的（可能被
            // 重排/显示延迟压住的）display 通知只计数，避免同一画面重复输出。
            self.cnt.display_ignored += 1;
            return 1;
        }
        let p = Pending {
            picture_index: info.picture_index,
            progressive: info.progressive_frame != 0,
            top_field_first: info.top_field_first != 0,
        };
        self.emit(p)
    }

    /// 解码顺序模式：parse 返回后把本包刚解出的画面拷出并入队。
    fn show_pending(&mut self) {
        if let Some(p) = self.pending.take() {
            if !self.shutting_down && self.err.is_none() {
                self.emit(p);
            }
        }
    }

    /// 拷贝并入队；失败写 `err`。返回 parser 回调返回值（1 成功 / 0 失败）。
    fn emit(&mut self, p: Pending) -> i32 {
        match self.copy_frame(p) {
            Ok(frame) => {
                self.cnt.copy_ok += 1;
                let evicted = self.out.push(frame);
                if evicted > 0 {
                    tracing::debug!("NVDEC：输出队列溢出，丢弃 {evicted} 张最旧画面");
                }
                1
            }
            Err(e) => {
                self.cnt.copy_err += 1;
                self.fail(e);
                0
            }
        }
    }

    fn copy_frame(&mut self, pend: Pending) -> std::result::Result<Produced, CbError> {
        let (rect, surface_h) = self
            .visible
            .ok_or_else(|| CbError::Stream("display 回调早于序列回调".into()))?;
        if self.decoder.is_null() {
            return Err(CbError::Stream("display 回调时解码器不存在".into()));
        }
        let lib = self.lib;
        if self.tuning.ctx_sync {
            // 依据：cuvidDecodePicture 在 cuvid 内部流上异步完成，cuvidMapVideoFrame 靠
            // `output_stream` 与之排序；我们的流是 NON_BLOCKING，不与 legacy 默认流隐式同步。
            // 为排除“拷贝早于解码完成而读到旧表面（内容滞后）”的任何可能，map 前用
            // `cuCtxSynchronize` 等上下文内全部流（含 cuvid 内部流）完成。同步后端本就每帧
            // `cuStreamSynchronize`，额外代价是解码本身的时长（1080p 约 1–2 ms）。
            // SAFETY: 上下文已 push。
            check("cuCtxSynchronize", unsafe {
                (lib.cuda.cu_ctx_synchronize)()
            })
            .map_err(CbError::Fatal)?;
        }
        // 依据：NVIDIA NvDecoder.cpp——progressive_frame / top_field_first 取自 display 信息，
        // `output_stream` 与随后拷贝所用的是同一条流（此处即 `self.stream`，H1 已满足）。
        let mut proc = CUVIDPROCPARAMS {
            progressive_frame: i32::from(pend.progressive),
            top_field_first: i32::from(pend.top_field_first),
            output_stream: self.stream,
            ..Default::default()
        };
        let mut dptr = 0u64;
        let mut pitch = 0u32;
        // SAFETY: `decoder` 有效；各出参为有效槽；`proc` 完整初始化；上下文已 push。
        let code = unsafe {
            (lib.cuvid.map_video_frame64)(
                self.decoder,
                pend.picture_index,
                &mut dptr,
                &mut pitch,
                &mut proc,
            )
        };
        check("cuvidMapVideoFrame64", code).map_err(|e| fatal_or_stream(e, code))?;
        // 成功映射后必须配对解映射：守卫保证任一返回路径都执行。
        let _mapped = MappedFrame {
            lib,
            decoder: self.decoder,
            dptr,
        };

        let (left, top, width, height) = rect;
        let target = self
            .ring
            .as_mut()
            .ok_or_else(|| CbError::Fatal(NvdecError::Other("纹理环已释放".into())))?
            .next_target(width, height)
            .map_err(|e| CbError::Fatal(NvdecError::Other(format!("纹理环分配失败：{e}"))))?;
        let src = SourceLayout {
            pitch: pitch as usize,
            surface_height: surface_h,
            crop_left: left,
            crop_top: top,
            width,
            height,
        };
        copy_into_pair(self.lib, self.stream, &self.regs, &target, dptr, &src)?;
        Ok(Produced {
            // 对外的帧纹理是 Y 纹理；UV 同伴挂在 Y 纹理私有数据上，由 `rc_d3d11::planar_uv_of` 查询。
            texture: target.y,
            width,
            height,
        })
    }
}

// ---- parser 回调（`extern "system"`，不得有 panic 穿越 FFI）----

/// 在回调里取得状态并执行 `f`；panic 被捕获并转成致命错误标志。
///
/// # Safety
/// `user` 必须是 [`NvdecDecoder`] 创建 parser 时传入的 `CbState` 指针，且调用发生在
/// `decode()` 内的 `cuvidParseVideoData` 调用线程上（见 [`CbState`] 的安全性说明）。
unsafe fn guarded(user: *mut c_void, f: impl FnOnce(&mut CbState) -> i32) -> i32 {
    let Some(state) = NonNull::new(user.cast::<CbState>()) else {
        return 0;
    };
    // 只经 `NonNull` 取引用：`&mut` 的生命周期严格限定在闭包内，catch 之后不再使用它，
    // 失败标记时重新从指针取得新的独占引用。
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: 见函数级 Safety：此刻不存在别的活跃引用。
        let st = unsafe { &mut *state.as_ptr() };
        f(st)
    }));
    match result {
        Ok(v) => v,
        Err(_) => {
            // SAFETY: 同上；闭包已随 panic 展开结束，旧的 `&mut` 已失效。
            let st = unsafe { &mut *state.as_ptr() };
            st.fail(CbError::Fatal(NvdecError::Other(
                "parser 回调内部 panic".into(),
            )));
            0
        }
    }
}

unsafe extern "system" fn cb_sequence(user: *mut c_void, fmt: *mut CUVIDEOFORMAT) -> i32 {
    // SAFETY: parser 保证 `fmt` 在回调期间有效；`user` 满足 `guarded` 的前置条件。
    unsafe {
        guarded(user, |st| match fmt.as_ref() {
            Some(f) => st.on_sequence(f),
            None => 0,
        })
    }
}

unsafe extern "system" fn cb_decode(user: *mut c_void, pic: *mut CUVIDPICPARAMS) -> i32 {
    // SAFETY: 同上。
    unsafe { guarded(user, |st| st.on_decode(pic)) }
}

unsafe extern "system" fn cb_display(user: *mut c_void, info: *mut CUVIDPARSERDISPINFO) -> i32 {
    // SAFETY: 同上；`info` 为空表示 parser 的 EOS 通知（不含画面），按成功处理。
    unsafe {
        guarded(user, |st| match info.as_ref() {
            Some(i) => st.on_display(i),
            None => 1,
        })
    }
}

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
        let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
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
        let state = Box::new(CbState {
            lib,
            cuvid_codec: codec_to_cuvid(cfg.codec),
            stream: ptr::null_mut(),
            caps,
            decoder: ptr::null_mut(),
            seq: None,
            ring: Some(ring),
            regs,
            out: OutputQueue::new(),
            err: None,
            visible: None,
            shutting_down: false,
            cnt: Counters::default(),
            tuning,
            pending: None,
        });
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

    /// 累计被丢弃的画面数（多产出 / 入口孤儿 / flush 丢弃）。
    pub fn dropped_frames(&self) -> u64 {
        self.gate.dropped_total()
    }

    fn state(&mut self) -> &mut CbState {
        // SAFETY: `state` 指向本结构独占持有的存活分配；`&mut self` 保证此刻没有回调在运行
        // （回调只在 `decode()` 的 parse 调用期间触发，且那时不会经此函数取引用）。
        unsafe { &mut *self.state.as_ptr() }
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

        match self.gate.admit(kind == FrameKind::Idr, data.is_empty()) {
            Admit::Feed => {}
            Admit::SkipNeedKeyframe => return Ok(DecodeOutput::NeedKeyframe),
            Admit::SkipNothing => return Ok(DecodeOutput::Nothing),
        }
        let payload_size = u32::try_from(data.len())
            .map_err(|_| Error::InvalidFrame("码流包超过 4 GiB".into()))?;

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
        let (verdict, dropped) = self.gate.finish(&mut st.out);
        if matches!(verdict, Verdict::Nothing | Verdict::NeedKeyframe) {
            st.cnt.empty_packets += 1;
        }
        match log_due(st.cnt.packets) {
            LogDue::Info => tracing::info!("{}", st.cnt.summary()),
            LogDue::Debug => tracing::debug!("{}", st.cnt.summary()),
            LogDue::No => {}
        }
        if dropped > 0 {
            tracing::debug!("NVDEC：一个包产出多张画面，丢弃 {dropped} 张旧画面，仅交出最新");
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
        // 同步后端没有在途硬件工作：丢弃已排队输出、等关键帧，下一个包带 DISCONTINUITY 让 parser 复位跨包状态。
        self.fail_state();
        Ok(())
    }
}

impl NvdecDecoder {
    fn fail_state(&mut self) {
        // SAFETY: 无回调在运行（见 `state()`）；这里需要同时借用 `gate` 与 `out`，故直接经指针取引用。
        let st = unsafe { &mut *self.state.as_ptr() };
        self.gate.fail(&mut st.out);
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
