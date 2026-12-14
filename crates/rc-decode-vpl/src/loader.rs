//! oneVPL 运行时动态加载与 D3D11 会话创建（仅 Windows）。
//!
//! 只从 System32 加载（`LOAD_LIBRARY_SEARCH_SYSTEM32`，防 DLL 搜索劫持）；候选 DLL 仅在
//! 符号绑定不全时立即 `FreeLibrary`，一旦加载成功进入 `OnceLock` 函数表便在进程内常驻不卸载
//! （之后只读共享、读取无锁）。
//! 解码需要 oneVPL 2.x dispatcher（`MFXLoad` 系列 + `MFXEnumImplementations`），
//! 缺少任一必需符号的库视为不可用并换下一个候选。

#![allow(unsafe_code)]

use std::ffi::{c_void, CStr};
use std::marker::PhantomData;
use std::sync::OnceLock;

use rc_encode::Codec;
use windows::core::{PCSTR, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

use crate::abi_dec::*;
use crate::error::{check, status_name, VplDecError};
use crate::probe::{
    caps_from_impl_desc, classify_adapter_match, codec_to_mfx, impl_is_hw_d3d11, luid_from_bytes,
    select_impl_index, AdapterMatch,
};

/// 候选 DLL 列表（名称沿用编码侧顺序）。
///
/// 注意：`bind_symbols` 强制要求 oneVPL 2.x dispatcher 与内部分配导出符号（`MFXLoad` /
/// `MFXCreateConfig` / `MFXSetConfigFilterProperty` / `MFXEnumImplementations` /
/// `MFXCreateSession` / `MFXMemory_GetSurfaceForDecode` 等）；只有导出完整 2.x 符号的库
/// （如 `libvpl.dll` 或自带 2.x dispatcher 导出的运行时）才会绑定成功，
/// 其余仅含旧版 Media SDK 导出的库会在 `bind_symbols` 返回 `None` 后立刻 `FreeLibrary` 并跳过。
/// 由此 `is_available()`、`probe_vpl()` 与 `VplDecoder::new_on()` 共用同一套 2.x 门禁，
/// 杜绝“probe 报支持但构造报缺失内部分配符号”的不一致。
const CANDIDATES: &[&str] = &[
    "libvpl.dll",
    "libmfx-gen.dll",
    "libmfx64-gen.dll",
    "libmfxhw64.dll",
];

/// 枚举实现数量上限（防御异常 runtime 无限返回成功）。
const MAX_IMPLS: u32 = 32;

/// 已加载 oneVPL 运行时的只读函数表。
pub struct VplDecLib {
    _hmodule: HMODULE,
    pub(crate) load: FnMfxLoad,
    pub(crate) unload: FnMfxUnload,
    pub(crate) create_config: FnMfxCreateConfig,
    pub(crate) set_config_filter_property: FnMfxSetConfigFilterProperty,
    pub(crate) create_session: FnMfxCreateSession,
    pub(crate) enum_implementations: FnMfxEnumImplementations,
    pub(crate) release_impl_description: FnMfxDispReleaseImplDescription,
    pub(crate) close: FnMfxClose,
    /// `MFXVideoCORE_SetHandle`。
    pub core_set_handle: FnMfxVideoCoreSetHandle,
    /// `MFXVideoCORE_SyncOperation`。
    pub core_sync_operation: FnMfxVideoCoreSyncOperation,
    /// `MFXVideoDECODE_Query`。
    pub decode_query: FnMfxVideoDecodeQuery,
    /// `MFXVideoDECODE_DecodeHeader`。
    pub decode_header: FnMfxVideoDecodeDecodeHeader,
    /// `MFXVideoDECODE_QueryIOSurf`。
    pub decode_query_io_surf: FnMfxVideoDecodeQueryIOSurf,
    /// `MFXVideoDECODE_Init`。
    pub decode_init: FnMfxVideoDecodeInit,
    /// `MFXVideoDECODE_Reset`。
    pub decode_reset: FnMfxVideoDecodeReset,
    /// `MFXVideoDECODE_Close`。
    pub decode_close: FnMfxVideoDecodeClose,
    /// `MFXVideoDECODE_GetVideoParam`。
    pub decode_get_video_param: FnMfxVideoDecodeGetVideoParam,
    /// `MFXVideoDECODE_DecodeFrameAsync`。
    pub decode_frame_async: FnMfxVideoDecodeDecodeFrameAsync,
    /// `MFXMemory_GetSurfaceForDecode`（oneVPL 2.x 内部分配门禁必需符号；旧 Media SDK 运行时无此符号，
    /// 纳入必需绑定项以保证 `is_available` / `probe_vpl` / `VplDecoder::new_on` 门禁一致）。
    pub memory_get_surface_for_decode: FnMfxMemoryGetSurfaceForDecode,
}

// SAFETY: DLL 在进程内常驻不卸载，`HMODULE` 仅作保活句柄；其余字段是只读函数指针。
unsafe impl Send for VplDecLib {}
// SAFETY: 同上，加载后全部只读。
unsafe impl Sync for VplDecLib {}

static LIB: OnceLock<Result<VplDecLib, String>> = OnceLock::new();

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// # Safety
/// `T` 必须是与导出符号 ABI 一致的函数指针类型（与 `*const c_void` 同尺寸）。
unsafe fn load_sym<T: Copy>(hmod: HMODULE, name: &'static CStr) -> Option<T> {
    debug_assert_eq!(
        std::mem::size_of::<T>(),
        std::mem::size_of::<*const c_void>()
    );
    // SAFETY: `hmod` 为有效模块句柄；`name` 为 NUL 结尾静态字符串。
    let p = unsafe { GetProcAddress(hmod, PCSTR(name.as_ptr().cast())) }?;
    // SAFETY: 调用方保证 `T` 为同尺寸函数指针类型。
    Some(unsafe { std::mem::transmute_copy(&p) })
}

impl VplDecLib {
    fn load_one(dll_name: &str) -> Option<Self> {
        let w = wide_z(dll_name);
        // SAFETY: `w` 以 NUL 结尾并在调用期间存活；仅搜索 System32。
        let hmod =
            unsafe { LoadLibraryExW(PCWSTR(w.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .ok()
                .filter(|h| !h.is_invalid())?;
        // SAFETY: `hmod` 刚成功加载；符号类型与头文件原型一致。
        match unsafe { Self::bind_symbols(hmod) } {
            Some(lib) => Some(lib),
            None => {
                // SAFETY: 符号不全，本库未被任何函数表引用，可安全卸载。
                unsafe {
                    let _ = FreeLibrary(hmod);
                }
                None
            }
        }
    }

    /// # Safety
    /// `h` 必须是有效且在返回值存活期间不被卸载的模块句柄。
    unsafe fn bind_symbols(h: HMODULE) -> Option<Self> {
        // SAFETY: 各 `load_sym::<T>` 的 `T` 均与对应头文件函数原型一致（见 `abi_dec` / 编码侧 `abi`）。
        unsafe {
            Some(Self {
                _hmodule: h,
                load: load_sym(h, c"MFXLoad")?,
                unload: load_sym(h, c"MFXUnload")?,
                create_config: load_sym(h, c"MFXCreateConfig")?,
                set_config_filter_property: load_sym(h, c"MFXSetConfigFilterProperty")?,
                create_session: load_sym(h, c"MFXCreateSession")?,
                enum_implementations: load_sym(h, c"MFXEnumImplementations")?,
                release_impl_description: load_sym(h, c"MFXDispReleaseImplDescription")?,
                close: load_sym(h, c"MFXClose")?,
                core_set_handle: load_sym(h, c"MFXVideoCORE_SetHandle")?,
                core_sync_operation: load_sym(h, c"MFXVideoCORE_SyncOperation")?,
                decode_query: load_sym(h, c"MFXVideoDECODE_Query")?,
                decode_header: load_sym(h, c"MFXVideoDECODE_DecodeHeader")?,
                decode_query_io_surf: load_sym(h, c"MFXVideoDECODE_QueryIOSurf")?,
                decode_init: load_sym(h, c"MFXVideoDECODE_Init")?,
                decode_reset: load_sym(h, c"MFXVideoDECODE_Reset")?,
                decode_close: load_sym(h, c"MFXVideoDECODE_Close")?,
                decode_get_video_param: load_sym(h, c"MFXVideoDECODE_GetVideoParam")?,
                decode_frame_async: load_sym(h, c"MFXVideoDECODE_DecodeFrameAsync")?,
                memory_get_surface_for_decode: load_sym(h, c"MFXMemory_GetSurfaceForDecode")?,
            })
        }
    }
}

fn load_all() -> Result<VplDecLib, String> {
    for name in CANDIDATES {
        if let Some(lib) = VplDecLib::load_one(name) {
            tracing::debug!(dll = name, "已从 System32 加载 oneVPL 解码运行时");
            return Ok(lib);
        }
    }
    Err("System32 中未找到带 oneVPL 2.x dispatcher + 解码符号的运行时（libvpl.dll 等）".into())
}

/// 取得（首次调用时加载）全局函数表。失败结果同样被缓存。
pub fn lib() -> Result<&'static VplDecLib, VplDecError> {
    LIB.get_or_init(load_all)
        .as_ref()
        .map_err(|m| VplDecError::Load(m.clone()))
}

/// `loader` + `session` 的 RAII 守卫：先 `MFXClose` 会话，再 `MFXUnload` loader。
pub struct VplSession {
    lib: &'static VplDecLib,
    loader: mfxLoader,
    session: mfxSession,
    impl_index: u32,
}

// SAFETY: 会话/loader 是不透明句柄，仅由本守卫独占；oneVPL 允许会话在不同线程间转移（不并发使用）。
unsafe impl Send for VplSession {}

impl VplSession {
    /// 原始 `mfxSession`（生命周期受本守卫约束）。
    pub fn session(&self) -> mfxSession {
        self.session
    }
    /// 所选实现在 loader 内的下标（`MFXEnumImplementations` 的 `i`）。
    pub fn impl_index(&self) -> u32 {
        self.impl_index
    }
    /// 函数表。
    pub fn lib(&self) -> &'static VplDecLib {
        self.lib
    }
}

impl Drop for VplSession {
    fn drop(&mut self) {
        // SAFETY: `session` / `loader` 由本守卫独占创建，且只在此处各释放一次；会话先于 loader。
        unsafe {
            if !self.session.is_null() {
                let _ = (self.lib.close)(self.session);
            }
            if !self.loader.is_null() {
                (self.lib.unload)(self.loader);
            }
        }
    }
}

/// 仅 `MFXLoad` 成功、尚未创建会话时的 loader 守卫（所有 `?` 路径自动 `MFXUnload`）。
struct LoaderGuard {
    lib: &'static VplDecLib,
    loader: mfxLoader,
}

impl Drop for LoaderGuard {
    fn drop(&mut self) {
        if !self.loader.is_null() {
            // SAFETY: `loader` 由 `MFXLoad` 返回且仅在此释放一次。
            unsafe { (self.lib.unload)(self.loader) };
        }
    }
}

/// 一份 `MFXEnumImplementations` 返回的描述句柄，Drop 时 `MFXDispReleaseImplDescription`。
///
/// 生命周期 `'a` 绑定到提供 `mfxLoader` 的 [`VplSession`] 或内部 `LoaderGuard`，
/// 在编译期保证本守卫绝不会活过所属 loader（杜绝释放已卸载 loader 上的描述句柄造成的 UAF）。
pub struct ImplDescGuard<'a> {
    lib: &'static VplDecLib,
    loader: mfxLoader,
    hdl: mfxHDL,
    _owner: PhantomData<&'a ()>,
}

impl<'a> ImplDescGuard<'a> {
    /// 取 `sess` 所选实现的 `format` 描述（`MFX_IMPLCAPS_*`）。
    pub fn acquire(sess: &'a VplSession, format: u32) -> Result<Self, VplDecError> {
        Self::acquire_raw(sess.lib, sess.loader, sess.impl_index, format)
    }

    /// 枚举阶段使用：借用 `guard` 的 loader（`'a` 绑定到 `guard` 生命周期）。
    fn acquire_from_loader(
        guard: &'a LoaderGuard,
        index: u32,
        format: u32,
    ) -> Result<Self, VplDecError> {
        Self::acquire_raw(guard.lib, guard.loader, index, format)
    }

    fn acquire_raw(
        lib: &'static VplDecLib,
        loader: mfxLoader,
        index: u32,
        format: u32,
    ) -> Result<Self, VplDecError> {
        let mut hdl: mfxHDL = std::ptr::null_mut();
        // SAFETY: `loader` 在 `'a` 内有效；`hdl` 为有效输出槽。
        let st = unsafe { (lib.enum_implementations)(loader, index, format, &mut hdl) };
        check("MFXEnumImplementations", st)?;
        if hdl.is_null() {
            return Err(VplDecError::Vpl {
                call: "MFXEnumImplementations",
                status: MFX_ERR_NULL_PTR,
            });
        }
        Ok(Self {
            lib,
            loader,
            hdl,
            _owner: PhantomData,
        })
    }

    /// 描述结构指针（类型取决于 `format`；有效期至守卫释放）。
    pub fn as_ptr(&self) -> *const c_void {
        self.hdl
    }
}

impl Drop for ImplDescGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: `hdl` 来自 `MFXEnumImplementations`，仅在此释放一次；
        // 生命周期 `'a` 保证 `self.loader` 在此处仍存活。
        unsafe {
            let _ = (self.lib.release_impl_description)(self.loader, self.hdl);
        }
    }
}

