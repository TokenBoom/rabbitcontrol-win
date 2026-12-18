//! Windows 平台 NVIDIA NVENC 动态加载与 D3D11 零拷贝后端实现。

#![allow(unsafe_code)] // NVENC / Win32 LoadLibraryExW / Event FFI 边界

use std::ffi::c_void;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rc_capture::{CapturedFrame, FrameTexture};
use rc_d3d11::{InFlightTextureGuard, SharedDevice};
use rc_encode::{Codec, Encoder, EncoderConfig};
use rc_types::{Resolution, Result};
use windows::core::{Interface, PCSTR, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, FreeLibrary, HANDLE, HMODULE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_TEXTURE2D_DESC};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};

use crate::abi::*;
use crate::engine::{NvencEngine, NvencErr, NvencOps, NvencProbeInfo, MAX_IN_FLIGHT};

type FnGetMaxSupportedVersion = unsafe extern "system" fn(*mut u32) -> u32;
type FnCreateInstance = unsafe extern "system" fn(*mut NvEncodeApiFunctionList) -> u32;

type FnOpenEncodeSessionEx =
    unsafe extern "system" fn(*mut NvEncOpenSessionExParams, *mut *mut c_void) -> u32;
type FnGetEncodeGuidCount = unsafe extern "system" fn(*mut c_void, *mut u32) -> u32;
type FnGetEncodeGuids = unsafe extern "system" fn(*mut c_void, *mut Guid, u32, *mut u32) -> u32;
type FnGetEncodeCaps =
    unsafe extern "system" fn(*mut c_void, Guid, *mut NvEncCapsParam, *mut i32) -> u32;
type FnGetEncodePresetConfigEx =
    unsafe extern "system" fn(*mut c_void, Guid, Guid, u32, *mut NvEncPresetConfig) -> u32;
type FnInitializeEncoder =
    unsafe extern "system" fn(*mut c_void, *mut NvEncInitializeParams) -> u32;
type FnCreateBitstreamBuffer =
    unsafe extern "system" fn(*mut c_void, *mut NvEncCreateBitstreamBuffer) -> u32;
type FnDestroyBitstreamBuffer = unsafe extern "system" fn(*mut c_void, usize) -> u32;
type FnRegisterAsyncEvent = unsafe extern "system" fn(*mut c_void, *mut NvEncEventParams) -> u32;
type FnUnregisterAsyncEvent = unsafe extern "system" fn(*mut c_void, *mut NvEncEventParams) -> u32;
type FnRegisterResource = unsafe extern "system" fn(*mut c_void, *mut NvEncRegisterResource) -> u32;
type FnUnregisterResource = unsafe extern "system" fn(*mut c_void, usize) -> u32;
type FnMapInputResource = unsafe extern "system" fn(*mut c_void, *mut NvEncMapInputResource) -> u32;
type FnUnmapInputResource = unsafe extern "system" fn(*mut c_void, usize) -> u32;
type FnEncodePicture = unsafe extern "system" fn(*mut c_void, *mut NvEncPicParams) -> u32;
type FnLockBitstream = unsafe extern "system" fn(*mut c_void, *mut NvEncLockBitstream) -> u32;
type FnUnlockBitstream = unsafe extern "system" fn(*mut c_void, usize) -> u32;
type FnReconfigureEncoder =
    unsafe extern "system" fn(*mut c_void, *mut NvEncReconfigureParams) -> u32;
type FnDestroyEncoder = unsafe extern "system" fn(*mut c_void) -> u32;

struct NvencLibrary {
    _module: HMODULE,
    fns: NvEncodeApiFunctionList,
}

// SAFETY: `nvEncodeAPI64.dll` 进程级常驻加载，函数指针表只读不可变。
unsafe impl Send for NvencLibrary {}
unsafe impl Sync for NvencLibrary {}

static NVENC_LIB: OnceLock<std::result::Result<NvencLibrary, String>> = OnceLock::new();

