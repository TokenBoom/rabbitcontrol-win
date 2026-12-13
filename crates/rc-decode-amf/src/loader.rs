//! AMD AMF 运行时（`amfrt64.dll`）动态加载与 RAII 接口守卫（仅 Windows）。
//!
//! - 严格仅从 System32 加载 `amfrt64.dll`（`LOAD_LIBRARY_SEARCH_SYSTEM32`，防 DLL 搜索劫持）；
//! - 绑定 `AMFQueryVersion` 与 `AMFInit`，校验运行时版本 `>= AMF_MIN_SUPPORTED_VERSION`（1.4.20）；
//! - 加载、符号解析、版本校验或 `AMFInit` 任一步失败时立刻调用 `FreeLibrary` 释放模块句柄；
//! - **永久缓存语义**：通过进程级 `OnceLock<Result<AmfDecLib, String>>` 共享，加载成功后模块句柄与
//!   `AMFFactory` 单例在进程生命周期内常驻不卸载（后续读取完全无锁）；若首次加载失败，失败原因同样被
//!   `OnceLock` 永久缓存（不会反复尝试 `LoadLibraryExW`；如驱动在进程运行期间补装，需重启进程生效）。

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
use crate::error::{check, status_name, AmfDecError};

/// 已加载并初始化的 AMD AMF 运行时只读表（进程级 `OnceLock` 共享，无锁访问）。
pub struct AmfDecLib {
    _hmodule: HMODULE,
    runtime_version: u64,
    factory: *mut AMFObject,
    _query_version: FnAmfQueryVersion,
    _init: FnAmfInit,
}

// SAFETY: `amfrt64.dll` 一旦进入 `OnceLock` 便在进程生命周期内常驻不卸载；
// `AMFFactory` 是 AMF 进程级单例（见 `core/Factory.h:53`），方法线程安全且加载后结构体字段完全只读。
unsafe impl Send for AmfDecLib {}
// SAFETY: 同上，结构体字段全部只读且 `AMFFactory` 为 AMF 文档定义的进程级单例。
unsafe impl Sync for AmfDecLib {}

static LIB: OnceLock<Result<AmfDecLib, String>> = OnceLock::new();

/// 加载失败时自动 `FreeLibrary` 的临时模块句柄守卫。
struct ModuleGuard(HMODULE);

impl ModuleGuard {
    fn into_raw(mut self) -> HMODULE {
        let h = self.0;
        self.0 = HMODULE(std::ptr::null_mut());
        h
    }
}

