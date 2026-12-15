//! 物理硬件渲染适配器过滤（经 `gdi32.dll` `D3DKMTQueryAdapterInfo(KMTQAITYPE_ADAPTERTYPE)` 识别并剔除
//! IddCx 间接虚拟显示适配器与无渲染能力适配器）。
//!
//! 设计约束：
//! - **零锁竞争 / 零阻塞 / 零 UMD 加载**：通过 `OnceLock` 一次性从 `System32\gdi32.dll` 解析
//!   `D3DKMTOpenAdapterFromLuid` / `D3DKMTQueryAdapterInfo` / `D3DKMTCloseAdapter` 三个函数指针；
//!   `KMTQAITYPE_ADAPTERTYPE` 仅读取 `dxgkrnl` 内存标志，不加载厂商 UMD、不唤醒休眠独显（D3cold）。
//! - **零句柄泄漏**：打开的内核适配器句柄 `hAdapter` 由 RAII 守卫确保在所有返回/异常路径必定关闭。
//! - **Fail-open 降级**：若在非标准/受限环境中缺符号或查询返回非成功 `NTSTATUS`，返回 `None` 并回退为
//!   仅按 `DXGI_ADAPTER_FLAG_SOFTWARE` 过滤，绝不误杀可用物理显卡。

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::core::{s, w};
use windows::Win32::Foundation::{FreeLibrary, LUID};
use windows::Win32::Graphics::Dxgi::{DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

/// `KMTQUERYADAPTERINFOTYPE::KMTQAITYPE_ADAPTERTYPE`（Windows 8+ WDDM 1.2 冻结 ABI 常量）。
const KMTQAITYPE_ADAPTERTYPE: i32 = 15;

/// `D3DKMT_ADAPTERTYPE::RenderSupported`（bit 0）：适配器支持硬件渲染设备。
pub(crate) const ADAPTER_TYPE_RENDER_SUPPORTED: u32 = 1 << 0;
/// `D3DKMT_ADAPTERTYPE::SoftwareDevice`（bit 2）：软件实现适配器（如 Microsoft Basic Render Driver）。
pub(crate) const ADAPTER_TYPE_SOFTWARE_DEVICE: u32 = 1 << 2;
/// `D3DKMT_ADAPTERTYPE::IndirectDisplayDevice`（bit 6）：IddCx 间接/虚拟显示驱动适配器。
pub(crate) const ADAPTER_TYPE_INDIRECT_DISPLAY_DEVICE: u32 = 1 << 6;

#[repr(C)]
struct D3dkmtOpenAdapterFromLuid {
    adapter_luid: LUID,
    h_adapter: u32,
}

#[repr(C)]
struct D3dkmtCloseAdapter {
    h_adapter: u32,
}

#[repr(C)]
struct D3dkmtQueryAdapterInfo {
    h_adapter: u32,
    info_type: i32,
    private_driver_data: *mut c_void,
    private_driver_data_size: u32,
}

// 编译期锁定 WDK `d3dkmthk.h` ABI 尺寸与对齐，杜绝结构偏移回归。
const _: () = {
    assert!(std::mem::size_of::<D3dkmtOpenAdapterFromLuid>() == 12);
    assert!(std::mem::align_of::<D3dkmtOpenAdapterFromLuid>() == 4);
    assert!(std::mem::size_of::<D3dkmtCloseAdapter>() == 4);
    assert!(std::mem::align_of::<D3dkmtCloseAdapter>() == 4);
    #[cfg(target_pointer_width = "64")]
    {
        assert!(std::mem::size_of::<D3dkmtQueryAdapterInfo>() == 24);
        assert!(std::mem::align_of::<D3dkmtQueryAdapterInfo>() == 8);
    }
    #[cfg(target_pointer_width = "32")]
    {
        assert!(std::mem::size_of::<D3dkmtQueryAdapterInfo>() == 16);
        assert!(std::mem::align_of::<D3dkmtQueryAdapterInfo>() == 4);
    }
};

type OpenAdapterFromLuidFn = unsafe extern "system" fn(*mut D3dkmtOpenAdapterFromLuid) -> i32;
type QueryAdapterInfoFn = unsafe extern "system" fn(*mut D3dkmtQueryAdapterInfo) -> i32;
type CloseAdapterFn = unsafe extern "system" fn(*const D3dkmtCloseAdapter) -> i32;

#[derive(Clone, Copy)]
struct D3dkmtApi {
    open: OpenAdapterFromLuidFn,
    query: QueryAdapterInfoFn,
    close: CloseAdapterFn,
}

/// 进程级一次性解析结果（初始化后全路径无锁原子只读）。
static D3DKMT_API: OnceLock<Option<D3dkmtApi>> = OnceLock::new();

fn load_d3dkmt_api() -> Option<D3dkmtApi> {
    // SAFETY: 使用 `LOAD_LIBRARY_SEARCH_SYSTEM32` 仅从 System32 加载系统核心库 `gdi32.dll`，杜绝 DLL 劫持。
    let module =
        match unsafe { LoadLibraryExW(w!("gdi32.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) } {
            Ok(m) => m,
            Err(err) => {
                tracing::debug!(
                    "[d3d11] 加载 System32\\gdi32.dll 失败，回退仅按 DXGI 软件标志过滤：{err}"
                );
                return None;
            }
        };

    // SAFETY: `module` 为刚成功加载的有效 `HMODULE`，符号名均为以 NUL 结尾的 ASCII 常量。
    let open_sym = unsafe { GetProcAddress(module, s!("D3DKMTOpenAdapterFromLuid")) };
    let query_sym = unsafe { GetProcAddress(module, s!("D3DKMTQueryAdapterInfo")) };
    let close_sym = unsafe { GetProcAddress(module, s!("D3DKMTCloseAdapter")) };

    let (Some(open_sym), Some(query_sym), Some(close_sym)) = (open_sym, query_sym, close_sym)
    else {
        // 缺任意符号时释放本次模块引用，避免引用泄漏。
        // SAFETY: `module` 由本函数加载且尚未移交。
        unsafe {
            let _ = FreeLibrary(module);
        }
        tracing::debug!("[d3d11] gdi32.dll 缺少 D3DKMT 导出符号，回退仅按 DXGI 软件标志过滤");
        return None;
    };

    // 全部符号解析成功：保持 `gdi32.dll` 进程级常驻（本身为 Win32 KnownDLL），确保缓存的函数指针永久有效。
    // SAFETY: 三个导出符号的标准 WDK C ABI 签名与上述 `extern "system" fn` 逐参一致。
    let open = unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, OpenAdapterFromLuidFn>(open_sym)
    };
    let query = unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, QueryAdapterInfoFn>(query_sym)
    };
    let close = unsafe {
        std::mem::transmute::<unsafe extern "system" fn() -> isize, CloseAdapterFn>(close_sym)
    };

    Some(D3dkmtApi { open, query, close })
}

fn d3dkmt_api() -> Option<D3dkmtApi> {
    *D3DKMT_API.get_or_init(load_d3dkmt_api)
}

/// RAII 守卫：保证已打开的 `D3DKMT` 内核适配器句柄在所有退出路径必定关闭。
struct KmtAdapterGuard {
    close: CloseAdapterFn,
    handle: u32,
}

impl Drop for KmtAdapterGuard {
    fn drop(&mut self) {
        let arg = D3dkmtCloseAdapter {
            h_adapter: self.handle,
        };
        // SAFETY: `self.handle` 由配对成功的 `D3DKMTOpenAdapterFromLuid` 返回且仅在此关闭一次。
        let _ = unsafe { (self.close)(&arg) };
    }
}

/// 按 `LUID` 查询内核 `D3DKMT_ADAPTERTYPE` 原始位掩码；API 不可用或查询失败时返回 `None`（fail-open）。
pub(crate) fn query_adapter_type_bits(luid: LUID) -> Option<u32> {
    if luid.LowPart == 0 && luid.HighPart == 0 {
        return None;
    }
    let api = d3dkmt_api()?;
    let mut open = D3dkmtOpenAdapterFromLuid {
        adapter_luid: luid,
        h_adapter: 0,
    };
    // SAFETY: `open` 为完整初始化的栈结构体，指针在调用期间有效。
    let open_status = unsafe { (api.open)(&mut open) };
    if open_status < 0 || open.h_adapter == 0 {
        tracing::debug!(
            luid_hi = format_args!("0x{:08x}", luid.HighPart as u32),
            luid_lo = format_args!("0x{:08x}", luid.LowPart),
            status = format_args!("0x{:08x}", open_status as u32),
            "[d3d11] D3DKMTOpenAdapterFromLuid 未成功，fail-open 保留该适配器"
        );
        return None;
    }
    let _guard = KmtAdapterGuard {
        close: api.close,
        handle: open.h_adapter,
    };

    let mut adapter_type: u32 = 0;
    let mut query = D3dkmtQueryAdapterInfo {
        h_adapter: open.h_adapter,
        info_type: KMTQAITYPE_ADAPTERTYPE,
        private_driver_data: (&mut adapter_type as *mut u32).cast::<c_void>(),
        private_driver_data_size: std::mem::size_of::<u32>() as u32,
    };
    // SAFETY: `query` 与其指向的 4 字节栈缓冲 `adapter_type` 在调用期间有效且尺寸匹配 `D3DKMT_ADAPTERTYPE`。
    let query_status = unsafe { (api.query)(&mut query) };
    if query_status < 0 {
        tracing::debug!(
            luid_hi = format_args!("0x{:08x}", luid.HighPart as u32),
            luid_lo = format_args!("0x{:08x}", luid.LowPart),
            status = format_args!("0x{:08x}", query_status as u32),
            "[d3d11] D3DKMTQueryAdapterInfo(KMTQAITYPE_ADAPTERTYPE) 未成功，fail-open 保留该适配器"
        );
        return None;
    }
    Some(adapter_type)
}

/// 纯逻辑判定：`D3DKMT_ADAPTERTYPE` 位掩码是否代表可独立硬件渲染的物理/半虚拟化 GPU。
///
/// - 必须 `RenderSupported = 1`（排除显示专用驱动、IddCx 虚拟屏桩与 MCDM ComputeOnly 设备）；
/// - 必须 `SoftwareDevice = 0`（排除软件光栅化器）；
/// - 必须 `IndirectDisplayDevice = 0`（排除 IddCx 虚拟显示适配器）；
/// - 刻意不要求 `DisplaySupported = 1`（保留无头纯渲染物理卡/服务器卡），亦不排除 `Paravirtualized = 1`（保留 Hyper-V GPU-PV）。
pub(crate) fn is_render_hardware_adapter_type(bits: u32) -> bool {
    let render = (bits & ADAPTER_TYPE_RENDER_SUPPORTED) != 0;
    let software = (bits & ADAPTER_TYPE_SOFTWARE_DEVICE) != 0;
    let indirect = (bits & ADAPTER_TYPE_INDIRECT_DISPLAY_DEVICE) != 0;
    render && !software && !indirect
}

/// 纯逻辑判定：综合 DXGI 标志与可选的 `D3DKMT_ADAPTERTYPE` 结果判断适配器是否应纳入硬件 GPU 列表。
pub(crate) fn should_include_hardware_adapter(
    dxgi_flags: u32,
    d3dkmt_adapter_type: Option<u32>,
) -> bool {
    if (dxgi_flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
        return false;
    }
    match d3dkmt_adapter_type {
        Some(bits) => is_render_hardware_adapter_type(bits),
        None => true,
    }
}

/// 判断一个 `DXGI_ADAPTER_DESC1` 是否为可用于硬件编解码/渲染的真实硬件适配器。
///
/// 短路 `DXGI_ADAPTER_FLAG_SOFTWARE` 避免对软件适配器做多余内核查询；
/// 其余适配器经 `D3DKMTQueryAdapterInfo(KMTQAITYPE_ADAPTERTYPE)` 剔除 IddCx 与无渲染能力设备。
pub(crate) fn is_hardware_render_adapter(desc: &DXGI_ADAPTER_DESC1) -> bool {
    if (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
        return false;
    }
    should_include_hardware_adapter(desc.Flags, query_adapter_type_bits(desc.AdapterLuid))
}
