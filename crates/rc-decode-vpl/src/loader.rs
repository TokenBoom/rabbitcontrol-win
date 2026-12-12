//! oneVPL 运行时动态加载与 D3D11 会话创建（仅 Windows）。
//!
//! 只从 System32 加载（`LOAD_LIBRARY_SEARCH_SYSTEM32`，防 DLL 搜索劫持）；库在进程内常驻
//! （永不 `FreeLibrary`），函数表加载一次后只读共享（`OnceLock`，读取无锁）。
//! 候选 DLL 与编码侧一致；解码需要 oneVPL 2.x dispatcher（`MFXLoad` 系列 + `MFXEnumImplementations`），
//! 缺少任一必需符号的库视为不可用并换下一个候选。

#![allow(unsafe_code)]

use std::ffi::{c_void, CStr};
use std::sync::OnceLock;

use windows::core::{PCSTR, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

use crate::abi_dec::*;
use crate::error::{check, VplDecError};
use crate::probe::{device_matches_luid, impl_is_hw_d3d11};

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
    /// `MFXMemory_GetSurfaceForDecode`（oneVPL 2.x 内部分配工作表面；旧 Media SDK 运行时无此符号，
    /// 故可选——D3b 缺失时应判该运行时不适用于内部分配路径）。
    pub memory_get_surface_for_decode: Option<FnMfxMemoryGetSurfaceForDecode>,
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
                core_sync_operation: load_sym(h, c"MFXVideoCORE_SyncOperation")?,
                decode_query: load_sym(h, c"MFXVideoDECODE_Query")?,
                decode_header: load_sym(h, c"MFXVideoDECODE_DecodeHeader")?,
                decode_query_io_surf: load_sym(h, c"MFXVideoDECODE_QueryIOSurf")?,
                decode_init: load_sym(h, c"MFXVideoDECODE_Init")?,
                decode_reset: load_sym(h, c"MFXVideoDECODE_Reset")?,
                decode_close: load_sym(h, c"MFXVideoDECODE_Close")?,
                decode_get_video_param: load_sym(h, c"MFXVideoDECODE_GetVideoParam")?,
                decode_frame_async: load_sym(h, c"MFXVideoDECODE_DecodeFrameAsync")?,
                memory_get_surface_for_decode: load_sym(h, c"MFXMemory_GetSurfaceForDecode"),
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
pub struct ImplDescGuard {
    lib: &'static VplDecLib,
    loader: mfxLoader,
    hdl: mfxHDL,
}

impl ImplDescGuard {
    /// 取 `sess` 所选实现的 `format` 描述（`MFX_IMPLCAPS_*`）。
    pub fn acquire(sess: &VplSession, format: u32) -> Result<Self, VplDecError> {
        Self::acquire_raw(sess.lib, sess.loader, sess.impl_index, format)
    }

    fn acquire_raw(
        lib: &'static VplDecLib,
        loader: mfxLoader,
        index: u32,
        format: u32,
    ) -> Result<Self, VplDecError> {
        let mut hdl: mfxHDL = std::ptr::null_mut();
        // SAFETY: `loader` 有效；`hdl` 为有效输出槽。
        let st = unsafe { (lib.enum_implementations)(loader, index, format, &mut hdl) };
        check("MFXEnumImplementations", st)?;
        if hdl.is_null() {
            return Err(VplDecError::Vpl {
                call: "MFXEnumImplementations",
                status: MFX_ERR_NULL_PTR,
            });
        }
        Ok(Self { lib, loader, hdl })
    }

    /// 描述结构指针（类型取决于 `format`；有效期至守卫释放）。
    pub fn as_ptr(&self) -> *const c_void {
        self.hdl
    }
}

impl Drop for ImplDescGuard {
    fn drop(&mut self) {
        // SAFETY: `hdl` 来自 `MFXEnumImplementations`，仅在此释放一次，loader 仍存活（守卫晚于 loader 释放）。
        unsafe {
            let _ = (self.lib.release_impl_description)(self.loader, self.hdl);
        }
    }
}

/// 在 loader 上设置一个过滤属性；**非 `MFX_ERR_NONE` 一律报错**（杜绝过滤失效后静默回落）。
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
    check("MFXSetConfigFilterProperty", st).map_err(|e| {
        VplDecError::Unsupported(format!("无法设置过滤 {}：{e}", name.to_string_lossy()))
    })?;
    Ok(())
}