fn load_library() -> std::result::Result<&'static NvencLibrary, NvencErr> {
    let res = NVENC_LIB.get_or_init(|| {
        let dll_wide: Vec<u16> = "nvEncodeAPI64.dll\0".encode_utf16().collect();
        // 仅从 System32 加载系统驱动自带 DLL，防便携目录 DLL 搜索劫持。
        let module = unsafe {
            LoadLibraryExW(
                PCWSTR(dll_wide.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .map_err(|e| format!("未找到系统驱动 nvEncodeAPI64.dll：{e}"))?;

        let get_ver_sym = unsafe {
            GetProcAddress(
                module,
                PCSTR(c"NvEncodeAPIGetMaxSupportedVersion".as_ptr().cast()),
            )
        };
        if let Some(sym) = get_ver_sym {
            let get_ver: FnGetMaxSupportedVersion = unsafe { std::mem::transmute_copy(&sym) };
            let mut max_ver = 0u32;
            let st = unsafe { get_ver(&mut max_ver) };
            if st == NV_ENC_SUCCESS {
                let major = max_ver >> 4;
                let minor = max_ver & 0x0f;
                if (major, minor) < (NVENCAPI_MAJOR_VERSION, NVENCAPI_MINOR_VERSION) {
                    unsafe {
                        let _ = FreeLibrary(module);
                    }
                    return Err(format!(
                        "NVIDIA 驱动 NVENC API {major}.{minor} 低于所需 {NVENCAPI_MAJOR_VERSION}.{NVENCAPI_MINOR_VERSION}"
                    ));
                }
            }
        }

        let Some(create_sym) = (unsafe {
            GetProcAddress(
                module,
                PCSTR(c"NvEncodeAPICreateInstance".as_ptr().cast()),
            )
        }) else {
            unsafe {
                let _ = FreeLibrary(module);
            }
            return Err("nvEncodeAPI64.dll 缺少 NvEncodeAPICreateInstance".to_string());
        };
        let create_inst: FnCreateInstance = unsafe { std::mem::transmute_copy(&create_sym) };
        let mut fns = NvEncodeApiFunctionList::default();
        let st = unsafe { create_inst(&mut fns) };
        if st != NV_ENC_SUCCESS {
            unsafe {
                let _ = FreeLibrary(module);
            }
            return Err(format!("NvEncodeAPICreateInstance 失败（status={st}）"));
        }
        Ok(NvencLibrary {
            _module: module,
            fns,
        })
    });
    res.as_ref().map_err(|e| NvencErr::Unsupported(e.clone()))
}

fn map_status(op: &str, status: u32) -> NvencErr {
    match status {
        NV_ENC_ERR_NO_ENCODE_DEVICE
        | NV_ENC_ERR_UNSUPPORTED_DEVICE
        | NV_ENC_ERR_UNSUPPORTED_PARAM
        | NV_ENC_ERR_INVALID_VERSION => NvencErr::Unsupported(format!("{op} 不支持（{status}）")),
        NV_ENC_ERR_OUT_OF_MEMORY | NV_ENC_ERR_INCOMPATIBLE_CLIENT_KEY => {
            NvencErr::SessionLimit(format!("{op} 触发驱动会话/显存上限（{status}）"))
        }
        NV_ENC_ERR_ENCODER_BUSY | NV_ENC_ERR_LOCK_BUSY | NV_ENC_ERR_NEED_MORE_INPUT => {
            NvencErr::Busy(format!("{op} 瞬时忙（{status}）"))
        }
        NV_ENC_ERR_DEVICE_NOT_EXIST | NV_ENC_ERR_INVALID_DEVICE => {
            NvencErr::DeviceLost(format!("{op} 显卡设备失效（{status}）"))
        }
        _ => NvencErr::Fatal(format!("{op} 失败（status={status}）")),
    }
}

fn codec_guid(codec: Codec) -> Guid {
    match codec {
        Codec::H264 => NV_ENC_CODEC_H264_GUID,
        Codec::Hevc => NV_ENC_CODEC_HEVC_GUID,
        Codec::Av1 => NV_ENC_CODEC_AV1_GUID,
    }
}

fn profile_guid(codec: Codec) -> Guid {
    match codec {
        Codec::H264 => NV_ENC_H264_PROFILE_HIGH_GUID,
        Codec::Hevc => NV_ENC_HEVC_PROFILE_MAIN_GUID,
        Codec::Av1 => NV_ENC_AV1_PROFILE_MAIN_GUID,
    }
}

fn preset_guid(codec: Codec) -> Guid {
    match codec {
        Codec::H264 | Codec::Hevc => NV_ENC_PRESET_P3_GUID,
        Codec::Av1 => NV_ENC_PRESET_P4_GUID,
    }
}

macro_rules! load_fn {
    ($lib:expr, $off:expr, $ty:ty, $name:literal) => {{
        let ptr = $lib
            .fns
            .fn_ptr($off)
            .ok_or_else(|| NvencErr::Unsupported(format!("NVENC 缺少导出函数 {}", $name)))?;
        unsafe { std::mem::transmute::<*const c_void, $ty>(ptr) }
    }};
}

fn open_session(
    lib: &'static NvencLibrary,
    shared: &SharedDevice,
) -> std::result::Result<*mut c_void, NvencErr> {
    let open_fn = load_fn!(
        lib,
        NvEncodeApiFunctionList::OFF_OPEN_ENCODE_SESSION_EX,
        FnOpenEncodeSessionEx,
        "nvEncOpenEncodeSessionEx"
    );
    let dev = shared.device();
    let mut params = NvEncOpenSessionExParams::directx(Interface::as_raw(&dev));
    let mut session: *mut c_void = std::ptr::null_mut();
    let st = unsafe { open_fn(&mut params, &mut session) };
    if st != NV_ENC_SUCCESS || session.is_null() {
        if !session.is_null() {
            destroy_session(lib, session);
        }
        return Err(map_status("nvEncOpenEncodeSessionEx", st));
    }
    Ok(session)
}

fn destroy_session(lib: &'static NvencLibrary, session: *mut c_void) {
    if session.is_null() {
        return;
    }
    if let Some(ptr) = lib.fns.fn_ptr(NvEncodeApiFunctionList::OFF_DESTROY_ENCODER) {
        let destroy_fn: FnDestroyEncoder = unsafe { std::mem::transmute_copy(&ptr) };
        unsafe {
            let _ = destroy_fn(session);
        }
    }
}

fn query_cap(
    lib: &'static NvencLibrary,
    session: *mut c_void,
    guid: Guid,
    cap: u32,
) -> std::result::Result<i32, NvencErr> {
    let cap_fn = load_fn!(
        lib,
        NvEncodeApiFunctionList::OFF_GET_ENCODE_CAPS,
        FnGetEncodeCaps,
        "nvEncGetEncodeCaps"
    );
    let mut param = NvEncCapsParam::new(cap);
    let mut val = 0i32;
    let st = unsafe { cap_fn(session, guid, &mut param, &mut val) };
    if st != NV_ENC_SUCCESS {
        return Err(map_status("nvEncGetEncodeCaps", st));
    }
    Ok(val)
}

fn supports_codec_guid(
    lib: &'static NvencLibrary,
    session: *mut c_void,
    want: Guid,
) -> std::result::Result<bool, NvencErr> {
    let count_fn = load_fn!(
        lib,
        NvEncodeApiFunctionList::OFF_GET_ENCODE_GUID_COUNT,
        FnGetEncodeGuidCount,
        "nvEncGetEncodeGUIDCount"
    );
    let list_fn = load_fn!(
        lib,
        NvEncodeApiFunctionList::OFF_GET_ENCODE_GUIDS,
        FnGetEncodeGuids,
        "nvEncGetEncodeGUIDs"
    );
    let mut count = 0u32;
    let st = unsafe { count_fn(session, &mut count) };
    if st != NV_ENC_SUCCESS || count == 0 {
        return Ok(false);
    }
    let mut guids = vec![Guid::default(); count as usize];
    let mut actual = 0u32;
    let st = unsafe { list_fn(session, guids.as_mut_ptr(), count, &mut actual) };
    if st != NV_ENC_SUCCESS {
        return Err(map_status("nvEncGetEncodeGUIDs", st));
    }
    let valid_len = (actual as usize).min(guids.len());
    Ok(guids[..valid_len].contains(&want))
}

/// 探测当前编码 NVIDIA GPU 是否支持指定 `codec` 的 NVENC 硬编与硬件能力上限。
pub fn probe_nvenc(codec: Codec) -> std::result::Result<NvencProbeInfo, NvencErr> {
    let shared = SharedDevice::for_encode().map_err(NvencErr::Unsupported)?;
    probe_nvenc_with_device(&shared, codec)
}

/// 在指定 `SharedDevice` 上探测 NVIDIA GPU 是否支持 `codec` 的 NVENC 硬编与硬件能力上限。
pub fn probe_nvenc_with_device(
    shared: &Arc<SharedDevice>,
    codec: Codec,
) -> std::result::Result<NvencProbeInfo, NvencErr> {
    if shared.adapter_info().vendor_id != rc_d3d11::VENDOR_NVIDIA {
        return Err(NvencErr::Unsupported(
            "当前共享 D3D11 设备非 NVIDIA 显卡".into(),
        ));
    }
    let lib = load_library()?;
    let session = open_session(lib, shared)?;
    let guid = codec_guid(codec);
    let result = (|| {
        if !supports_codec_guid(lib, session, guid)? {
            return Err(NvencErr::Unsupported(format!(
                "当前 NVIDIA 显卡不支持 {codec:?} NVENC 编码"
            )));
        }
        let max_w = query_cap(lib, session, guid, NV_ENC_CAPS_WIDTH_MAX)?.max(0) as u32;
        let max_h = query_cap(lib, session, guid, NV_ENC_CAPS_HEIGHT_MAX)?.max(0) as u32;
        let async_supported =
            query_cap(lib, session, guid, NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT).unwrap_or(0) > 0;
        let dynamic_bitrate =
            query_cap(lib, session, guid, NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE).unwrap_or(0) > 0;
        Ok(NvencProbeInfo {
            codec,
            max_width: max_w.min(4096),
            max_height: max_h.min(4096),
            async_supported,
            dynamic_bitrate,
        })
    })();
    destroy_session(lib, session);
    result
}

/// 在途槽位守卫：同时保活 D3D11 纹理 COM 引用并登记进 `InFlightTextureSet` 防止采集覆写。
pub struct WinInFlightGuard {
    _in_flight: Option<InFlightTextureGuard>,
    _texture: ID3D11Texture2D,
}

// SAFETY: `ID3D11Texture2D` 创建在已开启 `SetMultithreadProtected(true)` 的 `SharedDevice` 上。
unsafe impl Send for WinInFlightGuard {}

/// 注册缓存持有的纹理强引用（防 OS 地址复用引发 ABA 崩溃）。
pub struct WinTexOwner(#[allow(dead_code)] ID3D11Texture2D);
unsafe impl Send for WinTexOwner {}

struct SlotResources {
    bitstream: usize,
    event: HANDLE,
    event_registered: bool,
}

/// Windows NVENC 真实底层操作实现。
pub struct WinNvencOps {
    lib: &'static NvencLibrary,
    shared: Arc<SharedDevice>,
    session: *mut c_void,
    codec: Codec,
    init_params: NvEncInitializeParams,
    encode_cfg: Box<NvEncConfig>,
    slots: [SlotResources; MAX_IN_FLIGHT],
    /// 专供 `flush_eos` 使用的独立完成事件，彻底与 `slots[0].event` 隔离防假唤醒相位偏移。
    eos_event: HANDLE,
    eos_event_registered: bool,
    async_mode: bool,
    dynamic_bitrate: bool,
    max_resolution: Resolution,
}

// SAFETY: `WinNvencOps` 随 `NvencEngine` 独占于单个编码线程使用，不跨线程并发访问。
unsafe impl Send for WinNvencOps {}

impl WinNvencOps {
    fn create(cfg: EncoderConfig) -> std::result::Result<Self, NvencErr> {
        let shared = SharedDevice::for_encode().map_err(NvencErr::Unsupported)?;
        Self::create_with_device(shared, cfg)
    }

    fn create_with_device(
        shared: Arc<SharedDevice>,
        cfg: EncoderConfig,
    ) -> std::result::Result<Self, NvencErr> {
        if shared.adapter_info().vendor_id != rc_d3d11::VENDOR_NVIDIA {
            return Err(NvencErr::Unsupported("当前共享设备非 NVIDIA 显卡".into()));
        }
        let lib = load_library()?;
        let session = open_session(lib, &shared)?;
        let res = Self::init_after_session(lib, shared, session, cfg);
        if res.is_err() {
            destroy_session(lib, session);
        }
        res
    }

    fn init_after_session(
        lib: &'static NvencLibrary,
        shared: Arc<SharedDevice>,
        session: *mut c_void,
        cfg: EncoderConfig,
    ) -> std::result::Result<Self, NvencErr> {
        let guid = codec_guid(cfg.codec);
        if !supports_codec_guid(lib, session, guid)? {
            return Err(NvencErr::Unsupported(format!(
                "NVIDIA 显卡不支持 {:?} 编码",
                cfg.codec
            )));
        }
        let max_w = query_cap(lib, session, guid, NV_ENC_CAPS_WIDTH_MAX)
            .unwrap_or(4096)
            .clamp(1920, 4096) as u32;
        let max_h = query_cap(lib, session, guid, NV_ENC_CAPS_HEIGHT_MAX)
            .unwrap_or(2304)
            .clamp(1080, 4096) as u32;
        if cfg.resolution.width > max_w || cfg.resolution.height > max_h {
            return Err(NvencErr::Unsupported(format!(
                "分辨率 {}x{} 超过 NVENC 上限 {max_w}x{max_h}",
                cfg.resolution.width, cfg.resolution.height
            )));
        }
        let async_mode =
            query_cap(lib, session, guid, NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT).unwrap_or(0) > 0;
        let dynamic_bitrate =
            query_cap(lib, session, guid, NV_ENC_CAPS_SUPPORT_DYN_BITRATE_CHANGE).unwrap_or(1) > 0;

        let preset = preset_guid(cfg.codec);
        let get_preset_fn = load_fn!(
            lib,
            NvEncodeApiFunctionList::OFF_GET_ENCODE_PRESET_CONFIG_EX,
            FnGetEncodePresetConfigEx,
            "nvEncGetEncodePresetConfigEx"
        );
        let mut preset_cfg = NvEncPresetConfig::default();
        let st = unsafe {
            get_preset_fn(
                session,
                guid,
                preset,
                NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                &mut preset_cfg,
            )
        };
        if st != NV_ENC_SUCCESS {
            return Err(map_status("nvEncGetEncodePresetConfigEx", st));
        }

        let mut encode_cfg = preset_cfg.extract_config();
        encode_cfg.set_profile_guid(profile_guid(cfg.codec));
        encode_cfg.set_gop_and_frame_mode(NVENC_INFINITE_GOPLENGTH, 1);
        let vbv_bits = compute_vbv_bits(cfg.bitrate_bps, cfg.fps);
        encode_cfg.configure_low_latency_cbr(cfg.bitrate_bps, vbv_bits, true, None);
        match cfg.codec {
            Codec::H264 => encode_cfg.configure_h264(),
            Codec::Hevc => encode_cfg.configure_hevc(),
            Codec::Av1 => encode_cfg.configure_av1(),
        }

        let mut init_params = NvEncInitializeParams::new(
            guid,
            preset,
            cfg.resolution.width,
            cfg.resolution.height,
            cfg.fps,
            async_mode,
            encode_cfg.as_mut() as *mut NvEncConfig,
        );
        let init_fn = load_fn!(
            lib,
            NvEncodeApiFunctionList::OFF_INITIALIZE_ENCODER,
            FnInitializeEncoder,
            "nvEncInitializeEncoder"
        );
        let st = unsafe { init_fn(session, &mut init_params) };
        if st != NV_ENC_SUCCESS {
            return Err(map_status("nvEncInitializeEncoder", st));
        }

        // 分配 2 个独立槽位的输出 bitstream 缓冲与可选异步 Win32 事件。
        let create_bs_fn = load_fn!(
            lib,
            NvEncodeApiFunctionList::OFF_CREATE_BITSTREAM_BUFFER,
            FnCreateBitstreamBuffer,
            "nvEncCreateBitstreamBuffer"
        );
        let reg_evt_fn = load_fn!(
            lib,
            NvEncodeApiFunctionList::OFF_REGISTER_ASYNC_EVENT,
            FnRegisterAsyncEvent,
            "nvEncRegisterAsyncEvent"
        );

        let mut slots_vec: Vec<SlotResources> = Vec::with_capacity(MAX_IN_FLIGHT);
        for _ in 0..MAX_IN_FLIGHT {
            let mut bs = NvEncCreateBitstreamBuffer::default();
            let st = unsafe { create_bs_fn(session, &mut bs) };
            if st != NV_ENC_SUCCESS || bs.bitstream_buffer() == 0 {
                cleanup_partial_slots(lib, session, &mut slots_vec);
                return Err(map_status("nvEncCreateBitstreamBuffer", st));
            }
            let (event, registered) = if async_mode {
                let evt = unsafe { CreateEventW(None, false, false, None) }.map_err(|e| {
                    cleanup_partial_slots(lib, session, &mut slots_vec);
                    destroy_bs(lib, session, bs.bitstream_buffer());
                    NvencErr::Fatal(format!("CreateEventW 失败：{e}"))
                })?;
                let mut ep = NvEncEventParams::new(evt.0);
                let st = unsafe { reg_evt_fn(session, &mut ep) };
                if st != NV_ENC_SUCCESS {
                    unsafe {
                        let _ = CloseHandle(evt);
                    }
                    cleanup_partial_slots(lib, session, &mut slots_vec);
                    destroy_bs(lib, session, bs.bitstream_buffer());
                    return Err(map_status("nvEncRegisterAsyncEvent", st));
                }
                (evt, true)
            } else {
                (HANDLE::default(), false)
            };
            slots_vec.push(SlotResources {
                bitstream: bs.bitstream_buffer(),
                event,
                event_registered: registered,
            });
        }
        let (eos_event, eos_event_registered) = if async_mode {
            let evt = unsafe { CreateEventW(None, false, false, None) }.map_err(|e| {
                cleanup_partial_slots(lib, session, &mut slots_vec);
                NvencErr::Fatal(format!("CreateEventW(EOS) 失败：{e}"))
            })?;
            let mut ep = NvEncEventParams::new(evt.0);
            let st = unsafe { reg_evt_fn(session, &mut ep) };
            if st != NV_ENC_SUCCESS {
                unsafe {
                    let _ = CloseHandle(evt);
                }
                cleanup_partial_slots(lib, session, &mut slots_vec);
                return Err(map_status("nvEncRegisterAsyncEvent(EOS)", st));
            }
            (evt, true)
        } else {
            (HANDLE::default(), false)
        };
        let slots: [SlotResources; MAX_IN_FLIGHT] = slots_vec
            .try_into()
            .unwrap_or_else(|_| unreachable!("slots length == MAX_IN_FLIGHT"));

        tracing::info!(
            "[rc-encode-nvenc] 初始化成功：{:?} {}x{} @{}fps {}bps async={} dyn_bitrate={}",
            cfg.codec,
            cfg.resolution.width,
            cfg.resolution.height,
            cfg.fps,
            cfg.bitrate_bps,
            async_mode,
            dynamic_bitrate
        );

        Ok(Self {
            lib,
            shared,
            session,
            codec: cfg.codec,
            init_params,
            encode_cfg,
            slots,
            eos_event,
            eos_event_registered,
            async_mode,
            dynamic_bitrate,
            max_resolution: Resolution::new(max_w, max_h),
        })
    }

    fn reconfigure_inner(
        &mut self,
        bitrate_bps: u32,
        vbv_bits: u32,
        manual: bool,
        reset_encoder: bool,
        force_idr: bool,
        soft_reject_invalid_param: bool,
    ) -> std::result::Result<(), NvencErr> {
        let reconf_fn = load_fn!(
            self.lib,
            NvEncodeApiFunctionList::OFF_RECONFIGURE_ENCODER,
            FnReconfigureEncoder,
            "nvEncReconfigureEncoder"
        );
        // 手动切低码率（<= 6 Mbps）时按对应 codec 标度收紧 QP 下限：
        // H.264/HEVC QP 范围 0..51；AV1 为 qindex 0..255（绝不可套用 44 否则码率爆炸）。
        let qp_bounds = if manual && bitrate_bps <= 6_000_000 {
            match self.codec {
                Codec::H264 | Codec::Hevc => Some((20, 44)),
                Codec::Av1 => Some((80, 210)),
            }
        } else {
            None
        };
        // 先克隆临时配置再下发，防止驱动拒绝时脏写 `self.encode_cfg`；严禁改动 frameRateNum/VUI/Profile。
        let mut candidate_cfg = self.encode_cfg.clone();
        candidate_cfg.configure_low_latency_cbr(bitrate_bps, vbv_bits, true, qp_bounds);
        let mut candidate_init = self.init_params.clone();
        candidate_init.set_encode_config_ptr(candidate_cfg.as_mut() as *mut NvEncConfig);
        let mut params = NvEncReconfigureParams::new(&candidate_init, reset_encoder, force_idr);
        let st = unsafe { reconf_fn(self.session, &mut params) };
        if st != NV_ENC_SUCCESS {
            if soft_reject_invalid_param
                && matches!(st, NV_ENC_ERR_INVALID_PARAM | NV_ENC_ERR_UNSUPPORTED_PARAM)
            {
                return Err(NvencErr::Unsupported(format!(
                    "nvEncReconfigureEncoder(sparse) 不支持（{st}）"
                )));
            }
            return Err(map_status("nvEncReconfigureEncoder", st));
        }
        *self.encode_cfg = *candidate_cfg;
        self.init_params
            .set_encode_config_ptr(self.encode_cfg.as_mut() as *mut NvEncConfig);
        Ok(())
    }
}

fn destroy_bs(lib: &'static NvencLibrary, session: *mut c_void, bs: usize) {
    if bs == 0 {
        return;
    }
    if let Some(ptr) = lib
        .fns
        .fn_ptr(NvEncodeApiFunctionList::OFF_DESTROY_BITSTREAM_BUFFER)
    {
        let f: FnDestroyBitstreamBuffer = unsafe { std::mem::transmute_copy(&ptr) };
        unsafe {
            let _ = f(session, bs);
        }
    }
}

fn cleanup_partial_slots(
    lib: &'static NvencLibrary,
    session: *mut c_void,
    slots: &mut Vec<SlotResources>,
) {
    let unreg_evt: Option<FnUnregisterAsyncEvent> = lib
        .fns
        .fn_ptr(NvEncodeApiFunctionList::OFF_UNREGISTER_ASYNC_EVENT)
        .map(|p| unsafe { std::mem::transmute_copy(&p) });
    for s in slots.drain(..) {
        if s.event_registered && !s.event.is_invalid() {
            if let Some(f) = unreg_evt {
                let mut ep = NvEncEventParams::new(s.event.0);
                unsafe {
                    let _ = f(session, &mut ep);
                }
            }
            unsafe {
                let _ = CloseHandle(s.event);
            }
        }
        destroy_bs(lib, session, s.bitstream);
    }
}

impl Drop for WinNvencOps {
    fn drop(&mut self) {
        let unreg_evt: Option<FnUnregisterAsyncEvent> = self
            .lib
            .fns
            .fn_ptr(NvEncodeApiFunctionList::OFF_UNREGISTER_ASYNC_EVENT)
            .map(|p| unsafe { std::mem::transmute_copy(&p) });
        for s in &mut self.slots {
            if s.event_registered && !s.event.is_invalid() {
                if let Some(f) = unreg_evt {
                    let mut ep = NvEncEventParams::new(s.event.0);
                    unsafe {
                        let _ = f(self.session, &mut ep);
                    }
                }
                unsafe {
                    let _ = CloseHandle(s.event);
                }
                s.event = HANDLE::default();
                s.event_registered = false;
            }
            destroy_bs(self.lib, self.session, s.bitstream);
            s.bitstream = 0;
        }
        if self.eos_event_registered && !self.eos_event.is_invalid() {
            if let Some(f) = unreg_evt {
                let mut ep = NvEncEventParams::new(self.eos_event.0);
                unsafe {
                    let _ = f(self.session, &mut ep);
                }
            }
            unsafe {
                let _ = CloseHandle(self.eos_event);
            }
            self.eos_event = HANDLE::default();
            self.eos_event_registered = false;
        }
        destroy_session(self.lib, self.session);
        self.session = std::ptr::null_mut();
    }
}

impl NvencOps for WinNvencOps {
    type TexOwner = WinTexOwner;
    type InFlightGuard = WinInFlightGuard;

    fn is_async_mode(&self) -> bool {
        self.async_mode
    }

    fn supports_dynamic_bitrate(&self) -> bool {
        self.dynamic_bitrate
    }

    fn max_resolution(&self) -> Resolution {
        self.max_resolution
    }

    fn prepare_input(
        &mut self,
        frame: &CapturedFrame,
        expected: Resolution,
    ) -> std::result::Result<(usize, Self::TexOwner, Self::InFlightGuard), NvencErr> {
        let FrameTexture::D3D11(raw) = frame.texture else {
            return Err(NvencErr::Fatal("输入纹理非 D3D11".into()));
        };
        if raw.is_null() {
            return Err(NvencErr::Fatal("输入 D3D11 纹理为空指针".into()));
        }
        // SAFETY: `frame` 持有 `resource_guard` 保活该 `ID3D11Texture2D`；借用后立即 clone 增加 COM 引用。
        let borrowed: std::mem::ManuallyDrop<ID3D11Texture2D> =
            unsafe { std::mem::ManuallyDrop::new(ID3D11Texture2D::from_raw(raw)) };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { borrowed.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_NV12 {
            return Err(NvencErr::Fatal(format!(
                "输入纹理格式 {:?} 非 DXGI_FORMAT_NV12",
                desc.Format
            )));
        }
        if desc.Width != expected.width || desc.Height != expected.height {
            return Err(NvencErr::Fatal(format!(
                "输入纹理尺寸 {}x{} 与编码配置 {}x{} 不一致",
                desc.Width, desc.Height, expected.width, expected.height
            )));
        }
        let owner = WinTexOwner((*borrowed).clone());
        let held_tex = (*borrowed).clone();
        let in_flight = self.shared.in_flight_textures().acquire(raw as usize);
        Ok((
            raw as usize,
            owner,
            WinInFlightGuard {
                _in_flight: in_flight,
                _texture: held_tex,
            },
        ))
    }

    fn register_resource(&mut self, tex_key: usize) -> std::result::Result<usize, NvencErr> {
        let reg_fn = load_fn!(
            self.lib,
            NvEncodeApiFunctionList::OFF_REGISTER_RESOURCE,
            FnRegisterResource,
            "nvEncRegisterResource"
        );
        let width = u32::from_le_bytes(self.init_params.raw[36..40].try_into().expect("w"));
        let height = u32::from_le_bytes(self.init_params.raw[40..44].try_into().expect("h"));
        let mut param = NvEncRegisterResource::d3d11_nv12(tex_key as *mut c_void, width, height);
        let st = unsafe { reg_fn(self.session, &mut param) };
        if st != NV_ENC_SUCCESS || param.registered_ptr() == 0 {
            return Err(map_status("nvEncRegisterResource", st));
        }
        Ok(param.registered_ptr())
    }

    fn unregister_resource(&mut self, reg_ptr: usize) {
        if reg_ptr == 0 {
            return;
        }
        if let Some(ptr) = self
            .lib
            .fns
            .fn_ptr(NvEncodeApiFunctionList::OFF_UNREGISTER_RESOURCE)
        {
            let f: FnUnregisterResource = unsafe { std::mem::transmute_copy(&ptr) };
            unsafe {
                let _ = f(self.session, reg_ptr);
            }
        }
    }

    fn map_resource(&mut self, reg_ptr: usize) -> std::result::Result<usize, NvencErr> {
        let map_fn = load_fn!(
            self.lib,
            NvEncodeApiFunctionList::OFF_MAP_INPUT_RESOURCE,
            FnMapInputResource,
            "nvEncMapInputResource"
        );
        let mut param = NvEncMapInputResource::new(reg_ptr);
        let st = unsafe { map_fn(self.session, &mut param) };
        if st != NV_ENC_SUCCESS || param.mapped_ptr() == 0 {
            return Err(map_status("nvEncMapInputResource", st));
        }
        Ok(param.mapped_ptr())
    }

    fn unmap_resource(&mut self, mapped_ptr: usize) {
        if mapped_ptr == 0 {
            return;
        }
        if let Some(ptr) = self
            .lib
            .fns
            .fn_ptr(NvEncodeApiFunctionList::OFF_UNMAP_INPUT_RESOURCE)
        {
            let f: FnUnmapInputResource = unsafe { std::mem::transmute_copy(&ptr) };
            unsafe {
                let _ = f(self.session, mapped_ptr);
            }
        }
    }

    fn encode_picture(
        &mut self,
        slot: usize,
        mapped_ptr: usize,
        width: u32,
        height: u32,
        frame_idx: u32,
        timestamp_us: u64,
        force_idr: bool,
    ) -> std::result::Result<(), NvencErr> {
        let enc_fn = load_fn!(
            self.lib,
            NvEncodeApiFunctionList::OFF_ENCODE_PICTURE,
            FnEncodePicture,
            "nvEncEncodePicture"
        );
        let event_ptr = if self.async_mode {
            // 提交前复位槽位完成事件，杜绝任何遗留 signaled 引发假唤醒。
            unsafe {
                let _ = ResetEvent(self.slots[slot].event);
            }
            self.slots[slot].event.0
        } else {
            std::ptr::null_mut()
        };
        let mut pic = NvEncPicParams::frame(
            width,
            height,
            frame_idx,
            timestamp_us,
            mapped_ptr,
            self.slots[slot].bitstream,
            event_ptr,
            force_idr,
        );
        let st = unsafe { enc_fn(self.session, &mut pic) };
        if st != NV_ENC_SUCCESS {
            return Err(map_status("nvEncEncodePicture", st));
        }
        Ok(())
    }

    fn wait_slot(&mut self, slot: usize, timeout: Duration) -> std::result::Result<bool, NvencErr> {
        if !self.async_mode {
            return Ok(true);
        }
        let ms = timeout_to_wait_ms(timeout);
        let wait = unsafe { WaitForSingleObject(self.slots[slot].event, ms) };
        if wait == WAIT_OBJECT_0 {
            Ok(true)
        } else if wait == WAIT_TIMEOUT {
            Ok(false)
        } else {
            Err(NvencErr::Fatal(format!(
                "WaitForSingleObject 异常返回（{wait:?}）"
            )))
        }
    }

    fn reset_slot_event(&mut self, slot: usize) {
        if self.async_mode && !self.slots[slot].event.is_invalid() {
            unsafe {
                let _ = ResetEvent(self.slots[slot].event);
            }
        }
    }

    fn lock_and_copy_bitstream(
        &mut self,
        slot: usize,
    ) -> std::result::Result<(Vec<u8>, u32), NvencErr> {
        let lock_fn = load_fn!(
            self.lib,
            NvEncodeApiFunctionList::OFF_LOCK_BITSTREAM,
            FnLockBitstream,
            "nvEncLockBitstream"
        );
        let unlock_fn = load_fn!(
            self.lib,
            NvEncodeApiFunctionList::OFF_UNLOCK_BITSTREAM,
            FnUnlockBitstream,
            "nvEncUnlockBitstream"
        );
        let bs = self.slots[slot].bitstream;
        let mut lock = NvEncLockBitstream::new(bs, false);
        let st = unsafe { lock_fn(self.session, &mut lock) };
        if st != NV_ENC_SUCCESS {
            return Err(map_status("nvEncLockBitstream", st));
        }
        let len = lock.size_bytes();
        let ptr = lock.data_ptr();
        let pic_type = lock.picture_type();
        let data = if len > 0 && !ptr.is_null() {
            unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()
        } else {
            Vec::new()
        };
        unsafe {
            let _ = unlock_fn(self.session, bs);
        }
        Ok((data, pic_type))
    }

    fn reconfigure(
        &mut self,
        bitrate_bps: u32,
        vbv_bits: u32,
        manual: bool,
    ) -> std::result::Result<(), NvencErr> {
        self.reconfigure_inner(bitrate_bps, vbv_bits, manual, false, false, false)
    }

    fn reconfigure_sparse(
        &mut self,
        bitrate_bps: u32,
        vbv_bits: u32,
        manual: bool,
        reset_encoder: bool,
        force_idr: bool,
    ) -> std::result::Result<(), NvencErr> {
        self.reconfigure_inner(
            bitrate_bps,
            vbv_bits,
            manual,
            reset_encoder,
            force_idr,
            true,
        )
    }

    fn flush_eos(&mut self) {
        if let Some(ptr) = self
            .lib
            .fns
            .fn_ptr(NvEncodeApiFunctionList::OFF_ENCODE_PICTURE)
        {
            let enc_fn: FnEncodePicture = unsafe { std::mem::transmute_copy(&ptr) };
            let evt = if self.async_mode && self.eos_event_registered {
                unsafe {
                    let _ = ResetEvent(self.eos_event);
                }
                self.eos_event.0
            } else {
                std::ptr::null_mut()
            };
            let mut eos = NvEncPicParams::eos(evt);
            let st = unsafe { enc_fn(self.session, &mut eos) };
            if st == NV_ENC_SUCCESS && self.async_mode && self.eos_event_registered {
                unsafe {
                    let _ = WaitForSingleObject(self.eos_event, 20);
                }
            }
        }
    }
}

/// 面向调用方的 NVIDIA NVENC 编码器（已接入 `GuardedEncoder` 跨端卫兵前/后均可直接使用）。
pub struct NvencEncoder(NvencEngine<WinNvencOps>);

impl NvencEncoder {
    /// 按 `EncoderConfig` 创建 NVENC 原生编码器，保留详细 `NvencErr` 供路由层区分限流/不支持。
    pub fn try_new(cfg: EncoderConfig) -> std::result::Result<Self, NvencErr> {
        cfg.validate().map_err(|e| NvencErr::Fatal(e.to_string()))?;
        let ops = WinNvencOps::create(cfg)?;
        Ok(Self(NvencEngine::new(ops, cfg)))
    }

    /// 在指定的 NVIDIA D3D11 设备上创建 NVENC 原生编码器（供显式副卡基准诊断与路由层使用）。
    pub fn try_new_with_device(
        shared: Arc<SharedDevice>,
        cfg: EncoderConfig,
    ) -> std::result::Result<Self, NvencErr> {
        cfg.validate().map_err(|e| NvencErr::Fatal(e.to_string()))?;
        let ops = WinNvencOps::create_with_device(shared, cfg)?;
        Ok(Self(NvencEngine::new(ops, cfg)))
    }

    /// 实现标准构造入口。
    pub fn new(cfg: EncoderConfig) -> Result<Self> {
        Self::try_new(cfg).map_err(NvencErr::into_rc_error)
    }
}

impl Encoder for NvencEncoder {
    fn encode(
        &mut self,
        frame: &rc_capture::CapturedFrame,
        force_idr: bool,
        deadline_ts: rc_types::Timestamp,
    ) -> Result<rc_encode::EncodedFrame> {
        self.0.encode(frame, force_idr, deadline_ts)
    }
    fn capabilities(&self) -> rc_encode::EncoderCaps {
        self.0.capabilities()
    }
    fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        self.0.set_bitrate(bps)
    }
    fn set_bitrate_manual(&mut self, bps: u32) -> Result<()> {
        self.0.set_bitrate_manual(bps)
    }
    fn request_idr(&mut self) {
        self.0.request_idr();
    }
    fn flush(&mut self) -> Result<Vec<rc_encode::EncodedFrame>> {
        self.0.flush()
    }
    fn supports_pipelined_encode(&self) -> bool {
        self.0.supports_pipelined_encode()
    }
    fn max_in_flight(&self) -> Option<usize> {
        self.0.max_in_flight()
    }
    fn submit_encode(
        &mut self,
        token: u64,
        frame: &rc_capture::CapturedFrame,
        force_idr: bool,
        deadline_ts: rc_types::Timestamp,
    ) -> Result<()> {
        self.0.submit_encode(token, frame, force_idr, deadline_ts)
    }
    fn recv_encoded(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<(u64, Result<rc_encode::EncodedFrame>)>> {
        self.0.recv_encoded(timeout)
    }
    fn in_flight_count(&self) -> usize {
        self.0.in_flight_count()
    }
    fn wants_idle_drain_for_pending_update(&self) -> bool {
        self.0.wants_idle_drain_for_pending_update()
    }
}
