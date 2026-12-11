//! Windows 原生 Intel oneVPL / QuickSync 零拷贝 D3D11 硬件编码后端。
//!
//! - 动态加载系统目录 `libvpl.dll`（oneVPL 2.x dispatcher）或 Intel 驱动运行时
//!   `libmfx-gen.dll` / `libmfx64-gen.dll` / `libmfxhw64.dll`（`LOAD_LIBRARY_SEARCH_SYSTEM32`）；
//! - 严格校验 `SharedDevice::adapter_info().vendor_id == VENDOR_INTEL (0x8086)` 与 `MFXSetConfigFilterProperty` 返回码；
//! - 零拷贝输入：外部 `ID3D11Texture2D(NV12)` 经稳定堆地址 `VplMid` + 无锁 `GetHDL` 零拷贝送入硬件编码器，
//!   同时支持 Intel 内部 `MFX_FOURCC_P8 (41)` `ID3D11Buffer`（含 `Lock`/`Unlock`）与 `MFX_FOURCC_P8_TEXTURE` 分配；
//! - `Box<mfxFrameAllocator>` + `[Box<VplSlot>; 2]` + 32 字节对齐码流缓冲，彻底杜绝移动后悬空指针 UB；
//! - 完整对齐 macOS `rc-decode-vt` 契约：`CropW/CropH` 精确裁边、`GopRefDist=1`（零 B 帧）、
//!   `GopOptFlag=CLOSED`、`RepeatPPS=ON`、`DisableVUI=0`、`BRefType=MFX_B_REF_OFF (1)`、
//!   `BufferingPeriodSEI=MFX_BPSEI_DEFAULT (0)`、`PRefType=MFX_P_REF_SIMPLE (1)`（AVC/HEVC）、
//!   `mfxExtVideoSignalInfo` 显式 BT.709 有限范围。

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rc_capture::{CapturedFrame, FrameTexture};
use rc_d3d11::{InFlightTextureGuard, SharedDevice, VENDOR_INTEL};
use rc_encode::{Codec, EncodedFrame, Encoder, EncoderCaps, EncoderConfig};
use rc_types::{Resolution, Result};
use windows::core::{Interface, PCSTR, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_DECODER,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_READ,
    D3D11_CPU_ACCESS_WRITE, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ_WRITE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_FORMAT_P8, DXGI_SAMPLE_DESC};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

use crate::abi::*;
use crate::engine::{VplEngine, VplErr, VplOps, VplProbeInfo, MAX_IN_FLIGHT};

const INITIAL_BS_BUF_BYTES: usize = 2 * 1024 * 1024;
const MAX_BS_BUF_BYTES: usize = 16 * 1024 * 1024;
const MAX_VPL_DIM: u32 = 16_384;

/// 32 字节对齐块（满足 `mfxcommon.h:173` 对 `mfxBitstream::Data` 32 字节对齐的规范要求）。
#[repr(C, align(32))]
#[derive(Clone, Copy)]
struct Align32([u8; 32]);

struct AlignedBuffer {
    blocks: Vec<Align32>,
}

impl AlignedBuffer {
    fn new(bytes: usize) -> Self {
        let count = bytes.div_ceil(32).max(1);
        Self {
            blocks: vec![Align32([0u8; 32]); count],
        }
    }

    fn len_bytes(&self) -> usize {
        self.blocks.len() * 32
    }

    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.blocks.as_mut_ptr().cast()
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.blocks.as_ptr().cast(), self.len_bytes()) }
    }

    fn resize_bytes(&mut self, bytes: usize) {
        let count = bytes.div_ceil(32).max(1);
        self.blocks.resize(count, Align32([0u8; 32]));
    }
}

// ---------------------------------------------------------------------------
// 动态库符号表
// ---------------------------------------------------------------------------

struct VplDispatchApi {
    load: FnMfxLoad,
    unload: FnMfxUnload,
    create_config: FnMfxCreateConfig,
    set_config_filter_property: FnMfxSetConfigFilterProperty,
    create_session: FnMfxCreateSession,
}

struct VplLibrary {
    hmodule: HMODULE,
    dispatch: Option<VplDispatchApi>,
    init_ex: Option<FnMfxInitEx>,
    close: FnMfxClose,
    core_set_handle: FnMfxVideoCoreSetHandle,
    core_set_frame_allocator: FnMfxVideoCoreSetFrameAllocator,
    core_sync_operation: FnMfxVideoCoreSyncOperation,
    encode_query: FnMfxVideoEncodeQuery,
    encode_init: FnMfxVideoEncodeInit,
    encode_reset: FnMfxVideoEncodeReset,
    encode_close: FnMfxVideoEncodeClose,
    encode_get_video_param: FnMfxVideoEncodeGetVideoParam,
    encode_frame_async: FnMfxVideoEncodeEncodeFrameAsync,
}

unsafe impl Send for VplLibrary {}