impl Drop for ModuleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` 由 `LoadLibraryExW` 返回且未移交所有权，仅在此释放一次。
            unsafe {
                let _ = FreeLibrary(self.0);
            }
        }
    }
}

/// # Safety
/// `T` 必须是与导出符号 ABI 一致的函数指针类型（与 `*const c_void` 同尺寸）。
unsafe fn load_sym<T: Copy>(hmod: HMODULE, name: &'static CStr) -> Option<T> {
    debug_assert_eq!(
        std::mem::size_of::<T>(),
        std::mem::size_of::<*const c_void>()
    );
    // SAFETY: `hmod` 为有效模块句柄；`name` 为静态 NUL 结尾导出名。
    let p = unsafe { GetProcAddress(hmod, PCSTR(name.as_ptr().cast())) }?;
    // SAFETY: 调用方保证 `T` 为与函数指针同尺寸的外部函数指针类型。
    Some(unsafe { std::mem::transmute_copy(&p) })
}

fn load_amf() -> Result<AmfDecLib, String> {
    // SAFETY: `AMF_DLL_NAME_W` 为静态 NUL 结尾 UTF-16 串；仅搜索 System32 防劫持。
    let hmod = unsafe {
        LoadLibraryExW(
            PCWSTR(AMF_DLL_NAME_W.as_ptr()),
            None,
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    }
    .map_err(|e| format!("System32 中无法加载 amfrt64.dll：{e}"))?;

    if hmod.is_invalid() {
        return Err("LoadLibraryExW(amfrt64.dll) 返回无效句柄".into());
    }
    let guard = ModuleGuard(hmod);

    // SAFETY: `hmod` 刚由 `LoadLibraryExW` 成功加载；签名与 `core/Factory.h:105-106` 一致。
    let query_version: FnAmfQueryVersion = unsafe { load_sym(hmod, c"AMFQueryVersion") }
        .ok_or_else(|| "amfrt64.dll 缺少导出符号 AMFQueryVersion".to_string())?;
    // SAFETY: 同上。
    let init: FnAmfInit = unsafe { load_sym(hmod, c"AMFInit") }
        .ok_or_else(|| "amfrt64.dll 缺少导出符号 AMFInit".to_string())?;

    let mut runtime_ver: u64 = 0;
    // SAFETY: `runtime_ver` 为有效输出槽；`AMFQueryVersion` 使用 `extern "C"` 调用约定。
    let st_qv = unsafe { query_version(&mut runtime_ver) };
    if st_qv != AMF_OK {
        return Err(format!(
            "AMFQueryVersion 失败：{} ({st_qv})",
            status_name(st_qv)
        ));
    }
    if runtime_ver < AMF_MIN_SUPPORTED_VERSION {
        return Err(format!(
            "AMF 运行时版本过旧：0x{runtime_ver:016x} < 最低要求 0x{AMF_MIN_SUPPORTED_VERSION:016x} (1.4.20)"
        ));
    }

    let req_ver = runtime_ver.min(AMF_FULL_VERSION_1_4_35);
    let mut factory: *mut AMFObject = std::ptr::null_mut();
    // SAFETY: `factory` 为有效输出槽；`AMFInit` 使用 `extern "C"`。
    let mut st_init = unsafe { init(req_ver, &mut factory) };
    if (st_init != AMF_OK || factory.is_null()) && req_ver > AMF_FULL_VERSION_1_4_24 {
        factory = std::ptr::null_mut();
        // SAFETY: 同上，仅当首次请求高于 1.4.24 失败时回退请求 1.4.24，避免 1.4.20..1.4.24 被升版覆盖原始错误码。
        st_init = unsafe { init(AMF_FULL_VERSION_1_4_24, &mut factory) };
    }
    if st_init != AMF_OK || factory.is_null() {
        return Err(format!(
            "AMFInit 失败：{} ({st_init})，factory_null={}",
            status_name(st_init),
            factory.is_null()
        ));
    }

    tracing::debug!(
        runtime_version = format_args!("0x{runtime_ver:016x}"),
        "已从 System32 加载 AMD AMF 运行时"
    );
    Ok(AmfDecLib {
        _hmodule: guard.into_raw(),
        runtime_version: runtime_ver,
        factory,
        _query_version: query_version,
        _init: init,
    })
}

impl AmfDecLib {
    /// 已加载的 AMF 运行时版本号（`AMFQueryVersion` 返回值）。
    pub fn runtime_version(&self) -> u64 {
        self.runtime_version
    }

    /// 原始 `AMFFactory*` 指针（进程级单例，不实现 `AMFInterface`，无需 `Release`）。
    pub fn factory(&self) -> *mut AMFObject {
        self.factory
    }

    /// 调用 `AMFFactory::CreateContext`，返回带 `Terminate + Release` RAII 守卫的上下文。
    pub fn create_context(&self) -> Result<AmfContextGuard, AmfDecError> {
        let mut ctx: *mut AMFObject = std::ptr::null_mut();
        // SAFETY: `self.factory` 是 `AMFInit` 返回的有效 `AMFFactory*`，槽 0 为 `CreateContext`。
        let st = unsafe {
            let f: FnFactoryCreateContext = vtbl_fn(self.factory, VTBL_FACTORY_CREATE_CONTEXT);
            f(self.factory, &mut ctx)
        };
        check("AMFFactory::CreateContext", st)?;
        if ctx.is_null() {
            return Err(AmfDecError::Amf {
                call: "AMFFactory::CreateContext",
                code: AMF_INVALID_POINTER,
            });
        }
        Ok(AmfContextGuard { raw: ctx })
    }

    /// 调用 `AMFFactory::CreateComponent`，返回绑定到 `ctx` 生命周期的组件 RAII 守卫。
    pub fn create_decoder_component<'a>(
        &self,
        ctx: &'a AmfContextGuard,
        codec: Codec,
    ) -> Result<AmfComponentGuard<'a>, AmfDecError> {
        let comp_id = decoder_component_id_w(codec);
        let mut comp: *mut AMFObject = std::ptr::null_mut();
        // SAFETY: `self.factory` 与 `ctx.as_raw()` 均有效；`comp_id` 为静态 NUL 结尾 UTF-16 串。
        let st = unsafe {
            let f: FnFactoryCreateComponent = vtbl_fn(self.factory, VTBL_FACTORY_CREATE_COMPONENT);
            f(self.factory, ctx.as_raw(), comp_id.as_ptr(), &mut comp)
        };
        check("AMFFactory::CreateComponent", st)?;
        if comp.is_null() {
            return Err(AmfDecError::Amf {
                call: "AMFFactory::CreateComponent",
                code: AMF_INVALID_POINTER,
            });
        }
        Ok(AmfComponentGuard {
            raw: comp,
            _ctx: PhantomData,
        })
    }

    /// 调用 `AMFFactory::CreateComponent`，返回无借用生命周期的组件 RAII 守卫（仅 crate 内部使用，
    /// 供 `AmfDecoder` 与 [`AmfContextGuard`] 共存）。
    ///
    /// 内部不变量：持有者**必须**保证在所属 [`AmfContextGuard`] Drop 之前先 Drop 返回的
    /// [`AmfOwnedComponent`]（`AmfDecoder` 通过字段顺序与显式 `Drop` 双重锁定），严禁向 crate 外部公开。
    pub(crate) fn create_decoder_component_owned(
        &self,
        ctx: &AmfContextGuard,
        codec: Codec,
    ) -> Result<AmfOwnedComponent, AmfDecError> {
        let comp_id = decoder_component_id_w(codec);
        let mut comp: *mut AMFObject = std::ptr::null_mut();
        // SAFETY: `self.factory` 与 `ctx.as_raw()` 均有效；`comp_id` 为静态 NUL 结尾 UTF-16 串。
        let st = unsafe {
            let f: FnFactoryCreateComponent = vtbl_fn(self.factory, VTBL_FACTORY_CREATE_COMPONENT);
            f(self.factory, ctx.as_raw(), comp_id.as_ptr(), &mut comp)
        };
        check("AMFFactory::CreateComponent", st)?;
        if comp.is_null() {
            return Err(AmfDecError::Amf {
                call: "AMFFactory::CreateComponent",
                code: AMF_INVALID_POINTER,
            });
        }
        Ok(AmfOwnedComponent { raw: comp })
    }
}

/// 取得（首次调用时加载）全局只读 AMF 运行时句柄。
///
/// 注意：首次加载失败会被 `OnceLock` 永久缓存，后续调用无锁直接返回相同 `Err(Load)`。
pub fn lib() -> Result<&'static AmfDecLib, AmfDecError> {
    LIB.get_or_init(load_amf)
        .as_ref()
        .map_err(|m| AmfDecError::Load(m.clone()))
}

/// 检查本机能否加载可用版本的 `amfrt64.dll`（不创建任何 AMF 上下文或组件）。
pub fn runtime_loaded() -> Result<(), AmfDecError> {
    lib().map(|_| ())
}

// ---------------------------------------------------------------------------
// RAII 守卫：覆盖全部正常与 `?` 错误返回路径，杜绝 AMF / COM 句柄泄漏
// ---------------------------------------------------------------------------

/// 通用 `AMFInterface` 派生对象（`AMFCaps`、`AMFIOCaps`、`AMFSurface`、`AMFBuffer` 等）
/// 的 RAII 守卫：`Drop` 时调用 `AMFInterface::Release()`。
pub struct AmfPtr {
    raw: *mut AMFObject,
}

impl AmfPtr {
    /// 接管一个非空、调用方已持有引用计数的 `AMFInterface*` 所有权。
    ///
    /// # Safety
    /// `raw` 必须是非空且由 AMF 刚交付所有权（引用计数已包含本守卫）的有效 `AMFInterface` 对象。
    pub unsafe fn from_raw(raw: *mut AMFObject) -> Option<Self> {
        if raw.is_null() {
            None
        } else {
            Some(Self { raw })
        }
    }

    /// 借用底层原始接口指针（生命周期受本守卫约束）。
    #[inline]
    pub fn as_raw(&self) -> *mut AMFObject {
        self.raw
    }
}

impl Drop for AmfPtr {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` 归本守卫独占一次引用计数，仅在此释放一次。
            unsafe { amf_release(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

/// `AMFContext` RAII 守卫：`Drop` 时依次调用 `Terminate()` 与 `Release()`。
pub struct AmfContextGuard {
    raw: *mut AMFObject,
}

impl AmfContextGuard {
    /// 原始 `AMFContext*`。
    #[inline]
    pub fn as_raw(&self) -> *mut AMFObject {
        self.raw
    }

    /// 绑定外部共享 `ID3D11Device*`（`AMFContext::InitDX11(dx11_device, AMF_DX11_0)`）。
    ///
    /// # Safety
    /// `dx11_device` 必须是指向存活 `ID3D11Device` 的非空 COM 指针（AMF 内部会自行 `AddRef`）。
    pub unsafe fn init_dx11(&self, dx11_device: *mut c_void) -> Result<(), AmfDecError> {
        if dx11_device.is_null() {
            return Err(AmfDecError::Amf {
                call: "AMFContext::InitDX11",
                code: AMF_INVALID_POINTER,
            });
        }
        // SAFETY: `self.raw` 是有效 `AMFContext*`（槽 18 为 `InitDX11`），`dx11_device` 由调用方保证有效。
        let st = unsafe {
            let f: FnContextInitDx11 = vtbl_fn(self.raw, VTBL_CONTEXT_INIT_DX11);
            f(self.raw, dx11_device, AMF_DX11_0)
        };
        check("AMFContext::InitDX11", st)
    }

    /// 分配宿主内存 `AMFBuffer`（`AMFContext::AllocBuffer(AMF_MEMORY_HOST, size, &mut buf)`）。
    pub fn alloc_host_buffer(&self, size: usize) -> Result<AmfPtr, AmfDecError> {
        let mut buf: *mut AMFObject = std::ptr::null_mut();
        // SAFETY: `self.raw` 为有效 `AMFContext*`，槽 43 为 `AllocBuffer`。
        let st = unsafe {
            let f: FnContextAllocBuffer = vtbl_fn(self.raw, VTBL_CONTEXT_ALLOC_BUFFER);
            f(self.raw, AMF_MEMORY_HOST, size, &mut buf)
        };
        check("AMFContext::AllocBuffer", st)?;
        // SAFETY: `AllocBuffer` 返回 `AMF_OK` 时交付一个新增引用的 `AMFBuffer*`。
        unsafe { AmfPtr::from_raw(buf) }.ok_or(AmfDecError::Amf {
            call: "AMFContext::AllocBuffer",
            code: AMF_INVALID_POINTER,
        })
    }

    /// 获取 AMF DX11 设备互斥锁（对齐官方 `AMFContext::AMFDX11Locker`，Drop 时自动 `UnlockDX11`）。
    pub fn lock_dx11(&self) -> Result<AmfDx11Lock<'_>, AmfDecError> {
        // SAFETY: `self.raw` 为有效且已 `InitDX11` 的 `AMFContext*`，槽 20 为 `LockDX11`。
        let st = unsafe {
            let f: FnContextLock = vtbl_fn(self.raw, VTBL_CONTEXT_LOCK_DX11);
            f(self.raw)
        };
        check("AMFContext::LockDX11", st)?;
        Ok(AmfDx11Lock { ctx: self })
    }
}

/// `AMFContext::LockDX11` / `UnlockDX11` 的 RAII 锁守卫（对齐官方 `AMFContext::AMFDX11Locker`）。
pub struct AmfDx11Lock<'a> {
    ctx: &'a AmfContextGuard,
}