/// 在 loader 上设置一个过滤属性；任何非 `MFX_ERR_NONE`（含警告）一律报错，杜绝过滤失效后静默回落。
fn set_filter_u32(
    lib: &'static VplDecLib,
    loader: mfxLoader,
    name: &'static CStr,
    value: u32,
) -> Result<(), VplDecError> {
    // SAFETY: `loader` 有效。
    let cfg = unsafe { (lib.create_config)(loader) };
    if cfg.is_null() {
        return Err(VplDecError::Unsupported(format!(
            "MFXCreateConfig 返回空（过滤 {}）",
            name.to_string_lossy()
        )));
    }
    // SAFETY: `cfg` 有效；`name` 为 NUL 结尾静态串；`mfxVariant` 按值传递。
    let st = unsafe {
        (lib.set_config_filter_property)(cfg, name.as_ptr().cast(), mfxVariant::from_u32(value))
    };
    if st != MFX_ERR_NONE {
        return Err(VplDecError::Unsupported(format!(
            "无法设置过滤 {}：{} ({st})",
            name.to_string_lossy(),
            status_name(st),
        )));
    }
    Ok(())
}

/// 在 `adapter_luid` 所指适配器上创建 oneVPL **硬件 D3D11** 会话（取首个匹配实现）。
///
/// 如需在同 LUID 多实现场景下按目标编码择优，请用 [`open_d3d11_session_for_codec`]。
pub fn open_d3d11_session(adapter_luid: u64) -> Result<VplSession, VplDecError> {
    open_d3d11_session_impl(adapter_luid, 0, None)
}