impl Drop for VplLibrary {
    fn drop(&mut self) {
        if !self.hmodule.is_invalid() {
            unsafe {
                let _ = FreeLibrary(self.hmodule);
            }
        }
    }
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn load_sym<T: Copy>(hmod: HMODULE, name: &'static std::ffi::CStr) -> Option<T> {
    let p = GetProcAddress(hmod, PCSTR(name.as_ptr().cast()))?;
    Some(std::mem::transmute_copy(&p))
}

impl VplLibrary {
    fn load() -> std::result::Result<Self, VplErr> {
        const CANDIDATES: &[&str] = &[
            "libvpl.dll",
            "libmfx-gen.dll",
            "libmfx64-gen.dll",
            "libmfxhw64.dll",
        ];

        for dll_name in CANDIDATES {
            let w = wide_z(dll_name);
            let hmod = match unsafe {
                LoadLibraryExW(PCWSTR(w.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            } {
                Ok(h) if !h.is_invalid() => h,
                _ => continue,
            };

            let loaded = unsafe { Self::bind_symbols(hmod) };
            match loaded {
                Some(lib) => {
                    tracing::debug!(dll = dll_name, "loaded Intel oneVPL runtime from System32");
                    return Ok(lib);
                }
                None => unsafe {
                    let _ = FreeLibrary(hmod);
                },
            }
        }

        Err(VplErr::Unsupported(
            "Intel oneVPL / QuickSync runtime DLL not found in System32".into(),
        ))
    }

    unsafe fn bind_symbols(hmodule: HMODULE) -> Option<Self> {
        let close: FnMfxClose = load_sym(hmodule, c"MFXClose")?;
        let core_set_handle: FnMfxVideoCoreSetHandle =
            load_sym(hmodule, c"MFXVideoCORE_SetHandle")?;
        let core_set_frame_allocator: FnMfxVideoCoreSetFrameAllocator =
            load_sym(hmodule, c"MFXVideoCORE_SetFrameAllocator")?;
        let core_sync_operation: FnMfxVideoCoreSyncOperation =
            load_sym(hmodule, c"MFXVideoCORE_SyncOperation")?;
        let encode_query: FnMfxVideoEncodeQuery = load_sym(hmodule, c"MFXVideoENCODE_Query")?;
        let encode_init: FnMfxVideoEncodeInit = load_sym(hmodule, c"MFXVideoENCODE_Init")?;
        let encode_reset: FnMfxVideoEncodeReset = load_sym(hmodule, c"MFXVideoENCODE_Reset")?;
        let encode_close: FnMfxVideoEncodeClose = load_sym(hmodule, c"MFXVideoENCODE_Close")?;
        let encode_get_video_param: FnMfxVideoEncodeGetVideoParam =
            load_sym(hmodule, c"MFXVideoENCODE_GetVideoParam")?;
        let encode_frame_async: FnMfxVideoEncodeEncodeFrameAsync =
            load_sym(hmodule, c"MFXVideoENCODE_EncodeFrameAsync")?;

        let dispatch = match (
            load_sym(hmodule, c"MFXLoad"),
            load_sym(hmodule, c"MFXUnload"),
            load_sym(hmodule, c"MFXCreateConfig"),
            load_sym(hmodule, c"MFXSetConfigFilterProperty"),
            load_sym(hmodule, c"MFXCreateSession"),
        ) {
            (
                Some(load),
                Some(unload),
                Some(create_config),
                Some(set_config_filter_property),
                Some(create_session),
            ) => Some(VplDispatchApi {
                load,
                unload,
                create_config,
                set_config_filter_property,
                create_session,
            }),
            _ => None,
        };

        let init_ex: Option<FnMfxInitEx> = load_sym(hmodule, c"MFXInitEx");
        if dispatch.is_none() && init_ex.is_none() {
            return None;
        }

        Some(Self {
            hmodule,
            dispatch,
            init_ex,
            close,
            core_set_handle,
            core_set_frame_allocator,
            core_sync_operation,
            encode_query,
            encode_init,
            encode_reset,
            encode_close,
            encode_get_video_param,
            encode_frame_async,
        })
    }

    fn open_d3d11_session(
        &self,
        adapter_luid: u64,
    ) -> std::result::Result<(mfxLoader, mfxSession), VplErr> {
        // 优先走 oneVPL 2.x dispatcher（严格校验过滤条件返回码，杜绝静默回落软编）
        if let Some(d) = &self.dispatch {
            let set_filter =
                |loader: mfxLoader, prop: &'static std::ffi::CStr, val: mfxVariant| -> bool {
                    let cfg = unsafe { (d.create_config)(loader) };
                    if cfg.is_null() {
                        return false;
                    }
                    let st =
                        unsafe { (d.set_config_filter_property)(cfg, prop.as_ptr().cast(), val) };
                    st == MFX_ERR_NONE
                };

            // 先按 LUID 精确匹配当前 SharedDevice 显卡；若旧版 runtime 不支持 LUID 过滤则退回 VendorID + D3D11 硬件过滤。
            for match_luid in [adapter_luid != 0, false] {
                let loader = unsafe { (d.load)() };
                if loader.is_null() {
                    continue;
                }
                let ok_core = set_filter(
                    loader,
                    c"mfxImplDescription.Impl",
                    mfxVariant::from_u32(MFX_IMPL_TYPE_HARDWARE),
                ) && set_filter(
                    loader,
                    c"mfxImplDescription.AccelerationMode",
                    mfxVariant::from_u32(MFX_ACCEL_MODE_VIA_D3D11),
                ) && set_filter(
                    loader,
                    c"mfxImplDescription.VendorID",
                    mfxVariant::from_u32(VENDOR_INTEL),
                );
                let ok_luid = if match_luid {
                    set_filter(
                        loader,
                        c"mfxImplDescription.mfxDeviceDescription.DeviceLUID",
                        mfxVariant::from_u64(adapter_luid),
                    )
                } else {
                    true
                };
                if ok_core && ok_luid {
                    let mut session: mfxSession = std::ptr::null_mut();
                    let st = unsafe { (d.create_session)(loader, 0, &mut session) };
                    if st >= MFX_ERR_NONE && !session.is_null() {
                        return Ok((loader, session));
                    }
                }
                unsafe { (d.unload)(loader) };
            }
        }

        // 回退至 `MFXInitEx`（驱动内置 `libmfx-gen.dll` / `libmfxhw64.dll` 直接入口）
        if let Some(init_ex) = self.init_ex {
            for (major, minor) in [(2u16, 0u16), (1, 35), (1, 25)] {
                let par = mfxInitParam {
                    Implementation: MFX_IMPL_HARDWARE_ANY | MFX_IMPL_VIA_D3D11,
                    Version: mfxVersion {
                        Minor: minor,
                        Major: major,
                    },
                    ..Default::default()
                };
                let mut session: mfxSession = std::ptr::null_mut();
                let st = unsafe { init_ex(par, &mut session) };
                if st >= MFX_ERR_NONE && !session.is_null() {
                    return Ok((std::ptr::null_mut(), session));
                }
            }
        }

        Err(VplErr::Unsupported(
            "failed to open Intel oneVPL hardware D3D11 session".into(),
        ))
    }
}

// ---------------------------------------------------------------------------
// D3D11 零拷贝 mfxFrameAllocator（GetHDL 热路径完全无锁）
// ---------------------------------------------------------------------------

/// 供 `mfxFrameAllocator::GetHDL` / `Lock` / `Unlock` 直接读取的稳定内存句柄描述。
#[repr(C)]
struct VplMid {
    /// `ID3D11Texture2D*` 或 `ID3D11Buffer*`（`MFX_FOURCC_P8`）。
    res: *mut c_void,
    subresource: u32,
    is_p8_buffer: bool,
}

#[allow(dead_code)]
enum AllocResource {
    Tex(ID3D11Texture2D),
    Buf(ID3D11Buffer),
}

struct AllocGroup {
    _resources: Vec<AllocResource>,
    /// 固定堆切片，确保 `mid_ptrs` 指向的 `VplMid` 地址在组存活期内永不移动。
    _mids_storage: Box<[VplMid]>,
    mid_ptrs: Vec<mfxMemId>,
}

unsafe impl Send for AllocGroup {}

struct VplAllocatorState {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// 仅在 `Alloc`/`Free`（Init/Reset/Close 控制面）加锁；热路径 `GetHDL` 零锁。
    groups: Mutex<Vec<AllocGroup>>,
}

unsafe impl Send for VplAllocatorState {}
unsafe impl Sync for VplAllocatorState {}

impl VplAllocatorState {
    fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Box<Self> {
        Box::new(Self {
            device,
            context,
            groups: Mutex::new(Vec::new()),
        })
    }

