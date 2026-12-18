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

mod params;
mod recovery;

use crate::abi::*;
use crate::adapter_match::{
    classify_adapter_match, impl_prefix_is_hw_d3d11, luid_from_bytes, AdapterMatch,
};
use crate::desktop_brc::{initial_brc, SlowResetGuard, SparseIdr};
use crate::engine::{VplEngine, VplErr, VplOps, VplProbeInfo, MAX_IN_FLIGHT};
pub use params::probe_vpl;
use params::{InitBrcEnvelope, VplParamPack};
use recovery::Recovery;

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

/// 枚举 oneVPL 实现数量上限（防御异常 runtime 无限返回成功）。
const MAX_VPL_IMPLS: u32 = 64;

struct VplDispatchApi {
    load: FnMfxLoad,
    unload: FnMfxUnload,
    create_config: FnMfxCreateConfig,
    set_config_filter_property: FnMfxSetConfigFilterProperty,
    create_session: FnMfxCreateSession,
    enum_implementations: FnMfxEnumImplementations,
    release_impl_description: FnMfxDispReleaseImplDescription,
}

struct VplLibrary {
    hmodule: HMODULE,
    dispatch: VplDispatchApi,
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

        let dispatch = VplDispatchApi {
            load: load_sym(hmodule, c"MFXLoad")?,
            unload: load_sym(hmodule, c"MFXUnload")?,
            create_config: load_sym(hmodule, c"MFXCreateConfig")?,
            set_config_filter_property: load_sym(hmodule, c"MFXSetConfigFilterProperty")?,
            create_session: load_sym(hmodule, c"MFXCreateSession")?,
            enum_implementations: load_sym(hmodule, c"MFXEnumImplementations")?,
            release_impl_description: load_sym(hmodule, c"MFXDispReleaseImplDescription")?,
        };

        Some(Self {
            hmodule,
            dispatch,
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
        adapter_device_id: u32,
    ) -> std::result::Result<(mfxLoader, mfxSession), VplErr> {
        if adapter_luid == 0 {
            return Err(VplErr::Unsupported(
                "adapter LUID is 0; cannot locate Intel oneVPL hardware adapter".into(),
            ));
        }

        struct LoaderGuard<'a> {
            dispatch: &'a VplDispatchApi,
            loader: mfxLoader,
        }
        impl Drop for LoaderGuard<'_> {
            fn drop(&mut self) {
                if !self.loader.is_null() {
                    unsafe { (self.dispatch.unload)(self.loader) };
                }
            }
        }

