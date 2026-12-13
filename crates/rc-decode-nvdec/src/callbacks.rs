//! cuvid parser 回调状态与 `extern "system"` 入口。
//!
//! 本模块由 [`crate::decoder::NvdecDecoder`] 内部使用：三个回调只在 `decode()` 内的
//! `cuvidParseVideoData` 调用线程上同步触发，并经 [`guarded`] 捕获所有 panic，防止跨越 FFI 边界。

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex};

use rc_d3d11::PlanarTextureRing;
use rc_decode_sync::output_queue::OutputQueue;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

use crate::abi::*;
use crate::cuda_util::{fatal_or_stream, CbError, MappedFrame, Regs};
use crate::diag::{record_pending, Counters, DisplayMode, Pending, Tuning};
use crate::error::{check, is_device_fatal, NvdecError};
use crate::frame_copy::copy_into_pair;
use crate::interop::{ceil_even, visible_rect, SourceLayout};
use crate::loader::NvdecLib;
use crate::NvdecCaps;

/// `cuvidCreateDecoder` 的输出表面数（每帧在 display 回调内同步映射→拷贝→解映射，2 足够）。
const OUTPUT_SURFACES: u32 = 2;
/// cuvid 允许的解码表面数上限。
const MAX_DECODE_SURFACES: u32 = 32;

/// 一张已拷进环纹理的画面。
pub(crate) struct Produced {
    pub(crate) texture: ID3D11Texture2D,
    pub(crate) width: u32,
    pub(crate) height: u32,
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
/// 该结构由 [`crate::decoder::NvdecDecoder`] 通过 `Box::into_raw` 持有（地址固定），以裸指针作为
/// `pUserData` 交给 parser。它被访问的时刻只有两种：
/// 1. 三个回调——只在 `decode()` 里 `cuvidParseVideoData` 的调用线程上同步触发，此时 `decode()` 自己
///    不持有任何指向该结构的引用（只持裸指针）；
/// 2. `decode()` / `flush()` / `Drop` 在 parse 调用之外——这些方法要求 `&mut self`，与回调互斥。
///
/// 因此任一时刻至多一个活跃的 `&mut CbState`。
pub(crate) struct CbState {
    pub(crate) lib: &'static NvdecLib,
    pub(crate) cuvid_codec: u32,
    pub(crate) stream: CUstream,
    pub(crate) caps: NvdecCaps,
    pub(crate) decoder: CUvideodecoder,
    seq: Option<SeqKey>,
    pub(crate) ring: Option<PlanarTextureRing>,
    pub(crate) regs: Arc<Mutex<Regs>>,
    pub(crate) out: OutputQueue<Produced>,
    pub(crate) err: Option<CbError>,
    /// 当前可见区域 `(left, top, width, height)` 与表面高度（`ceil_even(coded_h)`）。
    visible: Option<((u32, u32, u32, u32), u32)>,
    pub(crate) shutting_down: bool,
    /// 诊断计数器（decode 线程私有）。
    pub(crate) cnt: Counters,
    /// 运行期调参（默认值即生产默认）。
    pub(crate) tuning: Tuning,
    /// 解码顺序模式：本包最近一次 PictureDecode 解出的画面。
    pub(crate) pending: Option<Pending>,
    /// 回调内累计丢弃的画面数（`out.push` 队列溢出 + `DecodeOrder` 覆写待显帧），
    /// 在 `decode()` 收口/错误路径中归零并合并进 `SyncGate::note_orphans`。
    pub(crate) dropped_in_cb: u64,
}

impl CbState {
    pub(crate) fn new(
        lib: &'static NvdecLib,
        cuvid_codec: u32,
        caps: NvdecCaps,
        ring: PlanarTextureRing,
        regs: Arc<Mutex<Regs>>,
        tuning: Tuning,
    ) -> Self {
        Self {
            lib,
            cuvid_codec,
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
            dropped_in_cb: 0,
        }
    }

    pub(crate) fn fail(&mut self, e: CbError) {
        if self.err.is_none() {
            self.err = Some(e);
        }
    }

    pub(crate) fn destroy_decoder(&mut self) {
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
            let next = Pending {
                picture_index: p.CurrPicIdx,
                progressive: p.field_pic_flag == 0,
                top_field_first: p.bottom_field_flag == 0,
            };
            if record_pending(&mut self.pending, self.tuning.display_mode, next) {
                self.dropped_in_cb += 1;
            }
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
    pub(crate) fn show_pending(&mut self) {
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
                    self.dropped_in_cb += evicted as u64;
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
/// `user` 必须是 [`crate::decoder::NvdecDecoder`] 创建 parser 时传入的 `CbState` 指针，且调用发生在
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

pub(crate) unsafe extern "system" fn cb_sequence(
    user: *mut c_void,
    fmt: *mut CUVIDEOFORMAT,
) -> i32 {
    // SAFETY: parser 保证 `fmt` 在回调期间有效；`user` 满足 `guarded` 的前置条件。
    unsafe {
        guarded(user, |st| match fmt.as_ref() {
            Some(f) => st.on_sequence(f),
            None => 0,
        })
    }
}

pub(crate) unsafe extern "system" fn cb_decode(user: *mut c_void, pic: *mut CUVIDPICPARAMS) -> i32 {
    // SAFETY: 同上。
    unsafe { guarded(user, |st| st.on_decode(pic)) }
}

pub(crate) unsafe extern "system" fn cb_display(
    user: *mut c_void,
    info: *mut CUVIDPARSERDISPINFO,
) -> i32 {
    // SAFETY: 同上；`info` 为空表示 parser 的 EOS 通知（不含画面），按成功处理。
    unsafe {
        guarded(user, |st| match info.as_ref() {
            Some(i) => st.on_display(i),
            None => 1,
        })
    }
}