/// 在 `adapter_luid` 所指适配器上创建 oneVPL **硬件 D3D11** 会话，并优先选择
/// `mfxDecoderDescription` 覆盖 `codec` 的实现；若同一 LUID 下所有 HW D3D11 实现均未覆盖该编码，
/// 则回退取首个 LUID 匹配的 HW D3D11 实现（由上层能力检查决定是否拒绝）。
///
/// 1. `MFXSetConfigFilterProperty` 过滤 `Impl=HARDWARE`、`AccelerationMode=VIA_D3D11`，任何非 `MFX_ERR_NONE` → `Unsupported`；
/// 2. 逐个 `MFXEnumImplementations`：
///    - 先查 `MFX_IMPLCAPS_IMPLDESCSTRUCTURE`：仅此调用返回 `MFX_ERR_NOT_FOUND` 表示下标越界并终止枚举；
///      校验 `Version.Major >= 1`、`Impl == HARDWARE` 且 `AccelerationMode == VIA_D3D11`；
///    - 再查 `MFX_IMPLCAPS_DEVICE_ID_EXTENDED`：按 [`classify_adapter_match`] 分级，优先精确 LUID 匹配；
///      当旧版 `libvpl.dll` 未填充 `LUIDValid` 或不支持扩展设备 ID 且调用方提供了非零 `adapter_device_id` 时，
///      仅允许严格匹配 Intel `VendorID` 与 `DeviceID` 的硬件候选进入回退池再按 `select_impl_index` 择优；
///      若驱动明确返回了另一张卡的有效 LUID 则直接拒绝。
/// 3. 按 `select_impl_index` 择优后调用 `MFXCreateSession`。无匹配 → `Unsupported`，**不回落到软件实现、不回落到 `MFXInitEx`**。
pub fn open_d3d11_session_for_codec(
    adapter_luid: u64,
    codec: Codec,
) -> Result<VplSession, VplDecError> {
    open_d3d11_session_impl(adapter_luid, 0, Some(codec_to_mfx(codec)))
}