impl Drop for AmfDx11Lock<'_> {
    fn drop(&mut self) {
        // SAFETY: 构造时已成功 `LockDX11`，`ctx` 在 `'a` 期间有效；槽 21 为 `UnlockDX11`。
        unsafe {
            let f: FnContextLock = vtbl_fn(self.ctx.as_raw(), VTBL_CONTEXT_UNLOCK_DX11);
            let _ = f(self.ctx.as_raw());
        }
    }
}

impl Drop for AmfContextGuard {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` 由本守卫独占；先 `Terminate` 释放内部 DX11 引用，再 `Release`。
            unsafe {
                let term: FnContextTerminate = vtbl_fn(self.raw, VTBL_CONTEXT_TERMINATE);
                let _ = term(self.raw);
                amf_release(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

/// `AMFComponent` RAII 守卫：生命周期 `'a` 绑定到所属 [`AmfContextGuard`]，
/// 在编译期保证组件严格先于上下文 `Terminate()` 并 `Release()`（对齐 `SimpleDecoder.cpp:252-257`）。
pub struct AmfComponentGuard<'a> {
    raw: *mut AMFObject,
    _ctx: PhantomData<&'a AmfContextGuard>,
}

impl AmfComponentGuard<'_> {
    /// 原始 `AMFComponent*`。
    #[inline]
    pub fn as_raw(&self) -> *mut AMFObject {
        self.raw
    }

    /// 调用 `AMFComponent::GetCaps`，返回带 `Release` RAII 守卫的 `AMFCaps`。
    pub fn get_caps(&self) -> Result<AmfPtr, AmfDecError> {
        let mut caps: *mut AMFObject = std::ptr::null_mut();
        // SAFETY: `self.raw` 为有效 `AMFComponent*`；`caps` 为有效输出槽。
        let st = unsafe { amf_comp_get_caps(self.raw, &mut caps) };
        check("AMFComponent::GetCaps", st)?;
        // SAFETY: `GetCaps` 返回 `AMF_OK` 时交付一个新增引用的 `AMFCaps*`。
        unsafe { AmfPtr::from_raw(caps) }.ok_or(AmfDecError::Amf {
            call: "AMFComponent::GetCaps",
            code: AMF_INVALID_POINTER,
        })
    }
}