        struct ImplDescGuard<'a> {
            dispatch: &'a VplDispatchApi,
            loader: mfxLoader,
            hdl: mfxHDL,
        }
        impl Drop for ImplDescGuard<'_> {
            fn drop(&mut self) {
                if !self.hdl.is_null() {
                    unsafe {
                        let _ = (self.dispatch.release_impl_description)(self.loader, self.hdl);
                    }
                }
            }
        }

        let d = &self.dispatch;
        let loader = unsafe { (d.load)() };
        if loader.is_null() {
            return Err(VplErr::Unsupported("MFXLoad returned null".into()));
        }
        let mut loader_guard = LoaderGuard {
            dispatch: d,
            loader,
        };

        let set_filter = |prop: &'static std::ffi::CStr, val: mfxVariant| -> bool {
            let cfg = unsafe { (d.create_config)(loader_guard.loader) };
            if cfg.is_null() {
                return false;
            }
            let st = unsafe { (d.set_config_filter_property)(cfg, prop.as_ptr().cast(), val) };
            st == MFX_ERR_NONE
        };

        // oneVPL 2.x dispatcher 不支持按 DeviceLUID 过滤属性名；此处只过滤 HARDWARE + VIA_D3D11，
        // 随后经 MFXEnumImplementations + DEVICE_ID_EXTENDED 做逐卡 LUID 精确匹配（杜绝跨卡误连与软编回落）。
        if !set_filter(
            c"mfxImplDescription.Impl",
            mfxVariant::from_u32(MFX_IMPL_TYPE_HARDWARE),
        ) || !set_filter(
            c"mfxImplDescription.AccelerationMode",
            mfxVariant::from_u32(MFX_ACCEL_MODE_VIA_D3D11),
        ) {
            return Err(VplErr::Unsupported(
                "MFXSetConfigFilterProperty(HARDWARE + VIA_D3D11) failed".into(),
            ));
        }

        let mut exact_idx: Option<u32> = None;
        let mut fallback_idx: Option<u32> = None;

        for i in 0..MAX_VPL_IMPLS {
            let mut desc_hdl: mfxHDL = std::ptr::null_mut();
            let st_desc = unsafe {
                (d.enum_implementations)(
                    loader_guard.loader,
                    i,
                    MFX_IMPLCAPS_IMPLDESCSTRUCTURE,
                    &mut desc_hdl,
                )
            };
            if st_desc == MFX_ERR_NOT_FOUND {
                break;
            }
            if st_desc != MFX_ERR_NONE || desc_hdl.is_null() {
                if !desc_hdl.is_null() {
                    unsafe {
                        let _ = (d.release_impl_description)(loader_guard.loader, desc_hdl);
                    }
                }
                tracing::debug!(
                    index = i,
                    status = st_desc,
                    "[rc-encode-vpl] MFXEnumImplementations(IMPLDESCSTRUCTURE) failed"
                );
                continue;
            }
            let desc_guard = ImplDescGuard {
                dispatch: d,
                loader: loader_guard.loader,
                hdl: desc_hdl,
            };
            let prefix = unsafe { &*(desc_guard.hdl as *const mfxImplDescriptionPrefix) };
            if !impl_prefix_is_hw_d3d11(prefix) {
                tracing::debug!(
                    index = i,
                    "[rc-encode-vpl] skipping non-HW/D3D11 or unsupported-version oneVPL impl"
                );
                continue;
            }
            let head_vendor_id = prefix.VendorID;
            let head_device_id = prefix.Dev.DeviceID;
            drop(desc_guard);

            let mut ext_hdl: mfxHDL = std::ptr::null_mut();
            let st_ext = unsafe {
                (d.enum_implementations)(
                    loader_guard.loader,
                    i,
                    MFX_IMPLCAPS_DEVICE_ID_EXTENDED,
                    &mut ext_hdl,
                )
            };
            let ext_guard = if st_ext == MFX_ERR_NONE && !ext_hdl.is_null() {
                Some(ImplDescGuard {
                    dispatch: d,
                    loader: loader_guard.loader,
                    hdl: ext_hdl,
                })
            } else {
                if !ext_hdl.is_null() {
                    unsafe {
                        let _ = (d.release_impl_description)(loader_guard.loader, ext_hdl);
                    }
                }
                None
            };

            let match_tier = match &ext_guard {
                Some(g) => {
                    let dev = unsafe { &*(g.hdl as *const mfxExtendedDeviceId) };
                    let tier = classify_adapter_match(
                        head_vendor_id,
                        &head_device_id,
                        Some(dev),
                        adapter_luid,
                        adapter_device_id,
                    );
                    tracing::debug!(
                        index = i,
                        head_vendor = format_args!("0x{head_vendor_id:04x}"),
                        ext_vendor = format_args!("0x{:04x}", dev.VendorID),
                        ext_device = format_args!("0x{:04x}", dev.DeviceID),
                        luid_valid = dev.LUIDValid,
                        dev_luid = format_args!("0x{:016x}", luid_from_bytes(dev.DeviceLUID)),
                        target_luid = format_args!("0x{adapter_luid:016x}"),
                        ?tier,
                        "[rc-encode-vpl] adapter match evaluation"
                    );
                    tier
                }
                None => {
                    let tier = classify_adapter_match(
                        head_vendor_id,
                        &head_device_id,
                        None,
                        adapter_luid,
                        adapter_device_id,
                    );
                    tracing::debug!(
                        index = i,
                        status = st_ext,
                        head_vendor = format_args!("0x{head_vendor_id:04x}"),
                        ?tier,
                        "[rc-encode-vpl] DEVICE_ID_EXTENDED unavailable; evaluated via Vendor/DeviceID"
                    );
                    tier
                }
            };
            drop(ext_guard);

            match match_tier {
                AdapterMatch::ExactLuid => {
                    exact_idx = Some(i);
                    break;
                }
                AdapterMatch::IntelFallback => {
                    if fallback_idx.is_none() {
                        fallback_idx = Some(i);
                    }
                }
                AdapterMatch::Reject => {}
            }
        }

        let Some(chosen) = exact_idx.or(fallback_idx) else {
            tracing::warn!(
                target_luid = format_args!("0x{adapter_luid:016x}"),
                target_device = format_args!("0x{adapter_device_id:04x}"),
                "[rc-encode-vpl] no matching Intel oneVPL hardware D3D11 implementation found for target adapter"
            );
            return Err(VplErr::Unsupported(format!(
                "Intel oneVPL hardware D3D11 session unavailable on target adapter LUID 0x{adapter_luid:016x}"
            )));
        };

        if exact_idx.is_none() {
            tracing::info!(
                impl_index = chosen,
                target_luid = format_args!("0x{adapter_luid:016x}"),
                target_device = format_args!("0x{adapter_device_id:04x}"),
                "[rc-encode-vpl] runtime omitted valid LUID; falling back to verified Intel hardware D3D11 impl"
            );
        }

        let mut session: mfxSession = std::ptr::null_mut();
        let st = unsafe { (d.create_session)(loader_guard.loader, chosen, &mut session) };
        if st != MFX_ERR_NONE || session.is_null() {
            if !session.is_null() {
                // 必须在 loader_guard.drop() 执行 MFXUnload 之前先关闭 session，避免残留句柄泄漏/UAF。
                unsafe {
                    let _ = (self.close)(session);
                }
            }
            if st == MFX_ERR_NONE {
                return Err(VplErr::Fatal(
                    "MFXCreateSession returned MFX_ERR_NONE with null session".into(),
                ));
            }
            if st == MFX_WRN_PARTIAL_ACCELERATION {
                return Err(VplErr::Unsupported(
                    "MFXCreateSession returned MFX_WRN_PARTIAL_ACCELERATION (refusing software fallback)".into(),
                ));
            }
            return Err(map_vpl_status("MFXCreateSession", st));
        }

        let out_loader = loader_guard.loader;
        loader_guard.loader = std::ptr::null_mut();
        Ok((out_loader, session))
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
    sparse_idr: SparseIdr,
    recovery: Recovery,
    slow_reset: SlowResetGuard,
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
                (self.lib.dispatch.unload)(self.loader);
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
        let (loader, session) = lib.open_d3d11_session(adapter.luid, adapter.device_id)?;

        let cleanup_session = |lib: &VplLibrary, loader: mfxLoader, session: mfxSession| unsafe {
            if !session.is_null() {
                let _ = (lib.close)(session);
            }
            if !loader.is_null() {
                (lib.dispatch.unload)(loader);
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
            let st_init = pack.init(&lib, session, config.codec);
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
                    let max_init = queried.mfx.BufferSizeInKB.saturating_sub(1).max(1);
                    let init_kb = if queried.mfx.InitialDelayInKB > 0 {
                        queried.mfx.InitialDelayInKB.min(max_init)
                    } else {
                        brc_env.init_kb.min(max_init)
                    };
                    InitBrcEnvelope {
                        brc_mult: queried.mfx.BRCParamMultiplier.max(1),
                        buf_kb: queried.mfx.BufferSizeInKB,
                        init_kb,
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

        let recovery = Recovery::probe(&lib, session, config.codec);
        let vbv_kb = init_brc.buffer_kb();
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
            vbv_kb,
            initial_kb = u32::from(init_brc.init_kb) * u32::from(init_brc.brc_mult),
            sparse_idr = ?recovery,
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
            sparse_idr: SparseIdr::new(config.bitrate_bps, vbv_kb),
            recovery,
            slow_reset: SlowResetGuard::default(),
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
        remaining_budget_us: i32,
    ) -> std::result::Result<(), VplErr> {
        // `mfxvideo.h:421`: 先检查目标表面未锁定，避免锁定错误路径提前触发 Reset 或推进状态。
        if self.slots[slot].surface.Data.Locked != 0 {
            return Err(VplErr::Fatal(format!(
                "VPL slot {slot} surface still locked by runtime (Locked={})",
                self.slots[slot].surface.Data.Locked
            )));
        }
        let wall_now = std::time::Instant::now();
        let now_us = timestamp_us as u32;
        let plan = self
            .sparse_idr
            .peek(now_us, wall_now, self.config.fps, force_idr);
        let credit = self.prepare_sparse_idr(
            plan.missed,
            plan.allow_hevc_reset,
            now_us,
            wall_now,
            remaining_budget_us,
        )?;
        let s = self.slots[slot].as_mut();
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
            ctrl.SkipFrame = credit;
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
            self.sparse_idr.commit(timestamp_us as u32, wall_now, plan);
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
        self.recovery.configure_reset(&mut candidate);
        candidate.bind_ext_buffers(self.config.codec);

        let st = unsafe { (self.lib.encode_reset)(self.session, &mut candidate.video) };
        if st == MFX_WRN_PARTIAL_ACCELERATION {
            // `st > 0` 表示活跃会话已落入部分软加速，必须返回 Fatal 毒化会话触发干净回退，
            // 不可返回 Unsupported 被 `VplEngine` 静默吞成 `Ok(())`。
            return Err(VplErr::Fatal(
                "VPL MFXVideoENCODE_Reset returned PARTIAL_ACCELERATION".into(),
            ));
        }
        if st < MFX_ERR_NONE {
            return Err(map_vpl_status("MFXVideoENCODE_Reset", st));
        }
        if self.config.codec == Codec::H264 {
            self.recovery = Recovery::probe(&self.lib, self.session, self.config.codec);
        }
        self.sparse_idr
            .update_bitrate(bitrate_bps, self.init_brc.buffer_kb());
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

    fn max_in_flight(&self) -> Option<usize> {
        self.engine.max_in_flight()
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
