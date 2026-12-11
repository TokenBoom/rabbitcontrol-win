//! NVDEC 同步解码后端：cuvid parser（回调同线程同步触发）→ CUDA 显存 → D3D11 NV12 纹理环。
//!
//! # 契约（方案文档 §3.2“同步后端契约”）
//! - `supports_pipelined_decode() == false`，只经 [`Decoder::decode`] 工作；
//! - 每次 `decode()` 恰好返回一个结果：0 张→`Nothing`/`NeedKeyframe`；多张→最新一张，其余丢弃并计数；
//!   裁决逻辑在平台无关的 [`crate::output_queue`]（有单测），本文件只负责 FFI 接线；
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
//! # Drop 顺序（有测试覆盖的纯逻辑部分见 `output_queue_tests.rs`；完整顺序由真机 `#[ignore]` 用例覆盖）
//! 1. `cuCtxPushCurrent`；置 `shutting_down`（回调变空操作）；
//! 2. `cuvidDestroyVideoParser`；
//! 3. `cuvidDestroyDecoder`；
//! 4. 全部 `cuGraphicsUnregisterResource`；
//! 5. 释放 `TextureRing`（环纹理）与输出队列里的纹理引用；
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
use std::sync::{Arc, Mutex, MutexGuard};

use rc_d3d11::{SharedDevice, TextureRing};
use rc_decode::{DecodeOutput, DecodedFrame, Decoder};
use rc_types::{Error, FrameKind, Result, Timestamp};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Resource, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};

use crate::abi::*;
use crate::codec::codec_to_cuvid;
use crate::error::{check, classify_device_error, is_device_fatal, NvdecError};
use crate::interop::{
    ceil_even, classify_chroma, classify_first, plan_copies, visible_rect, ArrayDesc, ArrayShape,
    CopyOp, DstArray, FirstArray, SourceLayout,
};
use crate::loader::{self, NvdecLib};
use crate::output_queue::{Admit, KeyedHandles, OutputQueue, SyncGate, Verdict};
use crate::{probe_nvdec, NvdecCaps, NvdecConfig};

/// parser 的 `ulMaxNumDecodeSurfaces` 初值：取最小，由 SequenceCallback 返回协商值覆盖。
const PARSER_INITIAL_SURFACES: u32 = 1;
/// parser 时钟频率（Hz）。时间戳仅作透传（零重排、`ulMaxDisplayDelay = 0` 不依赖其排序）。
const PARSER_CLOCK_RATE: u32 = 1_000_000;
/// `cuvidCreateDecoder` 的输出表面数（每帧在 display 回调内同步映射→拷贝→解映射，2 足够）。
const OUTPUT_SURFACES: u32 = 2;
/// cuvid 允许的解码表面数上限。
const MAX_DECODE_SURFACES: u32 = 32;

/// 回调里发生的错误（首个错误胜出）。
#[derive(Debug)]
enum CbError {
    /// 这一包码流有问题（参考链断裂 / 缺序列头）：回 `NeedKeyframe`。
    Stream(String),
    /// 不可恢复：设备/上下文/不支持的格式：回 `Err`，由工厂重建或降级。
    Fatal(NvdecError),
}

/// 已注册的环纹理。
struct Reg {
    res: CUgraphicsResource,
    /// 首次拷贝时查询得到的目的数组形状。
    shape: Option<ArrayShape>,
}

/// 注册表：环纹理指针 → `CUgraphicsResource`。
struct Regs {
    lib: &'static NvdecLib,
    handles: KeyedHandles<Reg>,
}

// SAFETY: `CUgraphicsResource` 仅是不透明句柄；它只在持有对应 CUDA 上下文（push）的线程上被使用，
// 且整个注册表被 `Mutex` 串行化。重建钩子（要求 `Send`）与解码线程不会并发访问。
unsafe impl Send for Regs {}

impl Regs {
    /// 注销全部已注册资源。调用前必须已把本解码器的上下文设为当前。
    fn unregister_all(&mut self) {
        for reg in self.handles.drain() {
            // SAFETY: `reg.res` 由 `cuGraphicsD3D11RegisterResource` 成功返回且从未注销过
            // （`drain` 保证每个句柄只出现一次）；调用方已 push 上下文。
            let code = unsafe { (self.lib.cuda.cu_graphics_unregister_resource)(reg.res) };
            if code != CUDA_SUCCESS {
                tracing::warn!(
                    "NVDEC：cuGraphicsUnregisterResource 返回 {}",
                    crate::error::cuda_result_name(code)
                );
            }
        }
    }
}