impl Drop for AmfComponentGuard<'_> {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: `self.raw` 为有效 `AMFComponent*`，且 `'a` 保证所属 `AMFContext` 仍存活。
            unsafe {
                let _ = amf_comp_terminate(self.raw);
                amf_release(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

/// 无借用生命周期参数的 `AMFComponent` RAII 守卫（仅 crate 内部使用，供 `AmfDecoder` 与
/// [`AmfContextGuard`] 共存；不向外部公开，避免安全 Rust 代码反序 Drop 触发 UB）。
///
/// 持有者必须保证在所属 [`AmfContextGuard`] Drop 之前释放本守卫；Drop 时依次调用
/// `Terminate()` 与 `Release()`（对齐官方 `SimpleDecoder.cpp:252-257`）。
pub(crate) struct AmfOwnedComponent {
    raw: *mut AMFObject,
}

/// 清理 `AMFPropertyStorage::GetProperty` 写回的 `AMFVariantStruct`：
/// 若运行时返回了 `AMF_VARIANT_INTERFACE`，立刻调用 `AMFInterface::Release()` 防引用计数泄漏，
/// 并归零 `var` 避免悬空指针；若意外遇到堆分配字符串类型则记录 debug 日志。
///
/// # Safety
/// `var` 必须是由 AMF `GetProperty` 刚填充且尚未清理过的有效 `AMFVariantStruct`。
pub(crate) unsafe fn clear_variant(var: &mut AMFVariantStruct) {
    if var.var_type == AMF_VARIANT_INTERFACE {
        // SAFETY: `AMF_VARIANT_INTERFACE` 载荷起始指针宽度字节为 AMF 增引用后的 `AMFInterface*`；
        // 使用 `read_unaligned` 直接读取指针以保留 provenance。
        let ptr =
            unsafe { std::ptr::read_unaligned(var.payload.as_ptr().cast::<*mut AMFObject>()) };
        // SAFETY: `ptr` 为 AMF 增引用后的 `AMFInterface*`（为空时 `amf_release` 安全空操作）。
        unsafe { amf_release(ptr) };
    } else if matches!(var.var_type, AMF_VARIANT_STRING | AMF_VARIANT_WSTRING) {
        tracing::debug!(
            var_type = var.var_type,
            "AMF GetProperty 返回了非预期的字符串 Variant（无法跨 DLL 释放 CRT 堆）"
        );
    }
    *var = AMFVariantStruct::default();
}

/// 从任意 `AMFPropertyStorage` 派生对象读取 `i64` 属性，并在返回前清理 `AMFVariantStruct` 防泄漏。
///
/// # Safety
/// `obj` 必须为有效的 `AMFPropertyStorage` 派生对象指针；`name_w` 为静态 NUL 结尾 UTF-16 串。
pub(crate) unsafe fn get_i64_property(obj: *mut AMFObject, name_w: &'static [u16]) -> Option<i64> {
    let mut var = AMFVariantStruct::default();
    // SAFETY: `obj` 有效，槽 4 为 `GetProperty`，`var` 为有效输出槽。
    let st = unsafe {
        let f: FnGetProperty = vtbl_fn(obj, VTBL_PROP_GET_PROPERTY);
        f(obj, name_w.as_ptr(), &mut var)
    };
    let val = if st == AMF_OK { var.as_i64() } else { None };
    // SAFETY: `var` 刚由 `GetProperty` 写入（若失败仍为 `AMF_VARIANT_EMPTY` 无操作）。
    unsafe { clear_variant(&mut var) };
    val
}

/// 从任意 `AMFPropertyStorage` 派生对象读取 `AMFSize` 属性，并在返回前清理 `AMFVariantStruct` 防泄漏。
///
/// # Safety
/// `obj` 必须为有效的 `AMFPropertyStorage` 派生对象指针；`name_w` 为静态 NUL 结尾 UTF-16 串。
pub(crate) unsafe fn get_size_property(
    obj: *mut AMFObject,
    name_w: &'static [u16],
) -> Option<AMFSize> {
    let mut var = AMFVariantStruct::default();
    // SAFETY: `obj` 有效，槽 4 为 `GetProperty`，`var` 为有效输出槽。
    let st = unsafe {
        let f: FnGetProperty = vtbl_fn(obj, VTBL_PROP_GET_PROPERTY);
        f(obj, name_w.as_ptr(), &mut var)
    };
    let val = if st == AMF_OK {
        variant_as_size(&var)
    } else {
        None
    };
    // SAFETY: `var` 刚由 `GetProperty` 写入（若失败仍为 `AMF_VARIANT_EMPTY` 无操作）。
    unsafe { clear_variant(&mut var) };
    val
}

impl AmfOwnedComponent {
    /// 设置组件属性（`AMFPropertyStorage::SetProperty`）。
    pub(crate) fn set_property(
        &self,
        name_w: &'static [u16],
        value: AMFVariantStruct,
    ) -> AMF_RESULT {
        // SAFETY: `self.raw` 为有效 `AMFComponent*`（继承 `AMFPropertyStorage`），`name_w` 静态 NUL 结尾。
        unsafe {
            let f: FnSetProperty = vtbl_fn(self.raw, VTBL_PROP_SET_PROPERTY);
            f(self.raw, name_w.as_ptr(), value)
        }
    }

    /// 读取组件 `AMFSize` 属性（内部自动清理 `AMFVariantStruct`，不暴露易泄漏裸 Variant）。
    pub(crate) fn get_size_property(&self, name_w: &'static [u16]) -> Option<AMFSize> {
        // SAFETY: `self.raw` 为有效 `AMFComponent*`（继承 `AMFPropertyStorage`）。
        unsafe { get_size_property(self.raw, name_w) }
    }

    /// 在 `AMFComponent::Init` 之前配置低延迟重排、best-effort `LowLatencyDecode` 与解码序时间戳属性。
    pub(crate) fn apply_decoder_properties(
        &self,
        tuning: crate::diag::AmfTuning,
    ) -> Result<(), AmfDecError> {
        let st_reorder = self.set_property(
            AMF_VIDEO_DECODER_REORDER_MODE_W,
            AMFVariantStruct::from_i64(tuning.reorder_mode()),
        );
        if st_reorder != AMF_OK {
            if crate::error::is_device_fatal_code(st_reorder) {
                return Err(AmfDecError::Amf {
                    call: "SetProperty(ReorderMode)",
                    code: st_reorder,
                });
            }
            tracing::debug!(
                code = st_reorder,
                name = status_name(st_reorder),
                "AMF：设置 AMF_VIDEO_DECODER_REORDER_MODE 返回非 OK，继续初始化"
            );
        }

        // `LowLatencyDecode`（`VideoDecoderUVD.h:114`）：部分旧驱动或非 H.264 组件可能返回
        // `AMF_NOT_FOUND` / `AMF_NOT_SUPPORTED`，best-effort 记 debug 日志不致命。
        let st_ll = self.set_property(
            AMF_VIDEO_DECODER_LOW_LATENCY_W,
            AMFVariantStruct::from_bool(tuning.low_latency),
        );
        if st_ll != AMF_OK {
            if crate::error::is_device_fatal_code(st_ll) {
                return Err(AmfDecError::Amf {
                    call: "SetProperty(LowLatencyDecode)",
                    code: st_ll,
                });
            }
            tracing::debug!(
                code = st_ll,
                name = status_name(st_ll),
                "AMF：LowLatencyDecode 属性未生效（部分驱动/编码不支持），忽略"
            );
        }

        let st_ts = self.set_property(
            AMF_TIMESTAMP_MODE_W,
            AMFVariantStruct::from_i64(AMF_TS_DECODE),
        );
        check("SetProperty(TimestampMode)", st_ts)
    }

    /// 调用 `AMFComponent::Init(format, width, height)`。
    pub fn init(
        &self,
        format: AMF_SURFACE_FORMAT,
        width: i32,
        height: i32,
    ) -> Result<(), AmfDecError> {
        // SAFETY: `self.raw` 为有效 `AMFComponent*`，槽 17 为 `Init`。
        let st = unsafe {
            let f: FnCompInit = vtbl_fn(self.raw, VTBL_COMP_INIT);
            f(self.raw, format, width, height)
        };
        check("AMFComponent::Init", st)
    }

    /// 调用 `AMFComponent::ReInit(width, height)`。
    pub fn reinit(&self, width: i32, height: i32) -> AMF_RESULT {
        // SAFETY: `self.raw` 为有效 `AMFComponent*`。
        unsafe { amf_comp_reinit(self.raw, width, height) }
    }

    /// 调用 `AMFComponent::Terminate()`。
    pub fn terminate(&self) -> AMF_RESULT {
        // SAFETY: `self.raw` 为有效 `AMFComponent*`。
        unsafe { amf_comp_terminate(self.raw) }
    }

    /// 调用 `AMFComponent::Flush()`。
    pub fn flush(&self) -> AMF_RESULT {
        // SAFETY: `self.raw` 为有效 `AMFComponent*`。
        unsafe { amf_comp_flush(self.raw) }
    }

    /// 调用 `AMFComponent::SubmitInput(data)`（`data` 为 `None` 时传 `NULL`，用于 `AMF_REPEAT` 续交）。
    pub fn submit_input(&self, data: Option<&AmfPtr>) -> AMF_RESULT {
        let ptr = data.map_or(std::ptr::null_mut(), AmfPtr::as_raw);
        // SAFETY: `self.raw` 为有效 `AMFComponent*`；`ptr` 非空时为存活 `AMFData*`。
        unsafe {
            let f: FnCompSubmitInput = vtbl_fn(self.raw, VTBL_COMP_SUBMIT_INPUT);
            f(self.raw, ptr)
        }
    }

    /// 调用 `AMFComponent::QueryOutput(&mut out)`，立刻用 [`AmfPtr`] 接管任何非空输出。
    pub fn query_output(&self) -> (AMF_RESULT, Option<AmfPtr>) {
        let mut out: *mut AMFObject = std::ptr::null_mut();
        // SAFETY: `self.raw` 为有效 `AMFComponent*`；`out` 为有效输出槽。
        let st = unsafe {
            let f: FnCompQueryOutput = vtbl_fn(self.raw, VTBL_COMP_QUERY_OUTPUT);
            f(self.raw, &mut out)
        };
        // SAFETY: `QueryOutput` 返回非空 `out` 时交付一次引用计数，由 `AmfPtr` 立即接管。
        let ptr = unsafe { AmfPtr::from_raw(out) };
        (st, ptr)
    }
}

impl Drop for AmfOwnedComponent {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            // SAFETY: 持有方保证所属 `AMFContext` 仍存活，先 `Terminate` 再 `Release`。
            unsafe {
                let _ = amf_comp_terminate(self.raw);
                amf_release(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}