/// 同 [`open_d3d11_session_for_codec`]，额外传入 PCI `adapter_device_id` 以收紧无 `LUIDValid` 驱动上的回退校验。
pub fn open_d3d11_session_for_adapter(
    adapter_luid: u64,
    adapter_device_id: u32,
    codec: Option<Codec>,
) -> Result<VplSession, VplDecError> {
    open_d3d11_session_impl(adapter_luid, adapter_device_id, codec.map(codec_to_mfx))
}

fn open_d3d11_session_impl(
    adapter_luid: u64,
    adapter_device_id: u32,
    preferred_codec_id: Option<u32>,
) -> Result<VplSession, VplDecError> {
    if adapter_luid == 0 {
        return Err(VplDecError::Unsupported(
            "适配器 LUID 为 0，无法定位 oneVPL 设备".into(),
        ));
    }
    let lib = lib()?;
    // SAFETY: 无参数。
    let loader = unsafe { (lib.load)() };
    if loader.is_null() {
        return Err(VplDecError::Unsupported("MFXLoad 返回空".into()));
    }
    let mut guard = LoaderGuard { lib, loader };

    set_filter_u32(
        lib,
        loader,
        c"mfxImplDescription.Impl",
        MFX_IMPL_TYPE_HARDWARE,
    )?;
    set_filter_u32(
        lib,
        loader,
        c"mfxImplDescription.AccelerationMode",
        MFX_ACCEL_MODE_VIA_D3D11,
    )?;

    let mut exact_candidates: Vec<(u32, bool)> = Vec::new();
    let mut fallback_candidates: Vec<(u32, bool)> = Vec::new();
    for i in 0..MAX_IMPLS {
        // 先枚举 IMPLDESCSTRUCTURE：仅此处的 MFX_ERR_NOT_FOUND 表示下标超界。
        let desc =
            match ImplDescGuard::acquire_from_loader(&guard, i, MFX_IMPLCAPS_IMPLDESCSTRUCTURE) {
                Ok(g) => g,
                Err(VplDecError::Vpl {
                    status: MFX_ERR_NOT_FOUND,
                    ..
                }) => break,
                Err(e) => {
                    tracing::debug!(index = i, "枚举 oneVPL 实现描述失败：{e}");
                    continue;
                }
            };
        // SAFETY: `desc` 是 `IMPLDESCSTRUCTURE` 返回的 `mfxImplDescription`，在守卫存活期内有效。
        let head = unsafe { &*(desc.as_ptr() as *const mfxImplDescriptionHead) };
        if !impl_is_hw_d3d11(head) {
            tracing::debug!(index = i, "跳过非硬件+D3D11 或版本不合规的 oneVPL 实现");
            continue;
        }
        let head_vendor_id = head.VendorID;
        let head_device_id = head.Dev.DeviceID;
        let covers_codec = match preferred_codec_id {
            // SAFETY: `desc` 存活期内 `head` 及其内部指针均有效。
            Some(cid) => unsafe { caps_from_impl_desc(head, cid) }.supported,
            None => true,
        };
        drop(desc);

        // 再查 DEVICE_ID_EXTENDED：按精确 LUID / Intel 回退 / 拒绝三级判定。
        let ext_guard =
            ImplDescGuard::acquire_from_loader(&guard, i, MFX_IMPLCAPS_DEVICE_ID_EXTENDED);
        let match_tier = match &ext_guard {
            Ok(ext) => {
                // SAFETY: `ext` 是 `DEVICE_ID_EXTENDED` 返回的 `mfxExtendedDeviceId`，守卫存活期内有效。
                let dev = unsafe { &*(ext.as_ptr() as *const mfxExtendedDeviceId) };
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
                    covers_codec,
                    ?tier,
                    "oneVPL 解码实现适配器核对"
                );
                tier
            }
            Err(e) => {
                let tier = classify_adapter_match(
                    head_vendor_id,
                    &head_device_id,
                    None,
                    adapter_luid,
                    adapter_device_id,
                );
                tracing::debug!(
                    index = i,
                    head_vendor = format_args!("0x{head_vendor_id:04x}"),
                    covers_codec,
                    ?tier,
                    "枚举 oneVPL 扩展设备 ID 失败（{e}），按 Vendor/DeviceID 判定"
                );
                tier
            }
        };
        drop(ext_guard);

        match match_tier {
            AdapterMatch::ExactLuid => {
                exact_candidates.push((i, covers_codec));
                if covers_codec {
                    break;
                }
            }
            AdapterMatch::IntelFallback => {
                fallback_candidates.push((i, covers_codec));
            }
            AdapterMatch::Reject => {}
        }
    }

    let chosen =
        select_impl_index(&exact_candidates).or_else(|| select_impl_index(&fallback_candidates));
    let Some(chosen) = chosen else {
        return Err(VplDecError::Unsupported(format!(
            "未找到 LUID 0x{adapter_luid:016x} 上的 oneVPL 硬件 D3D11 实现"
        )));
    };
    if exact_candidates.is_empty() {
        tracing::info!(
            impl_index = chosen,
            target_luid = format_args!("0x{adapter_luid:016x}"),
            target_device = format_args!("0x{adapter_device_id:04x}"),
            "oneVPL 运行时未提供有效 LUID，回退选用 Intel 硬件 D3D11 实现（后续由 SetHandle 强绑目标设备）"
        );
    }

    let mut session: mfxSession = std::ptr::null_mut();
    // SAFETY: `loader` 有效；`session` 为有效输出槽；`chosen` 为刚核对过的实现下标。
    let st = unsafe { (lib.create_session)(loader, chosen, &mut session) };
    check("MFXCreateSession", st)?;
    if session.is_null() {
        return Err(VplDecError::Vpl {
            call: "MFXCreateSession",
            status: MFX_ERR_NULL_PTR,
        });
    }
    // 所有权转移给 `VplSession`（其 Drop 释放会话+loader），阻止 `guard` 重复卸载。
    guard.loader = std::ptr::null_mut();
    Ok(VplSession {
        lib,
        loader,
        session,
        impl_index: chosen,
    })
}

/// 本机能否加载可用的 oneVPL 解码运行时（不创建会话）。
pub fn runtime_loaded() -> Result<(), VplDecError> {
    lib().map(|_| ())
}