fn lock(regs: &Mutex<Regs>) -> MutexGuard<'_, Regs> {
    regs.lock().unwrap_or_else(|e| e.into_inner())
}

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
    ring: Option<TextureRing>,
    regs: Arc<Mutex<Regs>>,
    out: OutputQueue<Produced>,
    err: Option<CbError>,
    /// 当前可见区域 `(left, top, width, height)` 与表面高度（`ceil_even(coded_h)`）。
    visible: Option<((u32, u32, u32, u32), u32)>,
    shutting_down: bool,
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
        let surfaces = u32::from(f.min_num_decode_surfaces).clamp(1, MAX_DECODE_SURFACES);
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
        surfaces as i32
    }

    /// PictureDecode 回调：把 parser 给出的图片参数原样交给 `cuvidDecodePicture`。
    fn on_decode(&mut self, pic: *mut CUVIDPICPARAMS) -> i32 {
        if self.shutting_down {
            return 0;
        }
        if self.decoder.is_null() {
            self.fail(CbError::Stream("尚未收到序列头（缺 SPS/VPS）".into()));
            return 0;
        }
        // SAFETY: `decoder` 有效；`pic` 由 parser 提供，在本回调期间有效且可写。
        let code = unsafe { (self.lib.cuvid.decode_picture)(self.decoder, pic) };
        if code == CUDA_SUCCESS {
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
        match self.copy_frame(info) {
            Ok(frame) => {
                let evicted = self.out.push(frame);
                if evicted > 0 {
                    tracing::debug!("NVDEC：输出队列溢出，丢弃 {evicted} 张最旧画面");
                }
                1
            }
            Err(e) => {
                self.fail(e);
                0
            }
        }
    }

    fn copy_frame(&mut self, info: &CUVIDPARSERDISPINFO) -> std::result::Result<Produced, CbError> {
        let (rect, surface_h) = self
            .visible
            .ok_or_else(|| CbError::Stream("display 回调早于序列回调".into()))?;
        if self.decoder.is_null() {
            return Err(CbError::Stream("display 回调时解码器不存在".into()));
        }
        let lib = self.lib;
        let mut proc = CUVIDPROCPARAMS {
            progressive_frame: info.progressive_frame,
            top_field_first: info.top_field_first,
            output_stream: self.stream,
            ..Default::default()
        };
        let mut dptr = 0u64;
        let mut pitch = 0u32;
        // SAFETY: `decoder` 有效；各出参为有效槽；`proc` 完整初始化；上下文已 push。
        let code = unsafe {
            (lib.cuvid.map_video_frame64)(
                self.decoder,
                info.picture_index,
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
        self.copy_into_texture(&target, dptr, &src)?;
        Ok(Produced {
            texture: target,
            width,
            height,
        })
    }

    /// 把 `dptr` 指向的 cuvid NV12 表面拷进已（惰性）注册的环纹理，并在交出前 `cuStreamSynchronize`。
    fn copy_into_texture(
        &mut self,
        target: &ID3D11Texture2D,
        dptr: u64,
        src: &SourceLayout,
    ) -> std::result::Result<(), CbError> {
        let lib = self.lib;
        let stream = self.stream;
        let regs_arc = Arc::clone(&self.regs);
        let mut regs = lock(&regs_arc);
        // 环纹理在首次建环或重建后才出现新指针：按指针惰性注册（重建前钩子已注销旧的全部句柄）。
        let key = target.as_raw() as usize;
        let reg = regs
            .handles
            .get_or_insert_with(key, || register_texture(lib, target))
            .map_err(CbError::Fatal)?;
        let mut res = reg.res;

        // SAFETY: `res` 是有效的已注册资源；上下文已 push；`stream` 有效。
        check("cuGraphicsMapResources", unsafe {
            (lib.cuda.cu_graphics_map_resources)(1, &mut res, stream)
        })
        .map_err(CbError::Fatal)?;
        let _unmap = UnmapResource { lib, res, stream };

        let mut arr0: CUarray = ptr::null_mut();
        // SAFETY: 资源已映射；`arr0` 为有效输出槽。
        check("cuGraphicsSubResourceGetMappedArray", unsafe {
            (lib.cuda.cu_graphics_sub_resource_get_mapped_array)(&mut arr0, res, 0, 0)
        })
        .map_err(CbError::Fatal)?;

        let shape = match reg.shape {
            Some(s) => s,
            None => {
                let s = query_array_shape(lib, res, arr0, src.width, src.height)
                    .map_err(|m| CbError::Fatal(NvdecError::Unsupported(m)))?;
                reg.shape = Some(s);
                s
            }
        };
        let arr1 = if shape == ArrayShape::Planar {
            let mut a: CUarray = ptr::null_mut();
            // SAFETY: 资源已映射；`a` 为有效输出槽。
            check("cuGraphicsSubResourceGetMappedArray(UV)", unsafe {
                (lib.cuda.cu_graphics_sub_resource_get_mapped_array)(&mut a, res, 1, 0)
            })
            .map_err(CbError::Fatal)?;
            a
        } else {
            ptr::null_mut()
        };

        let ops = plan_copies(shape, src).map_err(|m| CbError::Fatal(NvdecError::Other(m)))?;
        for op in &ops {
            let array = match op.dst {
                DstArray::Index0 => arr0,
                DstArray::Index1 => arr1,
            };
            memcpy_to_array(lib, stream, dptr, src.pitch, op, array).map_err(CbError::Fatal)?;
        }
        // 交出纹理前必须等拷贝完成：渲染线程随后会直接采样这张纹理。
        // SAFETY: `stream` 有效。
        check("cuStreamSynchronize", unsafe {
            (lib.cuda.cu_stream_synchronize)(stream)
        })
        .map_err(CbError::Fatal)?;
        Ok(())
    }
}

fn fatal_or_stream(e: NvdecError, code: i32) -> CbError {
    if is_device_fatal(code) {
        CbError::Fatal(e)
    } else {
        CbError::Stream(e.to_string())
    }
}

fn register_texture(
    lib: &NvdecLib,
    texture: &ID3D11Texture2D,
) -> std::result::Result<Reg, NvdecError> {
    let resource: ID3D11Resource = texture
        .cast()
        .map_err(|e| NvdecError::Other(format!("纹理转 ID3D11Resource 失败：{e}")))?;
    let mut res: CUgraphicsResource = ptr::null_mut();
    // SAFETY: `resource` 存活，其裸指针在调用期间有效；纹理由共享设备创建且 misc flags 为 0
    // （无 shared/keyed-mutex）；上下文已 push。注册句柄由 `Regs` 持有直到注销。
    check("cuGraphicsD3D11RegisterResource", unsafe {
        (lib.cuda.cu_graphics_d3d11_register_resource)(
            &mut res,
            resource.as_raw(),
            CU_GRAPHICS_REGISTER_FLAGS_NONE,
        )
    })?;
    Ok(Reg { res, shape: None })
}

/// 查询并分类 D3D11 NV12 纹理映射出的 `CUarray` 形状；描述符以 info 日志输出（真机高风险点）。
fn query_array_shape(
    lib: &NvdecLib,
    res: CUgraphicsResource,
    arr0: CUarray,
    w: u32,
    h: u32,
) -> std::result::Result<ArrayShape, String> {
    let d0 = describe(lib, arr0).map_err(|e| e.to_string())?;
    tracing::info!("NVDEC：D3D11 NV12 纹理 {w}x{h} 映射的 CUarray[0] 描述符 = {d0:?}");
    match classify_first(&d0, w, h)? {
        FirstArray::Tall => {
            tracing::info!("NVDEC：目的数组形状 = 单个 H*3/2 高数组（SingleTall）");
            Ok(ArrayShape::SingleTall)
        }
        FirstArray::NeedChroma => {
            let mut a1: CUarray = ptr::null_mut();
            // SAFETY: 调用方已映射 `res`；`a1` 为有效输出槽。
            check("cuGraphicsSubResourceGetMappedArray(UV)", unsafe {
                (lib.cuda.cu_graphics_sub_resource_get_mapped_array)(&mut a1, res, 1, 0)
            })
            .map_err(|e| format!("数组 0 为纯 Y 平面，但取 UV 平面数组失败：{e}"))?;
            let d1 = describe(lib, a1).map_err(|e| e.to_string())?;
            tracing::info!("NVDEC：D3D11 NV12 纹理映射的 CUarray[1] 描述符 = {d1:?}");
            let shape = classify_chroma(&d1, w, h)?;
            tracing::info!("NVDEC：目的数组形状 = Y/UV 分平面（Planar）");
            Ok(shape)
        }
    }
}

fn describe(lib: &NvdecLib, array: CUarray) -> std::result::Result<ArrayDesc, NvdecError> {
    let mut d = CUDA_ARRAY_DESCRIPTOR::default();
    // SAFETY: `array` 是当前已映射资源上取得的有效数组；`d` 为有效输出槽。
    check("cuArrayGetDescriptor_v2", unsafe {
        (lib.cuda.cu_array_get_descriptor)(&mut d, array)
    })?;
    Ok(ArrayDesc {
        width: d.Width,
        height: d.Height,
        format: d.Format,
        channels: d.NumChannels,
    })
}

fn memcpy_to_array(
    lib: &NvdecLib,
    stream: CUstream,
    dptr: u64,
    pitch: usize,
    op: &CopyOp,
    array: CUarray,
) -> std::result::Result<(), NvdecError> {
    let copy = CUDA_MEMCPY2D {
        srcMemoryType: CU_MEMORYTYPE_DEVICE,
        srcDevice: dptr + op.src_offset,
        srcPitch: pitch,
        dstMemoryType: CU_MEMORYTYPE_ARRAY,
        dstArray: array,
        dstY: op.dst_y,
        WidthInBytes: op.width_bytes,
        Height: op.rows,
        ..Default::default()
    };
    // SAFETY: 源为 cuvid 已映射的设备内存（`plan_copies` 已校验可见区域落在表面内）；
    // 目的为当前已映射资源的有效 `CUarray`；`copy` 在调用期间存活（异步拷贝入参在调用返回时已被驱动读取）。
    check("cuMemcpy2DAsync_v2", unsafe {
        (lib.cuda.cu_memcpy_2d_async)(&copy, stream)
    })
}

/// `cuvidMapVideoFrame64` 的配对解映射守卫。
struct MappedFrame {
    lib: &'static NvdecLib,
    decoder: CUvideodecoder,
    dptr: u64,
}

impl Drop for MappedFrame {
    fn drop(&mut self) {
        // SAFETY: 与 `copy_frame` 里成功的 map 配对；`decoder` 此时仍存活（回调内同步使用）。
        let code = unsafe { (self.lib.cuvid.unmap_video_frame64)(self.decoder, self.dptr) };
        if code != CUDA_SUCCESS {
            tracing::warn!(
                "NVDEC：cuvidUnmapVideoFrame64 返回 {}",
                crate::error::cuda_result_name(code)
            );
        }
    }
}

/// `cuGraphicsMapResources` 的配对解映射守卫。
struct UnmapResource {
    lib: &'static NvdecLib,
    res: CUgraphicsResource,
    stream: CUstream,
}

impl Drop for UnmapResource {
    fn drop(&mut self) {
        // SAFETY: 与成功的 `cuGraphicsMapResources` 配对；`res`/`stream` 仍有效。
        let code =
            unsafe { (self.lib.cuda.cu_graphics_unmap_resources)(1, &mut self.res, self.stream) };
        if code != CUDA_SUCCESS {
            tracing::warn!(
                "NVDEC：cuGraphicsUnmapResources 返回 {}",
                crate::error::cuda_result_name(code)
            );
        }
    }
}

/// `cuCtxPushCurrent` / `cuCtxPopCurrent` RAII 守卫。
struct CtxGuard {
    lib: &'static NvdecLib,
}

impl CtxGuard {
    fn push(lib: &'static NvdecLib, ctx: CUcontext) -> std::result::Result<Self, NvdecError> {
        // SAFETY: `ctx` 是本解码器创建且尚未销毁的上下文。
        check("cuCtxPushCurrent_v2", unsafe {
            (lib.cuda.cu_ctx_push_current)(ctx)
        })?;
        Ok(Self { lib })
    }
}

impl Drop for CtxGuard {
    fn drop(&mut self) {
        let mut popped: CUcontext = ptr::null_mut();
        // SAFETY: 与 `push` 成功的一次 push 配对；`popped` 为有效输出槽。
        let code = unsafe { (self.lib.cuda.cu_ctx_pop_current)(&mut popped) };
        if code != CUDA_SUCCESS {
            tracing::warn!(
                "NVDEC：cuCtxPopCurrent_v2 返回 {}",
                crate::error::cuda_result_name(code)
            );
        }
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
    // SAFETY: 见函数级 Safety：此刻不存在别的活跃引用。
    let st = unsafe { &mut *state.as_ptr() };
    match catch_unwind(AssertUnwindSafe(|| f(&mut *st))) {
        Ok(v) => v,
        Err(_) => {
            // SAFETY: 同上；panic 已被捕获，状态可继续被标记错误。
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
    packet_seq: i64,
}

// SAFETY: 解码器可被移交给别的线程使用/Drop：CUDA 上下文是进程级对象，所有 CUDA 调用都经
// `CtxGuard` push/pop 绑定到当前线程；`CbState` 只在持有 `&mut self` 时被访问；
// D3D11 COM 指针来自带多线程保护的 `SharedDevice`。
unsafe impl Send for NvdecDecoder {}

impl NvdecDecoder {
    /// 创建解码器：校验适配器 LUID 与 NVDEC 能力，建独占 CUDA 上下文/流/parser（解码器本体在首个序列头到来时创建）。
    pub fn new(cfg: NvdecConfig) -> Result<Self> {
        let lib = loader::ready().map_err(Error::from)?;
        let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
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

        let regs = Arc::new(Mutex::new(Regs {
            lib,
            handles: KeyedHandles::new(),
        }));
        let mut ring = TextureRing::new(Arc::clone(&shared));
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
        });
        // 此后任何失败都靠 Drop 兜底清理（Drop 对空句柄安全）。
        let mut dec = Self {
            lib,
            ctx,
            stream: ptr::null_mut(),
            parser: ptr::null_mut(),
            state: NonNull::from(Box::leak(state)),
            gate: SyncGate::new(),
            packet_seq: 0,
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
            ulMaxDisplayDelay: 0,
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

        let mut flags = CUVID_PKT_ENDOFPICTURE | CUVID_PKT_TIMESTAMP;
        if self.gate.take_discontinuity() {
            flags |= CUVID_PKT_DISCONTINUITY;
        }
        self.packet_seq = self.packet_seq.wrapping_add(1);
        let mut packet = CUVIDSOURCEDATAPACKET {
            flags,
            payload_size,
            payload: data.as_ptr(),
            timestamp: self.packet_seq,
        };
        // SAFETY: `parser` 有效；`packet` 在调用期间存活且 `payload` 指向 `data` 的 `payload_size` 字节；
        // 上下文已 push。回调经 `pUserData` 访问 `CbState`——此处只持有裸指针 `state_ptr`，
        // 没有活跃的 `&mut CbState`，满足 `CbState` 的无锁访问前提。
        let code = unsafe { (self.lib.cuvid.parse_video_data)(self.parser, &mut packet) };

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
    fn drop(&mut self) {
        let lib = self.lib;
        // SAFETY: `ctx` 是本解码器创建的上下文，此处首次也是唯一一次销毁（见下）。
        let pushed = unsafe { (lib.cuda.cu_ctx_push_current)(self.ctx) } == CUDA_SUCCESS;
        if !pushed {
            tracing::warn!("NVDEC：Drop 时 cuCtxPushCurrent_v2 失败，尽力清理");
        }
        {
            let st = self.state();
            st.shutting_down = true;
        }
        // 2. parser
        if !self.parser.is_null() {
            // SAFETY: `parser` 由 `cuvidCreateVideoParser` 创建且仅在此销毁一次。
            let code = unsafe { (lib.cuvid.destroy_video_parser)(self.parser) };
            if code != CUDA_SUCCESS {
                tracing::warn!(
                    "NVDEC：cuvidDestroyVideoParser 返回 {}",
                    crate::error::cuda_result_name(code)
                );
            }
            self.parser = ptr::null_mut();
        }
        {
            let st = self.state();
            // 3. decoder
            st.destroy_decoder();
            // 4. 全部注销（环纹理释放之前）
            lock(&st.regs).unregister_all();
            // 5. 先放输出队列里的纹理引用，再释放环
            st.out.clear();
            st.ring = None;
        }
        // 6. stream
        if !self.stream.is_null() {
            // SAFETY: `stream` 由 `cuStreamCreate` 创建且仅在此销毁一次。
            let code = unsafe { (lib.cuda.cu_stream_destroy)(self.stream) };
            if code != CUDA_SUCCESS {
                tracing::warn!(
                    "NVDEC：cuStreamDestroy_v2 返回 {}",
                    crate::error::cuda_result_name(code)
                );
            }
            self.stream = ptr::null_mut();
        }
        // 7. pop，再销毁（独占的）上下文
        if pushed {
            let mut popped: CUcontext = ptr::null_mut();
            // SAFETY: 与上面成功的 push 配对。
            unsafe {
                (lib.cuda.cu_ctx_pop_current)(&mut popped);
            }
        }
        // SAFETY: 上下文已 pop，且上面所有从属资源均已销毁。
        let code = unsafe { (lib.cuda.cu_ctx_destroy)(self.ctx) };
        if code != CUDA_SUCCESS {
            tracing::warn!(
                "NVDEC：cuCtxDestroy_v2 返回 {}",
                crate::error::cuda_result_name(code)
            );
        }
        // 8. 回调状态与世代号
        // SAFETY: `state` 来自 `Box::leak`，此处唯一一次收回；parser 已销毁，不会再有回调。
        drop(unsafe { Box::from_raw(self.state.as_ptr()) });
        rc_d3d11::bump_decoder_epoch();
    }
}

#[cfg(test)]
#[path = "decoder_tests.rs"]
mod tests;