/// 在 `adapter_luid` 所指适配器上创建 oneVPL **硬件 D3D11** 会话。
///
/// 1. `MFXSetConfigFilterProperty` 过滤 `Impl=HARDWARE`、`AccelerationMode=VIA_D3D11`，任何一步返回码非成功 → `Unsupported`；
/// 2. 逐个 `MFXEnumImplementations`：用 `MFX_IMPLCAPS_DEVICE_ID_EXTENDED` 核对 `LUIDValid` 与 `DeviceLUID`，
///    再用 `MFX_IMPLCAPS_IMPLDESCSTRUCTURE` 核对所选实现 `Impl == HARDWARE` 且 `AccelerationMode == VIA_D3D11`；
/// 3. 只对通过核对的下标 `MFXCreateSession`。无匹配 → `Unsupported`，**不回落到软件实现、不回落到 `MFXInitEx`**
///    （`MFXInitEx` 无法按 LUID 选卡）。
///
/// 不使用 `DeviceLUID` 过滤属性，而是枚举后自行核对：权威头文件未规定该过滤属性名，核对结果才可信。
pub fn open_d3d11_session(adapter_luid: u64) -> Result<VplSession, VplDecError> {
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

    for i in 0..MAX_IMPLS {
        // 设备 LUID。
        let ext = match ImplDescGuard::acquire_raw(lib, loader, i, MFX_IMPLCAPS_DEVICE_ID_EXTENDED)
        {
            Ok(g) => g,
            Err(VplDecError::Vpl {
                status: MFX_ERR_NOT_FOUND,
                ..
            }) => break,
            Err(e) => {
                tracing::debug!(index = i, "枚举 oneVPL 实现的设备 ID 失败：{e}");
                continue;
            }
        };
        // SAFETY: `ext` 是 `MFX_IMPLCAPS_DEVICE_ID_EXTENDED` 返回的 `mfxExtendedDeviceId`，守卫存活期内有效。
        let dev = unsafe { &*(ext.as_ptr() as *const mfxExtendedDeviceId) };
        if !device_matches_luid(dev, adapter_luid) {
            continue;
        }
        drop(ext);

        let desc = ImplDescGuard::acquire_raw(lib, loader, i, MFX_IMPLCAPS_IMPLDESCSTRUCTURE)?;
        // SAFETY: 同上，`IMPLDESCSTRUCTURE` 返回 `mfxImplDescription`，前缀布局见 `abi_dec`。
        let head = unsafe { &*(desc.as_ptr() as *const mfxImplDescriptionHead) };
        if !impl_is_hw_d3d11(head) {
            tracing::debug!(index = i, "LUID 匹配但实现非 硬件+D3D11，跳过");
            continue;
        }
        drop(desc);

        let mut session: mfxSession = std::ptr::null_mut();
        // SAFETY: `loader` 有效；`session` 为有效输出槽；`i` 为刚核对过的实现下标。
        let st = unsafe { (lib.create_session)(loader, i, &mut session) };
        check("MFXCreateSession", st)?;
        if session.is_null() {
            return Err(VplDecError::Vpl {
                call: "MFXCreateSession",
                status: MFX_ERR_NULL_PTR,
            });
        }
        // 所有权转移给 `VplSession`（其 Drop 释放会话+loader），阻止 `guard` 重复卸载。
        guard.loader = std::ptr::null_mut();
        return Ok(VplSession {
            lib,
            loader,
            session,
            impl_index: i,
        });
    }

    Err(VplDecError::Unsupported(format!(
        "未找到 LUID 0x{adapter_luid:016x} 上的 oneVPL 硬件 D3D11 实现"
    )))
}

/// 本机能否加载可用的 oneVPL 解码运行时（不创建会话）。
pub fn runtime_loaded() -> Result<(), VplDecError> {
    lib().map(|_| ())
}