    fn make_boxed_mfx_allocator(state: &mut Box<Self>) -> Box<mfxFrameAllocator> {
        Box::new(mfxFrameAllocator {
            reserved: [0; 4],
            pthis: (state.as_mut() as *mut Self).cast(),
            Alloc: Some(vpl_alloc_cb),
            Lock: Some(vpl_lock_cb),
            Unlock: Some(vpl_unlock_cb),
            GetHDL: Some(vpl_get_hdl_cb),
            Free: Some(vpl_free_cb),
        })
    }
}

unsafe extern "C" fn vpl_alloc_cb(
    pthis: mfxHDL,
    request: *mut mfxFrameAllocRequest,
    response: *mut mfxFrameAllocResponse,
) -> mfxStatus {
    if pthis.is_null() || request.is_null() || response.is_null() {
        return MFX_ERR_NULL_PTR;
    }
    let state = &*(pthis as *const VplAllocatorState);
    let req = &*request;
    let resp = &mut *response;

    if (req.Type & MFX_MEMTYPE_SYSTEM_MEMORY) != 0 {
        return MFX_ERR_UNSUPPORTED;
    }

    let count = req.NumFrameSuggested.max(req.NumFrameMin).max(1) as usize;
    let mut resources = Vec::with_capacity(count);
    let mut mids_vec = Vec::with_capacity(count);

    if req.Info.FourCC == MFX_FOURCC_P8 {
        // `mfxstructures.h:176`: MFX_FOURCC_P8 (41) 须通过 ID3D11Device::CreateBuffer 分配 1D 缓冲。
        let byte_width = (req.Info.Width as u32)
            .saturating_mul((req.Info.Height as u32).max(1))
            .max(1);
        for _ in 0..count {
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: byte_width,
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut buf_opt: Option<ID3D11Buffer> = None;
            if state
                .device
                .CreateBuffer(&desc, None, Some(&mut buf_opt))
                .is_err()
            {
                return MFX_ERR_MEMORY_ALLOC;
            }
            let Some(buf) = buf_opt else {
                return MFX_ERR_MEMORY_ALLOC;
            };
            mids_vec.push(VplMid {
                res: buf.as_raw(),
                subresource: 0,
                is_p8_buffer: true,
            });
            resources.push(AllocResource::Buf(buf));
        }
    } else {
        let w = (req.Info.Width as u32).max(16);
        let h = (req.Info.Height as u32).max(16);
        let (format, primary_bind, fallback_bind) = if req.Info.FourCC == MFX_FOURCC_P8_TEXTURE {
            (DXGI_FORMAT_P8, 0u32, 0u32)
        } else {
            let bind_dec = if (req.Type & MFX_MEMTYPE_VIDEO_MEMORY_DECODER_TARGET) != 0 {
                D3D11_BIND_DECODER.0 as u32
            } else {
                (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32
            };
            (
                DXGI_FORMAT_NV12,
                bind_dec,
                (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            )
        };

        for _ in 0..count {
            let mut desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: primary_bind,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };

            let mut tex_opt: Option<ID3D11Texture2D> = None;
            let hr = state
                .device
                .CreateTexture2D(&desc, None, Some(&mut tex_opt));
            if hr.is_err() && fallback_bind != primary_bind {
                desc.BindFlags = fallback_bind;
                let _ = state
                    .device
                    .CreateTexture2D(&desc, None, Some(&mut tex_opt));
            }
            let Some(tex) = tex_opt else {
                return MFX_ERR_MEMORY_ALLOC;
            };

            mids_vec.push(VplMid {
                res: tex.as_raw(),
                subresource: 0,
                is_p8_buffer: false,
            });
            resources.push(AllocResource::Tex(tex));
        }
    }

    let mut mids_storage: Box<[VplMid]> = mids_vec.into_boxed_slice();
    let mut mid_ptrs: Vec<mfxMemId> = mids_storage
        .iter_mut()
        .map(|m| (m as *mut VplMid).cast())
        .collect();

    resp.mids = mid_ptrs.as_mut_ptr();
    resp.NumFrameActual = count as u16;
    resp.AllocId = req.AllocId;

    let group = AllocGroup {
        _resources: resources,
        _mids_storage: mids_storage,
        mid_ptrs,
    };
    match state.groups.lock() {
        Ok(mut g) => g.push(group),
        Err(_) => return MFX_ERR_UNKNOWN,
    }
    MFX_ERR_NONE
}

unsafe extern "C" fn vpl_lock_cb(
    pthis: mfxHDL,
    mid: mfxMemId,
    ptr: *mut mfxFrameData,
) -> mfxStatus {
    if pthis.is_null() || mid.is_null() || ptr.is_null() {
        return MFX_ERR_NULL_PTR;
    }
    let m = &*(mid as *const VplMid);
    if !m.is_p8_buffer || m.res.is_null() {
        return MFX_ERR_UNSUPPORTED;
    }
    let state = &*(pthis as *const VplAllocatorState);
    let borrowed: std::mem::ManuallyDrop<ID3D11Buffer> =
        std::mem::ManuallyDrop::new(ID3D11Buffer::from_raw(m.res));
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    if state
        .context
        .Map(&*borrowed, 0, D3D11_MAP_READ_WRITE, 0, Some(&mut mapped))
        .is_err()
    {
        return MFX_ERR_LOCK_MEMORY;
    }
    let data = &mut *ptr;
    data.Y = mapped.pData.cast();
    data.Pitch = (mapped.RowPitch & 0xFFFF) as u16;
    data.PitchHigh = ((mapped.RowPitch >> 16) & 0xFFFF) as u16;
    MFX_ERR_NONE
}

unsafe extern "C" fn vpl_unlock_cb(
    pthis: mfxHDL,
    mid: mfxMemId,
    ptr: *mut mfxFrameData,
) -> mfxStatus {
    if pthis.is_null() || mid.is_null() {
        return MFX_ERR_NULL_PTR;
    }
    let m = &*(mid as *const VplMid);
    if !m.is_p8_buffer || m.res.is_null() {
        return MFX_ERR_UNSUPPORTED;
    }
    let state = &*(pthis as *const VplAllocatorState);
    let borrowed: std::mem::ManuallyDrop<ID3D11Buffer> =
        std::mem::ManuallyDrop::new(ID3D11Buffer::from_raw(m.res));
    state.context.Unmap(&*borrowed, 0);
    if !ptr.is_null() {
        (*ptr).Y = std::ptr::null_mut();
    }
    MFX_ERR_NONE
}

/// 热路径无锁 `GetHDL`：读取稳定地址 `VplMid` 写入 `mfxHDLPair`。
unsafe extern "C" fn vpl_get_hdl_cb(
    _pthis: mfxHDL,
    mid: mfxMemId,
    handle: *mut mfxHDL,
) -> mfxStatus {
    if mid.is_null() || handle.is_null() {
        return MFX_ERR_NULL_PTR;
    }
    let m = &*(mid as *const VplMid);
    let pair = &mut *(handle as *mut mfxHDLPair);
    pair.first = m.res;
    pair.second = m.subresource as usize as mfxHDL;
    MFX_ERR_NONE
}

unsafe extern "C" fn vpl_free_cb(pthis: mfxHDL, response: *mut mfxFrameAllocResponse) -> mfxStatus {
    if pthis.is_null() || response.is_null() {
        return MFX_ERR_NULL_PTR;
    }
    let state = &*(pthis as *const VplAllocatorState);
    let resp = &mut *response;
    if resp.mids.is_null() {
        return MFX_ERR_NONE;
    }
    if let Ok(mut groups) = state.groups.lock() {
        if let Some(pos) = groups.iter().position(|g| g.mid_ptrs.as_ptr() == resp.mids) {
            let _ = groups.swap_remove(pos);
        }
    }
    resp.mids = std::ptr::null_mut();
    resp.NumFrameActual = 0;
    MFX_ERR_NONE
}

// ---------------------------------------------------------------------------
// 配置构造器（不跨移动保存自引用指针）
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct InitBrcEnvelope {
    brc_mult: u16,
    buf_kb: u16,
    init_kb: u16,
}

struct VplParamPack {
    video: mfxVideoParam,
    co: mfxExtCodingOption,
    co2: mfxExtCodingOption2,
    co3: mfxExtCodingOption3,
    vsi: mfxExtVideoSignalInfo,
    ext_ptrs: [*mut mfxExtBuffer; 4],
}

impl VplParamPack {
    fn build(
        config: &EncoderConfig,
        low_power: bool,
        fixed_brc: Option<InitBrcEnvelope>,
    ) -> std::result::Result<(Self, InitBrcEnvelope), VplErr> {
        let codec_id = match config.codec {
            Codec::H264 => MFX_CODEC_AVC,
            Codec::Hevc => MFX_CODEC_HEVC,
            Codec::Av1 => MFX_CODEC_AV1,
        };

        let w = config.resolution.width;
        let h = config.resolution.height;
        if w == 0 || h == 0 || w > MAX_VPL_DIM || h > MAX_VPL_DIM {
            return Err(VplErr::Unsupported(format!(
                "VPL resolution {w}x{h} out of valid range"
            )));
        }
        let fps = config.fps.max(1);
        let (brc_mult, target_kbps, buf_kb, init_kb) = match fixed_brc {
            Some(env) => (
                env.brc_mult,
                compute_reset_target_kbps(config.bitrate_bps, env.brc_mult),
                env.buf_kb,
                env.init_kb,
            ),
            None => compute_brc_params(config.bitrate_bps, fps),
        };
        let env = InitBrcEnvelope {
            brc_mult,
            buf_kb,
            init_kb,
        };

        // Intel `vpl-gpu-rt`（`hevcehw_base_task.cpp:36` / H.264 `AsyncRoutineEmulator`）在
        // `EncodedOrder == 0 && AsyncDepth > 1` 时会强制设置 `m_bufferSize >= 1`，不仅增加整整
        // 1 帧（16.7ms@60fps）缓冲延迟，还会令首帧返回 `MFX_ERR_MORE_DATA (-10)` 并锁住输入表面。
        // 固定 `AsyncDepth = 1` 使 `m_bufferSize == 0`，实现真正的 0 帧额外延迟与首帧即出 syncp。
        let mut video = mfxVideoParam {
            AsyncDepth: 1,
            IOPattern: MFX_IOPATTERN_IN_VIDEO_MEMORY,
            ..Default::default()
        };

        let m = &mut video.mfx;
        m.LowPower = if low_power {
            MFX_CODINGOPTION_ON
        } else {
            MFX_CODINGOPTION_OFF
        };
        m.BRCParamMultiplier = brc_mult;
        m.CodecId = codec_id;
        m.CodecProfile = match config.codec {
            Codec::H264 => MFX_PROFILE_AVC_HIGH,
            Codec::Hevc => MFX_PROFILE_HEVC_MAIN,
            Codec::Av1 => MFX_PROFILE_AV1_MAIN,
        };
        m.TargetUsage = MFX_TARGETUSAGE_6;
        m.GopPicSize = if config.gop_len == 0 {
            u16::MAX
        } else {
            config.gop_len.clamp(1, u16::MAX as u32) as u16
        };
        m.GopRefDist = 1; // 零 B 帧
        m.GopOptFlag = MFX_GOP_CLOSED; // 严格闭合 GOP（无 RASL）
        m.IdrInterval = match config.codec {
            Codec::H264 => 0, // AVC: 0 = 每个 I 帧均为 IDR
            Codec::Hevc => 1, // HEVC: 1 = 每个 GOP 首帧均为 IDR
            Codec::Av1 => 0,
        };
        m.RateControlMethod = MFX_RATECONTROL_CBR;
        m.TargetKbps = target_kbps;
        m.MaxKbps = target_kbps;
        m.BufferSizeInKB = buf_kb;
        m.InitialDelayInKB = init_kb;
        m.NumSlice = 1;
        m.NumRefFrame = 1;

        m.FrameInfo.FourCC = MFX_FOURCC_NV12;
        m.FrameInfo.ChromaFormat = MFX_CHROMAFORMAT_YUV420;
        m.FrameInfo.PicStruct = MFX_PICSTRUCT_PROGRESSIVE;
        m.FrameInfo.Width = align16(w);
        m.FrameInfo.Height = align16(h);
        m.FrameInfo.CropX = 0;
        m.FrameInfo.CropY = 0;
        m.FrameInfo.CropW = w as u16;
        m.FrameInfo.CropH = h as u16;
        m.FrameInfo.FrameRateExtN = fps;
        m.FrameInfo.FrameRateExtD = 1;
        m.FrameInfo.AspectRatioW = 1;
        m.FrameInfo.AspectRatioH = 1;
        m.FrameInfo.BitDepthLuma = 8;
        m.FrameInfo.BitDepthChroma = 8;

        let co = mfxExtCodingOption {
            AUDelimiter: MFX_CODINGOPTION_OFF,
            PicTimingSEI: MFX_CODINGOPTION_OFF,
            NalHrdConformance: MFX_CODINGOPTION_OFF,
            VuiNalHrdParameters: MFX_CODINGOPTION_OFF,
            VuiVclHrdParameters: MFX_CODINGOPTION_OFF,
            MaxDecFrameBuffering: 1,
            ..Default::default()
        };

        // 注意：BRefType / BufferingPeriodSEI / DisableVUI 均非 MFX_CODINGOPTION_* 枚举！
        let co2 = mfxExtCodingOption2 {
            RepeatPPS: MFX_CODINGOPTION_ON,
            BufferingPeriodSEI: MFX_BPSEI_DEFAULT, // 0
            DisableVUI: 0,                         // 0 = 保留 VUI（写入 BT.709 有限范围！）
            BRefType: MFX_B_REF_OFF,               // 1
            AdaptiveI: MFX_CODINGOPTION_OFF,
            AdaptiveB: MFX_CODINGOPTION_OFF,
            LookAheadDepth: 0,
            MBBRC: MFX_CODINGOPTION_ON,
            ..Default::default()
        };

        let mut co3 = mfxExtCodingOption3::default();
        co3.set_low_delay_brc(MFX_CODINGOPTION_ON);
        co3.set_scenario_info(MFX_SCENARIO_REMOTE_GAMING);
        co3.set_adaptive_cqm(MFX_CODINGOPTION_OFF);
        co3.set_adaptive_ref(MFX_CODINGOPTION_OFF);
        if matches!(config.codec, Codec::H264 | Codec::Hevc) {
            co3.set_p_ref_type(MFX_P_REF_SIMPLE); // 1（非 0x20）
            co3.set_gpb(MFX_CODINGOPTION_OFF);
        }

        let vsi = mfxExtVideoSignalInfo::default(); // BT.709 Limited Range (1/1/1, VideoFullRange=0)

        Ok((
            Self {
                video,
                co,
                co2,
                co3,
                vsi,
                ext_ptrs: [std::ptr::null_mut(); 4],
            },
            env,
        ))
    }

    fn bind_ext_buffers(&mut self, codec: Codec) {
        match codec {
            Codec::Av1 => {
                self.ext_ptrs[0] = (&mut self.vsi as *mut mfxExtVideoSignalInfo).cast();
                self.ext_ptrs[1] = (&mut self.co3 as *mut mfxExtCodingOption3).cast();
                self.video.ExtParam = self.ext_ptrs.as_mut_ptr();
                self.video.NumExtParam = 2;
            }
            _ => {
                self.ext_ptrs[0] = (&mut self.co as *mut mfxExtCodingOption).cast();
                self.ext_ptrs[1] = (&mut self.co2 as *mut mfxExtCodingOption2).cast();
                self.ext_ptrs[2] = (&mut self.co3 as *mut mfxExtCodingOption3).cast();
                self.ext_ptrs[3] = (&mut self.vsi as *mut mfxExtVideoSignalInfo).cast();
                self.video.ExtParam = self.ext_ptrs.as_mut_ptr();
                self.video.NumExtParam = 4;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 堆固定槽位资源与 WinVplOps（全量地址稳定，无移动 UB）
// ---------------------------------------------------------------------------

struct VplSlot {
    /// 经 `Box::into_raw` 拥有的稳定裸指针，避免 `Box` 独占重标（Stacked Borrows）与 `MemId` 冲突。
    ext_mid: *mut VplMid,
    surface: mfxFrameSurface1,
    bs_buf: AlignedBuffer,
    bs: mfxBitstream,
    syncp: mfxSyncPoint,
}

unsafe impl Send for VplSlot {}

impl Drop for VplSlot {
    fn drop(&mut self) {
        if !self.ext_mid.is_null() {
            unsafe {
                drop(Box::from_raw(self.ext_mid));
            }
            self.ext_mid = std::ptr::null_mut();
        }
    }
}

impl VplSlot {
    fn new_boxed(frame_info: mfxFrameInfo, bs_capacity: usize) -> Box<Self> {
        let ext_mid = Box::into_raw(Box::new(VplMid {
            res: std::ptr::null_mut(),
            subresource: 0,
            is_p8_buffer: false,
        }));
        let mut surface = mfxFrameSurface1 {
            Info: frame_info,
            ..Default::default()
        };
        surface.Data.MemType = MFX_MEMTYPE_VIDEO_MEMORY_DECODER_TARGET | MFX_MEMTYPE_EXTERNAL_FRAME;
        surface.Data.MemId = ext_mid.cast();

        let mut bs_buf = AlignedBuffer::new(bs_capacity.clamp(512 * 1024, MAX_BS_BUF_BYTES));
        let bs = mfxBitstream {
            Data: bs_buf.as_mut_ptr(),
            MaxLength: bs_buf.len_bytes() as u32,
            ..Default::default()
        };

        Box::new(Self {
            ext_mid,
            surface,
            bs_buf,
            bs,
            syncp: std::ptr::null_mut(),
        })
    }

    fn reset_bs(&mut self) {
        self.bs.Data = self.bs_buf.as_mut_ptr();
        self.bs.MaxLength = self.bs_buf.len_bytes() as u32;
        self.bs.DataOffset = 0;
        self.bs.DataLength = 0;
        self.bs.FrameType = 0;
        self.bs.DataFlag = 0;
    }

    fn grow_bs(&mut self) -> bool {
        let next = (self.bs_buf.len_bytes() * 2).min(MAX_BS_BUF_BYTES);
        if next <= self.bs_buf.len_bytes() {
            return false;
        }
        self.bs_buf.resize_bytes(next);
        self.reset_bs();
        true
    }
}

/// 在途纹理守卫：同时持有采集环无锁占用标记与 `ID3D11Texture2D` COM 强引用。
pub struct WinVplInFlightGuard {
    _in_flight: Option<InFlightTextureGuard>,
    _tex: ID3D11Texture2D,
}

unsafe impl Send for WinVplInFlightGuard {}

/// Windows D3D11 零拷贝 Intel oneVPL 底层操作实现。
pub struct WinVplOps {
    shared: Arc<SharedDevice>,
    lib: VplLibrary,
    loader: mfxLoader,
    session: mfxSession,
    encoder_initialized: bool,
    /// 堆固定 `mfxFrameAllocator` 与其 `pthis` 状态（在 `WinVplOps::drop` 关完会话后才释放）。
    _allocator_raw: Box<mfxFrameAllocator>,
    _allocator_state: Box<VplAllocatorState>,
    config: EncoderConfig,
    low_power: bool,
    init_brc: InitBrcEnvelope,
    slots: [Box<VplSlot>; MAX_IN_FLIGHT],
    max_res: Resolution,
}

unsafe impl Send for WinVplOps {}

impl Drop for WinVplOps {
    fn drop(&mut self) {
        unsafe {
            if self.encoder_initialized && !self.session.is_null() {
                let _ = (self.lib.encode_close)(self.session);
                self.encoder_initialized = false;
            }
            if !self.session.is_null() {
                let _ = (self.lib.close)(self.session);
                self.session = std::ptr::null_mut();
            }
            if !self.loader.is_null() {
                if let Some(d) = &self.lib.dispatch {
                    (d.unload)(self.loader);
                }
                self.loader = std::ptr::null_mut();
            }
        }
        if let Ok(mut g) = self._allocator_state.groups.lock() {
            g.clear();
        }
    }
}

fn map_vpl_status(ctx: &str, st: mfxStatus) -> VplErr {
    match st {
        MFX_ERR_DEVICE_LOST | MFX_ERR_GPU_HANG | MFX_ERR_DEVICE_FAILED => {
            VplErr::DeviceLost(format!("{ctx} failed with device error ({st})"))
        }
        MFX_ERR_MEMORY_ALLOC => VplErr::SessionLimit(format!("{ctx} out of video memory ({st})")),
        MFX_ERR_UNSUPPORTED | MFX_ERR_INVALID_VIDEO_PARAM | MFX_ERR_INCOMPATIBLE_VIDEO_PARAM => {
            VplErr::Unsupported(format!("{ctx} unsupported/invalid param ({st})"))
        }
        MFX_WRN_DEVICE_BUSY => VplErr::Busy(format!("{ctx} temporarily busy ({st})")),
        _ => VplErr::Fatal(format!("{ctx} failed with mfxStatus={st}")),
    }
}

impl WinVplOps {
    /// 创建并初始化原生 Intel oneVPL D3D11 零拷贝编码会话。
    pub fn new(
        shared: Arc<SharedDevice>,
        config: EncoderConfig,
    ) -> std::result::Result<Self, VplErr> {
        config
            .validate()
            .map_err(|e| VplErr::Unsupported(format!("invalid encoder config: {e}")))?;

        let adapter = shared.adapter_info();
        if adapter.vendor_id != VENDOR_INTEL {
            return Err(VplErr::Unsupported(format!(
                "SharedDevice adapter '{}' (vendor=0x{:04x}) is not Intel (0x8086)",
                adapter.description, adapter.vendor_id
            )));
        }

        let lib = VplLibrary::load()?;
        let (loader, session) = lib.open_d3d11_session(adapter.luid)?;

        let cleanup_session = |lib: &VplLibrary, loader: mfxLoader, session: mfxSession| unsafe {
            if !session.is_null() {
                let _ = (lib.close)(session);
            }
            if !loader.is_null() {
                if let Some(d) = &lib.dispatch {
                    (d.unload)(loader);
                }
            }
        };

        let st_hdl = unsafe {
            (lib.core_set_handle)(session, MFX_HANDLE_D3D11_DEVICE, shared.device().as_raw())
        };
        if st_hdl < MFX_ERR_NONE {
            cleanup_session(&lib, loader, session);
            return Err(map_vpl_status("MFXVideoCORE_SetHandle(D3D11)", st_hdl));
        }

        let mut allocator_state =
            VplAllocatorState::new(shared.device().clone(), shared.context().clone());
        let mut allocator_raw = VplAllocatorState::make_boxed_mfx_allocator(&mut allocator_state);
        let st_alloc =
            unsafe { (lib.core_set_frame_allocator)(session, allocator_raw.as_mut() as *mut _) };
        if st_alloc < MFX_ERR_NONE {
            cleanup_session(&lib, loader, session);
            return Err(map_vpl_status("MFXVideoCORE_SetFrameAllocator", st_alloc));
        }

        // 先尝试 LowPower=ON（VDENC 固定功能低延迟硬件），失败时回退 LowPower=OFF（VME）
        let mut chosen = None;
        let mut last_err = VplErr::Unsupported("VPL encode init failed".into());

        for low_power in [true, false] {
            let (mut pack, brc_env) = match VplParamPack::build(&config, low_power, None) {
                Ok(v) => v,
                Err(e) => {
                    cleanup_session(&lib, loader, session);
                    return Err(e);
                }
            };
            pack.bind_ext_buffers(config.codec);
            let st_init = unsafe { (lib.encode_init)(session, &mut pack.video) };
            if st_init == MFX_WRN_PARTIAL_ACCELERATION {
                unsafe {
                    let _ = (lib.encode_close)(session);
                }
                last_err = VplErr::Unsupported(
                    "VPL returned MFX_WRN_PARTIAL_ACCELERATION (refusing software fallback)".into(),
                );
                continue;
            }
            if st_init >= MFX_ERR_NONE {
                let mut queried = mfxVideoParam::default();
                let st_get = unsafe { (lib.encode_get_video_param)(session, &mut queried) };
                if st_get >= MFX_ERR_NONE && queried.mfx.GopRefDist > 1 {
                    tracing::warn!(
                        gop_ref_dist = queried.mfx.GopRefDist,
                        "VPL driver forced GopRefDist > 1 (B-frames); rejecting"
                    );
                    unsafe {
                        let _ = (lib.encode_close)(session);
                    }
                    last_err = VplErr::Unsupported("VPL driver enabled B-frames".into());
                    continue;
                }
                let effective_brc = if st_get >= MFX_ERR_NONE && queried.mfx.BufferSizeInKB > 0 {
                    InitBrcEnvelope {
                        brc_mult: queried.mfx.BRCParamMultiplier.max(1),
                        buf_kb: queried.mfx.BufferSizeInKB,
                        init_kb: queried
                            .mfx
                            .InitialDelayInKB
                            .min(queried.mfx.BufferSizeInKB.saturating_sub(1).max(1)),
                    }
                } else {
                    brc_env
                };
                chosen = Some((
                    low_power,
                    st_init,
                    pack.video.mfx.FrameInfo,
                    effective_brc,
                    queried,
                ));
                break;
            }
            last_err = map_vpl_status("MFXVideoENCODE_Init", st_init);
        }

        let Some((chosen_low_power, init_status, frame_info, init_brc, queried)) = chosen else {
            cleanup_session(&lib, loader, session);
            return Err(last_err);
        };

        let hinted_bs = (queried.mfx.BufferSizeInKB as usize)
            .saturating_mul(queried.mfx.BRCParamMultiplier.max(1) as usize)
            .saturating_mul(1_000);
        let bs_cap = hinted_bs.clamp(INITIAL_BS_BUF_BYTES, MAX_BS_BUF_BYTES);
        let slots = [
            VplSlot::new_boxed(frame_info, bs_cap),
            VplSlot::new_boxed(frame_info, bs_cap),
        ];

        tracing::info!(
            codec = ?config.codec,
            width = config.resolution.width,
            height = config.resolution.height,
            fps = config.fps,
            bitrate_bps = config.bitrate_bps,
            low_power = chosen_low_power,
            init_status,
            queried_async_depth = queried.AsyncDepth,
            queried_gop_ref_dist = queried.mfx.GopRefDist,
            queried_gop_pic_size = queried.mfx.GopPicSize,
            queried_target_kbps = queried.mfx.TargetKbps,
            brc_mult = init_brc.brc_mult,
            bs_cap_kb = bs_cap / 1024,
            "Intel oneVPL 0-delay D3D11 zero-copy encoder initialized"
        );

        Ok(Self {
            shared,
            lib,
            loader,
            session,
            encoder_initialized: true,
            _allocator_raw: allocator_raw,
            _allocator_state: allocator_state,
            config,
            low_power: chosen_low_power,
            init_brc,
            slots,
            max_res: Resolution::new(3840, 2160),
        })
    }
}

impl VplOps for WinVplOps {
    type InFlightGuard = WinVplInFlightGuard;

    fn max_concurrent_tasks(&self) -> usize {
        1
    }

    fn max_resolution(&self) -> Resolution {
        self.max_res
    }

    fn prepare_input(
        &mut self,
        frame: &CapturedFrame,
        expected: Resolution,
    ) -> std::result::Result<(usize, Self::InFlightGuard), VplErr> {
        let FrameTexture::D3D11(raw) = frame.texture else {
            return Err(VplErr::Fatal(
                "VPL zero-copy encoder requires FrameTexture::D3D11(NV12)".into(),
            ));
        };
        if raw.is_null() {
            return Err(VplErr::Fatal("VPL input D3D11 texture is null".into()));
        }

        // SAFETY: `frame` 持有 `resource_guard` 保活该 `ID3D11Texture2D`；借用后立即 clone 增加 COM 引用。
        let borrowed: std::mem::ManuallyDrop<ID3D11Texture2D> =
            unsafe { std::mem::ManuallyDrop::new(ID3D11Texture2D::from_raw(raw)) };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { borrowed.GetDesc(&mut desc) };
        if desc.Width != expected.width || desc.Height != expected.height {
            return Err(VplErr::Fatal(format!(
                "VPL resolution mismatch: expected {}x{}, got {}x{}",
                expected.width, expected.height, desc.Width, desc.Height
            )));
        }
        if desc.Format != DXGI_FORMAT_NV12 {
            return Err(VplErr::Fatal(format!(
                "VPL expected DXGI_FORMAT_NV12 texture, got format {:?}",
                desc.Format
            )));
        }

        let held_tex = (*borrowed).clone();
        let raw_ptr = raw as usize;
        let in_flight = self.shared.in_flight_textures().acquire(raw_ptr);
        Ok((
            raw_ptr,
            WinVplInFlightGuard {
                _in_flight: in_flight,
                _tex: held_tex,
            },
        ))
    }

    fn encode_frame_async(
        &mut self,
        slot: usize,
        tex_key: usize,
        timestamp_us: u64,
        force_idr: bool,
    ) -> std::result::Result<(), VplErr> {
        let s = self.slots[slot].as_mut();
        // `mfxvideo.h:421`: 禁止修改仍被驱动锁定的 mfxFrameSurface1（严禁强行清零 Locked）。
        if s.surface.Data.Locked != 0 {
            return Err(VplErr::Fatal(format!(
                "VPL slot {slot} surface still locked by runtime (Locked={})",
                s.surface.Data.Locked
            )));
        }
        unsafe {
            (*s.ext_mid).res = tex_key as *mut c_void;
            (*s.ext_mid).subresource = 0;
            (*s.ext_mid).is_p8_buffer = false;
        }
        s.surface.Data.MemId = s.ext_mid.cast();
        s.surface.Data.TimeStamp = timestamp_us.saturating_mul(9) / 100; // 90kHz clock
        s.reset_bs();
        s.syncp = std::ptr::null_mut();

        let mut ctrl = mfxEncodeCtrl::default();
        let ctrl_ptr = if force_idr {
            ctrl.FrameType = MFX_FRAMETYPE_I | MFX_FRAMETYPE_REF | MFX_FRAMETYPE_IDR;
            &mut ctrl as *mut mfxEncodeCtrl
        } else {
            std::ptr::null_mut()
        };

        let mut retries = 0u32;
        loop {
            let st = unsafe {
                (self.lib.encode_frame_async)(
                    self.session,
                    ctrl_ptr,
                    &mut s.surface,
                    &mut s.bs,
                    &mut s.syncp,
                )
            };

            if st == MFX_ERR_NOT_ENOUGH_BUFFER && retries < 2 && s.grow_bs() {
                retries += 1;
                continue;
            }
            if st == MFX_WRN_DEVICE_BUSY {
                if s.surface.Data.Locked != 0 {
                    return Err(VplErr::Fatal(
                        "VPL returned MFX_WRN_DEVICE_BUSY with surface still Locked".into(),
                    ));
                }
                return Err(VplErr::Busy("VPL MFX_WRN_DEVICE_BUSY".into()));
            }
            if st == MFX_ERR_MORE_DATA || (st >= MFX_ERR_NONE && s.syncp.is_null()) {
                // 若驱动已锁定表面却未产出 syncp，必须视作致命错毒化会话，严禁丢弃 guard 或复用表面！
                if s.surface.Data.Locked != 0 {
                    return Err(VplErr::Fatal(format!(
                        "VPL EncodeFrameAsync locked surface without sync point (st={st})"
                    )));
                }
                return Err(VplErr::Busy(format!(
                    "VPL EncodeFrameAsync returned no sync point (st={st})"
                )));
            }
            if st < MFX_ERR_NONE {
                return Err(map_vpl_status("MFXVideoENCODE_EncodeFrameAsync", st));
            }
            return Ok(());
        }
    }

    fn sync_slot(&mut self, slot: usize, timeout: Duration) -> std::result::Result<bool, VplErr> {
        let syncp = self.slots[slot].syncp;
        if syncp.is_null() {
            return Ok(false);
        }
        let wait_ms = timeout_to_wait_ms(timeout);
        let st = unsafe { (self.lib.core_sync_operation)(self.session, syncp, wait_ms) };
        if st == MFX_ERR_NONE {
            Ok(true)
        } else if st == MFX_WRN_IN_EXECUTION {
            Ok(false)
        } else {
            Err(map_vpl_status("MFXVideoCORE_SyncOperation", st))
        }
    }

    fn take_bitstream(&mut self, slot: usize) -> std::result::Result<(Vec<u8>, u16), VplErr> {
        let s = self.slots[slot].as_mut();
        s.syncp = std::ptr::null_mut();
        let offset = s.bs.DataOffset as usize;
        let len = s.bs.DataLength as usize;
        let ftype = s.bs.FrameType;
        if offset.saturating_add(len) > s.bs_buf.len_bytes() {
            s.reset_bs();
            return Err(VplErr::Fatal("VPL bitstream length out of bounds".into()));
        }
        let bytes = s.bs_buf.as_slice()[offset..offset + len].to_vec();
        s.reset_bs();
        Ok((bytes, ftype))
    }

    fn discard_slot(&mut self, slot: usize) {
        let s = self.slots[slot].as_mut();
        s.syncp = std::ptr::null_mut();
        s.reset_bs();
    }

    fn reset_bitrate(
        &mut self,
        bitrate_bps: u32,
        _manual: bool,
    ) -> std::result::Result<(), VplErr> {
        let mut candidate_cfg = self.config;
        candidate_cfg.bitrate_bps = bitrate_bps;
        // 严格保持初始化期 BRCParamMultiplier / BufferSizeInKB / InitialDelayInKB 与 CO2 不变，
        // 仅热改 TargetKbps/MaxKbps，避免触发 MFX_ERR_INCOMPATIBLE_VIDEO_PARAM。
        let (mut candidate, _) =
            VplParamPack::build(&candidate_cfg, self.low_power, Some(self.init_brc))?;
        candidate.bind_ext_buffers(self.config.codec);

        let st = unsafe { (self.lib.encode_reset)(self.session, &mut candidate.video) };
        if st == MFX_WRN_PARTIAL_ACCELERATION {
            return Err(VplErr::Unsupported(
                "VPL MFXVideoENCODE_Reset returned PARTIAL_ACCELERATION".into(),
            ));
        }
        if st < MFX_ERR_NONE {
            return Err(map_vpl_status("MFXVideoENCODE_Reset", st));
        }
        self.config.bitrate_bps = bitrate_bps;
        Ok(())
    }

    fn drain_eos(&mut self) -> std::result::Result<Vec<(Vec<u8>, u16)>, VplErr> {
        let mut out = Vec::new();
        let s = self.slots[0].as_mut();
        for _ in 0..MAX_IN_FLIGHT {
            s.reset_bs();
            s.syncp = std::ptr::null_mut();
            let st = unsafe {
                (self.lib.encode_frame_async)(
                    self.session,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut s.bs,
                    &mut s.syncp,
                )
            };
            if st == MFX_ERR_MORE_DATA || (st >= MFX_ERR_NONE && s.syncp.is_null()) {
                s.syncp = std::ptr::null_mut();
                break;
            }
            if st < MFX_ERR_NONE {
                s.syncp = std::ptr::null_mut();
                return Err(map_vpl_status("MFXVideoENCODE_EncodeFrameAsync(EOS)", st));
            }
            let sync_st = unsafe { (self.lib.core_sync_operation)(self.session, s.syncp, 50) };
            s.syncp = std::ptr::null_mut();
            if sync_st != MFX_ERR_NONE {
                // 同步超时或设备错：禁止静默吞错导致下次复用仍在写入中的 slots[0].bs！
                return Err(VplErr::Fatal(format!(
                    "VPL drain_eos SyncOperation failed/timed out (st={sync_st})"
                )));
            }
            let off = s.bs.DataOffset as usize;
            let len = s.bs.DataLength as usize;
            if len > 0 && off.saturating_add(len) <= s.bs_buf.len_bytes() {
                out.push((s.bs_buf.as_slice()[off..off + len].to_vec(), s.bs.FrameType));
            }
            s.reset_bs();
        }
        Ok(out)
    }
}

/// 对外暴露的 Windows 原生 Intel oneVPL 编码器（封装 [`VplEngine`]）。
pub struct VplEncoder {
    engine: VplEngine<WinVplOps>,
}

impl VplEncoder {
    /// 创建原生 Intel oneVPL 2-deep D3D11 零拷贝编码器。
    pub fn new(
        shared: Arc<SharedDevice>,
        config: EncoderConfig,
    ) -> std::result::Result<Self, VplErr> {
        let ops = WinVplOps::new(shared, config)?;
        Ok(Self {
            engine: VplEngine::new(ops, config),
        })
    }
}

impl Encoder for VplEncoder {
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_idr: bool,
        deadline_ts: rc_types::Timestamp,
    ) -> Result<EncodedFrame> {
        self.engine.encode(frame, force_idr, deadline_ts)
    }

    fn capabilities(&self) -> EncoderCaps {
        self.engine.capabilities()
    }

    fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        self.engine.set_bitrate(bps)
    }

    fn set_bitrate_manual(&mut self, bps: u32) -> Result<()> {
        self.engine.set_bitrate_manual(bps)
    }

    fn request_idr(&mut self) {
        self.engine.request_idr();
    }

    fn flush(&mut self) -> Result<Vec<EncodedFrame>> {
        self.engine.flush()
    }

    fn supports_pipelined_encode(&self) -> bool {
        self.engine.supports_pipelined_encode()
    }

    fn submit_encode(
        &mut self,
        token: u64,
        frame: &CapturedFrame,
        force_idr: bool,
        deadline_ts: rc_types::Timestamp,
    ) -> Result<()> {
        self.engine
            .submit_encode(token, frame, force_idr, deadline_ts)
    }

    fn recv_encoded(&mut self, timeout: Duration) -> Result<Option<(u64, Result<EncodedFrame>)>> {
        self.engine.recv_encoded(timeout)
    }

    fn in_flight_count(&self) -> usize {
        self.engine.in_flight_count()
    }

    fn wants_idle_drain_for_pending_update(&self) -> bool {
        self.engine.wants_idle_drain_for_pending_update()
    }
}

/// 探测本机 Intel oneVPL 对指定 codec 的硬件编码能力（零残留会话）。
pub fn probe_vpl(shared: &SharedDevice, codec: Codec) -> Option<VplProbeInfo> {
    let adapter = shared.adapter_info();
    if adapter.vendor_id != VENDOR_INTEL {
        return None;
    }
    let lib = VplLibrary::load().ok()?;
    let (loader, session) = lib.open_d3d11_session(adapter.luid).ok()?;

    let mut result = None;
    let st_hdl = unsafe {
        (lib.core_set_handle)(session, MFX_HANDLE_D3D11_DEVICE, shared.device().as_raw())
    };
    if st_hdl >= MFX_ERR_NONE {
        let query_res = |res: Resolution, low_power: bool| -> bool {
            let probe_cfg = EncoderConfig {
                codec,
                resolution: res,
                fps: 60,
                bitrate_bps: 8_000_000,
                gop_len: 120,
                ..EncoderConfig::default()
            };
            let Ok((mut in_pack, _)) = VplParamPack::build(&probe_cfg, low_power, None) else {
                return false;
            };
            let Ok((mut out_pack, _)) = VplParamPack::build(&probe_cfg, low_power, None) else {
                return false;
            };
            in_pack.bind_ext_buffers(codec);
            out_pack.bind_ext_buffers(codec);
            let st =
                unsafe { (lib.encode_query)(session, &mut in_pack.video, &mut out_pack.video) };
            st >= MFX_ERR_NONE
                && st != MFX_WRN_PARTIAL_ACCELERATION
                && out_pack.video.mfx.GopRefDist <= 1
        };

        for low_power in [true, false] {
            if query_res(Resolution::new(1920, 1080), low_power) {
                let (max_w, max_h) = if query_res(Resolution::new(3840, 2160), low_power) {
                    (3840, 2160)
                } else {
                    (1920, 1080)
                };
                result = Some(VplProbeInfo {
                    codec,
                    max_width: max_w,
                    max_height: max_h,
                    low_power,
                    dynamic_bitrate: true,
                });
                break;
            }
        }
    }

    unsafe {
        let _ = (lib.close)(session);
        if !loader.is_null() {
            if let Some(d) = &lib.dispatch {
                (d.unload)(loader);
            }
        }
    }

    result
}
