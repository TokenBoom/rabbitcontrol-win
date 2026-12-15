//! RabbitControl Windows 共享 D3D11 设备上下文。
//!
//! 全进程统一由本 crate 持有一个 D3D11 设备单例（带多线程保护），
//! 采集/编码/解码/渲染四个后端全部在这个设备上创建纹理，链路各环节
//! 传递裸 `ID3D11Texture2D` 指针即可，无需共享句柄和键控互斥。
//!
//! # 当前状态
//!
//! [`SharedDevice`] 单例 + NV12 纹理创建已实现；TDR 重建联动在 M3 完善。

#![deny(missing_docs)]
#![allow(unsafe_code)] // 本 crate 整体为 FFI 边界：unsafe 仅限 windows-rs 投影调用点

mod adapter_filter;
mod planar;
pub mod pool;
pub mod probe;
mod texture_ring;

pub use planar::{
    attach_planar_uv, create_planar_pair, planar_uv_of, planar_uv_of_raw, PlanarPair,
    PlanarRebuildHook, PlanarTextureRing, PLANAR_RING_LEN, PLANAR_UV_GUID,
};
pub use pool::{
    decode_gpu_selector, encode_gpu_selector, pin_decode_device, pin_encode_device,
    resolve_decode_adapter_info, resolve_encode_adapter_info, set_decode_gpu_selector,
    set_encode_gpu_selector, DecodeDevicePinGuard, EncodeDevicePinGuard, GpuTargetChange,
};
pub use probe::{AdapterSelector, HardwareAdapterDesc};
pub use texture_ring::{RebuildHook, TextureRing, TEXTURE_RING_LEN};

/// 进程级解码器世代计数：每个解码器销毁（其纹理环随之释放）时自增，
/// 供渲染器据此判断缓存的解码纹理视图是否可能已失效。
pub static DECODER_EPOCH: AtomicU64 = AtomicU64::new(0);

/// 解码器销毁时调用：世代 +1。
pub fn bump_decoder_epoch() {
    DECODER_EPOCH.fetch_add(1, Ordering::Relaxed);
}

/// 读取当前解码器世代。
pub fn decoder_epoch() -> u64 {
    DECODER_EPOCH.load(Ordering::Relaxed)
}

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{Interface, GUID};
use windows::Win32::Foundation::{BOOL, FALSE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11Device1, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Query, ID3D11Resource, ID3D11Texture2D, ID3D11VideoDevice, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_QUERY_DESC, D3D11_QUERY_EVENT, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_DECODER_CONFIG,
    D3D11_VIDEO_DECODER_DESC,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIFactory5,
    DXGI_ADAPTER_DESC1, DXGI_FEATURE_PRESENT_ALLOW_TEARING,
};

/// NVIDIA PCI Vendor ID。
pub const VENDOR_NVIDIA: u32 = 0x10DE;
/// Intel PCI Vendor ID。
pub const VENDOR_INTEL: u32 = 0x8086;
/// AMD PCI Vendor ID。
pub const VENDOR_AMD: u32 = 0x1002;

/// 共享 D3D11 设备所绑定 GPU 适配器的身份摘要（构造期采集，热路径零锁只读）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AdapterInfo {
    /// PCI Vendor ID（如 NVIDIA `0x10DE` / Intel `0x8086` / AMD `0x1002`）。
    pub vendor_id: u32,
    /// PCI Device ID。
    pub device_id: u32,
    /// PCI Subsystem ID。
    pub sub_sys_id: u32,
    /// PCI Revision。
    pub revision: u32,
    /// 适配器局部唯一标识（`LUID` 打包为 `(HighPart << 32) | LowPart`）。
    pub luid: u64,
    /// 适配器描述文本（UTF-8）。
    pub description: String,
    /// DXGI UMD 驱动版本原始 64 位整数（`CheckInterfaceSupport(&IDXGIDevice::IID)`）。
    pub driver_version: Option<u64>,
    /// 专用显存大小（字节）。
    pub dedicated_video_memory_bytes: u64,
}

impl AdapterInfo {
    /// 将 64 位 UMD 版本号格式化为标准四段式 `major.minor.build.revision`。
    pub fn driver_version_string(&self) -> Option<String> {
        let v = self.driver_version?;
        Some(format!(
            "{}.{}.{}.{}",
            (v >> 48) & 0xFFFF,
            (v >> 32) & 0xFFFF,
            (v >> 16) & 0xFFFF,
            v & 0xFFFF
        ))
    }

    /// 返回不含开机随机 `LUID` 的跨重启持久适配器指纹（供能力缓存与 MFT 拒绝表按卡隔离）。
    pub fn persistent_fingerprint(&self) -> String {
        crate::probe::adapter_persistent_fingerprint(self)
    }
}

/// 进程级无锁在途编码纹理登记表。
///
/// 职责与「编码器注册表持有 COM 强引用（防地址 ABA 复用）」严格解耦：
/// - 异步编码器在 `submit_encode` 时登记原始 `ID3D11Texture2D*`，在硬件完成 `Unmap` 后通过
///   RAII [`InFlightTextureGuard`] 自动注销；
/// - 采集端轮转 `NV12_RING` 选槽位时调用 [`Self::contains`] O(1) 跳过在途纹理，
///   杜绝 2-deep 异步编码期间采集覆写正在被 GPU 编码引擎读取的纹理。
/// - 允许同一指针被并发登记多次（占用独立槽位），释放其中一次不影响其余引用。
pub struct InFlightTextureSet {
    slots: [AtomicUsize; Self::CAPACITY],
}

impl InFlightTextureSet {
    /// 同时追踪的最大在途纹理槽位数（覆盖主桌面 + 多路单应用窗口 2-deep 并发）。
    pub const CAPACITY: usize = 32;

    /// 创建空的无锁在途纹理登记表。
    pub fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| AtomicUsize::new(0)),
        }
    }

    /// 登记一张正在被编码器异步读取的纹理指针，返回 RAII 守卫（Drop 自动注销）。
    ///
    /// 空指针或极罕见 32 槽全满时返回 `None`（绝不阻塞）。
    pub fn acquire(self: &Arc<Self>, raw_ptr: usize) -> Option<InFlightTextureGuard> {
        if raw_ptr == 0 {
            return None;
        }
        for (idx, slot) in self.slots.iter().enumerate() {
            if slot
                .compare_exchange(0, raw_ptr, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Some(InFlightTextureGuard {
                    set: Arc::clone(self),
                    slot: idx,
                });
            }
        }
        tracing::debug!(
            "[d3d11] InFlightTextureSet {} 槽全满，跳过本次登记以避免阻塞",
            Self::CAPACITY
        );
        None
    }

    /// 查询该纹理指针当前是否正被任意编码器异步读取（无锁 O(CAPACITY)）。
    #[inline]
    pub fn contains(&self, raw_ptr: usize) -> bool {
        if raw_ptr == 0 {
            return false;
        }
        self.slots
            .iter()
            .any(|slot| slot.load(Ordering::Acquire) == raw_ptr)
    }

    /// 当前已登记在途的纹理槽位数（诊断与单测用）。
    pub fn active_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|slot| slot.load(Ordering::Acquire) != 0)
            .count()
    }
}

impl Default for InFlightTextureSet {
    fn default() -> Self {
        Self::new()
    }
}

/// 单次在途纹理登记的 RAII 守卫：离开作用域时自动归还槽位，防止异常路径泄漏。
pub struct InFlightTextureGuard {
    set: Arc<InFlightTextureSet>,
    slot: usize,
}

impl Drop for InFlightTextureGuard {
    fn drop(&mut self) {
        self.set.slots[self.slot].store(0, Ordering::Release);
    }
}

/// 设备创建标志。
///
/// `VIDEO_SUPPORT` 是显卡视频解码的前提：不带它，`ID3D11VideoContext::DecoderBeginFrame` 用不了，
/// Media Foundation 的解码 MFT 绑了设备也只会退回 CPU 解码、再把结果拷进显卡纹理——表面
/// 「认 D3D11」，实际没走显卡（实测：HEVC 解码 CPU 时间接近墙钟、显卡解码单元占用率 0%）。
fn device_flags() -> D3D11_CREATE_DEVICE_FLAG {
    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT
}

/// D3D11 设备类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    /// 硬件设备（默认）。
    Hardware,
    /// WARP 软件光栅化设备（无 GPU / 远程会话兜底）。
    Warp,
}

/// 进程级共享 D3D11 设备单例。
///
/// `device` 与 `context` 构造完成后不可变，且在构造期已强制开启
/// `ID3D11Multithread::SetMultithreadProtected(true)`，因此热路径零 Mutex 争抢；
/// 需要跨多次调用保持 immediate context 3D 管线状态一致的场景（如着色器渲染/色转）
/// 使用 [`SharedDevice::lock_render`] 串行化。
pub struct SharedDevice {
    kind: DeviceKind,
    adapter_info: AdapterInfo,
    /// 构造期按当前适配器独立查询的 `DXGI_FEATURE_PRESENT_ALLOW_TEARING` 能力（热路径零锁）。
    allow_tearing: bool,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// immediate context 3D 管线状态互斥锁，防止多窗口渲染与着色器色转并发覆盖 RTV/视口。
    render_lock: Mutex<()>,
    /// 无锁在途编码纹理登记表（采集选槽与 2-deep 异步编码器协同防覆写）。
    in_flight_textures: Arc<InFlightTextureSet>,
}

// SAFETY: D3D11 设备与上下文在 `finalize_device` 中已强制开启
// `ID3D11Multithread::SetMultithreadProtected(true)`，支持多线程安全调用与 COM AddRef/Release；
// `device` 与 `context` 字段构造后不可变。
unsafe impl Send for SharedDevice {}
unsafe impl Sync for SharedDevice {}

static SHARED_DEVICE: OnceLock<std::result::Result<Arc<SharedDevice>, String>> = OnceLock::new();

impl SharedDevice {
    /// 获取或创建进程级主显示设备单例。硬件设备创建失败时回落 WARP。
    pub fn get() -> std::result::Result<Arc<SharedDevice>, String> {
        if let Some(result) = SHARED_DEVICE.get() {
            return result.as_ref().map(Arc::clone).map_err(|e| e.clone());
        }
        let created = Self::create().map(Arc::new);
        match SHARED_DEVICE.set(created.clone()) {
            Ok(()) => created.as_ref().map(Arc::clone).map_err(|e| e.clone()),
            Err(_) => SHARED_DEVICE
                .get()
                .expect("OnceLock 已被并发初始化")
                .as_ref()
                .map(Arc::clone)
                .map_err(|e| e.clone()),
        }
    }

    /// 按适配器 `LUID` 从弱引用设备池获取（或创建）硬件 `SharedDevice`。
    pub fn for_luid(luid: u64) -> std::result::Result<Arc<SharedDevice>, String> {
        crate::pool::get_or_create_for_luid(luid)
    }

    /// 获取当前被控端编码设备（若存在活跃锁定会话则优先返回锁定设备，防中途切卡跨设备）。
    pub fn for_encode() -> std::result::Result<Arc<SharedDevice>, String> {
        crate::pool::active_encode_device()
    }

    /// 按最新编码显卡配置获取设备（跳过活跃锁定槽，供新会话起点与能力探测使用）。
    pub fn for_encode_unpinned() -> std::result::Result<Arc<SharedDevice>, String> {
        crate::pool::unpinned_encode_device()
    }

    /// 获取当前控制端解码与渲染设备（若存在活跃锁定会话则优先返回锁定设备，防 `codec_swap` 跨卡）。
    pub fn for_decode() -> std::result::Result<Arc<SharedDevice>, String> {
        crate::pool::active_decode_device()
    }

    /// 按最新解码显卡配置获取设备（跳过活跃锁定槽，供新会话起点与能力探测使用）。
    pub fn for_decode_unpinned() -> std::result::Result<Arc<SharedDevice>, String> {
        crate::pool::unpinned_decode_device()
    }

    /// 按指定 `LUID` 创建独立的 `SharedDevice`（供弱引用设备池调用）。
    pub(crate) fn create_on_luid(luid: u64) -> std::result::Result<Arc<SharedDevice>, String> {
        if luid == 0 {
            return Err("适配器 LUID 为 0，无法创建共享设备".to_string());
        }
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.map_err(|e| format!("CreateDXGIFactory1 失败：{e}"))?;
        let mut idx = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
            idx += 1;
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            let adapter_luid = ((desc.AdapterLuid.HighPart as u32 as u64) << 32)
                | (desc.AdapterLuid.LowPart as u64);
            if adapter_luid != luid {
                continue;
            }
            if !crate::adapter_filter::is_hardware_render_adapter(&desc) {
                continue;
            }
            let (device, context) = Self::try_create_on_adapter(&adapter)?;
            return Self::finalize_device(DeviceKind::Hardware, device, context).map(Arc::new);
        }
        Err(format!("未找到 LUID 为 0x{luid:016x} 的硬件 D3D11 适配器"))
    }

    /// 在指定厂商（`VENDOR_NVIDIA` / `VENDOR_INTEL` / `VENDOR_AMD`）的首个硬件适配器上创建独立 D3D11 设备。
    ///
    /// 仅供诊断 CLI 在双显卡笔记本（Optimus 等）上显式压测副卡编码器（如主屏接 Intel 核显、
    /// 副卡为 RTX 独显时的 `--encoder nvenc` 实机基准）使用；不影响生产主屏零拷贝共享设备单例。
    pub fn create_for_vendor(vendor_id: u32) -> std::result::Result<Arc<SharedDevice>, String> {
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.map_err(|e| format!("CreateDXGIFactory1 失败：{e}"))?;
        let mut idx = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
            idx += 1;
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            if desc.VendorId != vendor_id {
                continue;
            }
            if !crate::adapter_filter::is_hardware_render_adapter(&desc) {
                continue;
            }
            let (device, context) = Self::try_create_on_adapter(&adapter)?;
            return Self::finalize_device(DeviceKind::Hardware, device, context).map(Arc::new);
        }
        Err(format!("未找到厂商 0x{vendor_id:04x} 的硬件 D3D11 适配器"))
    }

    fn create() -> std::result::Result<SharedDevice, String> {
        let mut last_err = String::from("未执行任何创建尝试");
        // 优先绑定承载主显示输出的硬件适配器，确保双显卡笔记本采集/色转/编码落在同一 GPU LUID。
        if let Some(primary) = Self::find_primary_hardware_adapter() {
            match Self::try_create_on_adapter(&primary) {
                Ok((device, context)) => {
                    return Self::finalize_device(DeviceKind::Hardware, device, context);
                }
                Err(err) => last_err = format!("主显示硬件适配器创建失败：{err}"),
            }
        }
        let attempts: [(
            DeviceKind,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE,
        ); 2] = [
            (DeviceKind::Hardware, D3D_DRIVER_TYPE_HARDWARE),
            (DeviceKind::Warp, D3D_DRIVER_TYPE_WARP),
        ];
        for (kind, driver_type) in attempts {
            match Self::try_create_driver(driver_type) {
                Ok((device, context)) => {
                    return Self::finalize_device(kind, device, context);
                }
                Err(err) => last_err = format!("{kind:?} 设备创建失败：{err}"),
            }
        }
        Err(last_err)
    }

    fn finalize_device(
        kind: DeviceKind,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
    ) -> std::result::Result<SharedDevice, String> {
        let mt: ID3D11Multithread = device.cast().map_err(|e| e.to_string())?;
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
        let adapter_info = Self::query_adapter_info(&device).unwrap_or_default();
        let allow_tearing = Self::query_allow_tearing(&device);
        Ok(SharedDevice {
            kind,
            adapter_info,
            allow_tearing,
            device,
            context,
            render_lock: Mutex::new(()),
            in_flight_textures: Arc::new(InFlightTextureSet::new()),
        })
    }

    fn query_allow_tearing(device: &ID3D11Device) -> bool {
        let Ok(dxgi) = device.cast::<IDXGIDevice>() else {
            return false;
        };
        let Ok(adapter) = (unsafe { dxgi.GetAdapter() }) else {
            return false;
        };
        let Ok(factory) = (unsafe { adapter.GetParent::<IDXGIFactory5>() }) else {
            return false;
        };
        let mut allow: BOOL = FALSE;
        let ok = unsafe {
            factory.CheckFeatureSupport(
                DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                (&mut allow as *mut BOOL).cast(),
                std::mem::size_of::<BOOL>() as u32,
            )
        }
        .is_ok();
        ok && allow.as_bool()
    }

    fn find_primary_hardware_adapter() -> Option<IDXGIAdapter1> {
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
        let mut first_hw: Option<IDXGIAdapter1> = None;
        let mut idx = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
            idx += 1;
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            if !crate::adapter_filter::is_hardware_render_adapter(&desc) {
                continue;
            }
            if unsafe { adapter.EnumOutputs(0) }.is_ok() {
                return Some(adapter);
            }
            if first_hw.is_none() {
                first_hw = Some(adapter);
            }
        }
        first_hw
    }

    fn try_create_on_adapter(
        adapter: &IDXGIAdapter1,
    ) -> std::result::Result<(ID3D11Device, ID3D11DeviceContext), String> {
        let mut device = None;
        let mut context = None;
        let hr = unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                windows::Win32::Foundation::HMODULE::default(),
                device_flags(),
                Some(&[
                    windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0,
                    windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_10_0,
                ]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        hr.map_err(|err| format!("{err:?}"))?;
        let device = device.ok_or_else(|| "D3D11CreateDevice 未返回设备".to_string())?;
        let context = context.ok_or_else(|| "D3D11CreateDevice 未返回上下文".to_string())?;
        Ok((device, context))
    }

    fn query_adapter_info(device: &ID3D11Device) -> Option<AdapterInfo> {
        let dxgi_device: IDXGIDevice = device.cast().ok()?;
        let adapter = unsafe { dxgi_device.GetAdapter() }.ok()?;
        let adapter1: IDXGIAdapter1 = adapter.cast().ok()?;
        let desc: DXGI_ADAPTER_DESC1 = unsafe { adapter1.GetDesc1() }.ok()?;
        let end = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        let description = String::from_utf16_lossy(&desc.Description[..end]);
        let luid =
            ((desc.AdapterLuid.HighPart as u32 as u64) << 32) | (desc.AdapterLuid.LowPart as u64);
        let driver_version = unsafe { adapter1.CheckInterfaceSupport(&IDXGIDevice::IID) }
            .ok()
            .map(|v| v as u64);
        Some(AdapterInfo {
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            sub_sys_id: desc.SubSysId,
            revision: desc.Revision,
            luid,
            description,
            driver_version,
            dedicated_video_memory_bytes: desc.DedicatedVideoMemory as u64,
        })
    }

    fn try_create_driver(
        driver_type: windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE,
    ) -> std::result::Result<(ID3D11Device, ID3D11DeviceContext), String> {
        let mut device = None;
        let mut context = None;
        let hr = unsafe {
            D3D11CreateDevice(
                None,
                driver_type,
                windows::Win32::Foundation::HMODULE::default(),
                device_flags(),
                Some(&[
                    windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0,
                    windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_10_0,
                ]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        hr.map_err(|err| format!("{err:?}"))?;
        let device = device.ok_or_else(|| "D3D11CreateDevice 未返回设备".to_string())?;
        let context = context.ok_or_else(|| "D3D11CreateDevice 未返回上下文".to_string())?;
        Ok((device, context))
    }

    /// 设备类别。
    pub fn kind(&self) -> DeviceKind {
        self.kind
    }

    /// 所绑定 GPU 适配器的厂商/LUID/名称信息（热路径无锁只读）。
    pub fn adapter_info(&self) -> &AdapterInfo {
        &self.adapter_info
    }

    /// 该设备所在适配器与 DXGI 工厂是否支持 `DXGI_FEATURE_PRESENT_ALLOW_TEARING`（构造期缓存，热路径零锁）。
    pub fn allow_tearing(&self) -> bool {
        self.allow_tearing
    }

    /// 无锁在途编码纹理登记表（供采集选槽与 2-deep 异步编码器协同防覆写）。
    pub fn in_flight_textures(&self) -> &Arc<InFlightTextureSet> {
        &self.in_flight_textures
    }

    /// 设备 COM 引用（无锁 Clone，线程安全）。
    pub fn device(&self) -> ID3D11Device {
        self.device.clone()
    }

    /// 上下文 COM 引用（无锁 Clone，线程安全）。
    pub fn context(&self) -> ID3D11DeviceContext {
        self.context.clone()
    }

    /// 获取渲染管线互斥锁，确保多窗口线程不会并发修改 immediate context 全局状态。
    pub fn lock_render(&self) -> std::sync::MutexGuard<'_, ()> {
        self.render_lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 在共享设备所在的适配器上再开一个独立的 D3D11 设备（同样带多线程保护）。
    ///
    /// 它与共享设备各走各的上下文锁、各自的命令队列，只给需要**阻塞等待**的子系统用
    /// （典型：DXGI 桌面复制的 `AcquireNextFrame`）。那种等待若发生在共享设备上，会把同设备上
    /// 其它线程的 D3D11 调用一并卡住——硬件编码器 MFT 的线程首当其冲。
    /// 两个设备之间传纹理用 [`SharedDevice::open_shared_texture`]。
    pub fn open_isolated_device(&self) -> std::result::Result<ID3D11Device, String> {
        let dxgi_device: windows::Win32::Graphics::Dxgi::IDXGIDevice =
            self.device().cast().map_err(|e| e.to_string())?;
        let adapter = unsafe { dxgi_device.GetAdapter() }
            .map_err(|e| format!("取共享设备的适配器失败：{e}"))?;
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                &adapter,
                windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
                windows::Win32::Foundation::HMODULE::default(),
                device_flags(),
                Some(&[
                    windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0,
                    windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_10_0,
                ]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|e| format!("独立设备创建失败：{e}"))?;
        let device = device.ok_or_else(|| "D3D11CreateDevice 未返回设备".to_string())?;
        drop(context);
        if let Ok(multithread) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = multithread.SetMultithreadProtected(true);
            }
        }
        Ok(device)
    }

    /// 在共享设备上打开别的设备共享出来的纹理（对方以 `D3D11_RESOURCE_MISC_SHARED` 创建）。
    ///
    /// 共享纹理没有隐式的跨设备同步：读之前要确认对方已经写完（由调用方保证）。
    pub fn open_shared_texture(
        &self,
        handle: windows::Win32::Foundation::HANDLE,
    ) -> std::result::Result<ID3D11Texture2D, String> {
        let mut texture = None;
        unsafe { self.device().OpenSharedResource(handle, &mut texture) }
            .map_err(|e| format!("打开共享纹理失败：{e}"))?;
        texture.ok_or_else(|| "OpenSharedResource 未返回纹理".to_string())
    }

    /// 在共享设备上通过现代 NT 共享句柄打开跨进程纹理（对方以 `SHARED | SHARED_NTHANDLE` 创建）。
    ///
    /// 调用方在拿到返回的 `ID3D11Texture2D`（或出错）后应立即 `CloseHandle(handle)`，避免内核句柄泄漏。
    pub fn open_shared_nt_texture(
        &self,
        handle: windows::Win32::Foundation::HANDLE,
    ) -> std::result::Result<ID3D11Texture2D, String> {
        if handle.is_invalid() {
            return Err("无效的共享 NT 纹理句柄".to_string());
        }
        let device1: ID3D11Device1 = self
            .device()
            .cast()
            .map_err(|e| format!("查询 ID3D11Device1 失败：{e}"))?;
        unsafe { device1.OpenSharedResource1(handle) }
            .map_err(|e| format!("OpenSharedResource1 打开共享 NT 纹理失败：{e}"))
    }

    /// 在共享设备上创建一张 NV12 纹理（解码输出落地 / 采集色彩转换输出 / 编码输入载体）。
    pub fn create_nv12_texture(
        &self,
        width: u32,
        height: u32,
    ) -> std::result::Result<ID3D11Texture2D, String> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            // VideoProcessorBlt 的输出视图要求 RENDER_TARGET；渲染 / 编码器读取要求 SHADER_RESOURCE
            BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(|err| format!("创建 NV12 纹理失败：{err:?}"))?;
        texture.ok_or_else(|| "CreateTexture2D 未返回纹理".to_string())
    }

    /// 在共享设备上创建一张带初始 NV12 像素数据的纹理（用于原厂编码器真机探测与诊断 CLI）。
    ///
    /// - `width` 与 `height` 必须为非零偶数；
    /// - `nv12_bytes` 长度须精确等于 `width * height * 3 / 2`（连续 Y 平面 + 交错 UV 平面）；
    /// - 创建后主动 `Flush()` 立即上下文，确保跨引擎（NVENC/VPL/AMF）可见。
    pub fn create_nv12_texture_with_data(
        &self,
        width: u32,
        height: u32,
        nv12_bytes: &[u8],
    ) -> std::result::Result<ID3D11Texture2D, String> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(format!(
                "NV12 纹理尺寸必须为非零偶数，收到 {width}x{height}"
            ));
        }
        let expected_len = (width as usize)
            .checked_mul(height as usize)
            .and_then(|v| v.checked_mul(3))
            .map(|v| v / 2)
            .ok_or_else(|| format!("NV12 纹理尺寸溢出：{width}x{height}"))?;
        if nv12_bytes.len() != expected_len {
            return Err(format!(
                "NV12 缓冲长度不匹配：期望 {expected_len} 字节，收到 {}",
                nv12_bytes.len()
            ));
        }
        let texture = self.create_nv12_texture(width, height)?;
        let resource: ID3D11Resource = texture
            .cast()
            .map_err(|err| format!("NV12 纹理转 ID3D11Resource 失败：{err:?}"))?;
        unsafe {
            self.context.UpdateSubresource(
                &resource,
                0,
                None,
                nv12_bytes.as_ptr().cast(),
                width,
                0,
            );
            self.context.Flush();
        }
        Ok(texture)
    }

    /// 显卡经 DXVA 支持的硬件视频解码档（`D3D11_DECODER_PROFILE_*`，只要能输出 NV12 的）。
    ///
    /// Media Foundation 的解码 MFT 走的就是这些档。注册表里它们多半标成「软件」（微软自家
    /// 的解码器都这样），所以「本机能不能硬解某种码流」要问显卡，不能看 MFT 的标记。
    /// WARP 软件设备没有视频解码接口，返回空。
    pub fn video_decoder_profiles(&self) -> Vec<GUID> {
        let Ok(video) = self.device().cast::<ID3D11VideoDevice>() else {
            return Vec::new();
        };
        let count = unsafe { video.GetVideoDecoderProfileCount() };
        (0..count)
            .filter_map(|index| unsafe { video.GetVideoDecoderProfile(index) }.ok())
            .filter(|profile| {
                unsafe { video.CheckVideoDecoderFormat(profile, DXGI_FORMAT_NV12) }
                    .is_ok_and(|supported| supported.as_bool())
            })
            .collect()
    }

    /// 显卡能不能按 `profile` 在 `width × height` 下建出硬件视频解码器：真建一个、马上放掉。
    ///
    /// 只枚举到解码档不够——老显卡的 H.264 硬解可能只到 1080p，再大解码器配得起来、
    /// 实际却退回 CPU。显存紧张这类临时原因也会让这一下失败，调用方据此按阶梯往下试。
    pub fn can_create_video_decoder(&self, profile: &GUID, width: u32, height: u32) -> bool {
        let Ok(video) = self.device().cast::<ID3D11VideoDevice>() else {
            return false;
        };
        let desc = D3D11_VIDEO_DECODER_DESC {
            Guid: *profile,
            SampleWidth: width,
            SampleHeight: height,
            OutputFormat: DXGI_FORMAT_NV12,
        };
        unsafe {
            let Ok(configs) = video.GetVideoDecoderConfigCount(&desc) else {
                return false;
            };
            // 第一种配置建得出来就算；驱动偶尔对个别配置挑剔，多试两种
            (0..configs.min(3)).any(|index| {
                let mut config = D3D11_VIDEO_DECODER_CONFIG::default();
                video
                    .GetVideoDecoderConfig(&desc, index, &mut config)
                    .is_ok()
                    && video.CreateVideoDecoder(&desc, &config).is_ok()
            })
        }
    }
}

/// 按给定适配器 `LUID` 创建带视频处理能力的独立 D3D11 设备（跨卡采集在显示器所属 GPU 做 CSC 时使用）。
///
/// 优先带 `D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT` 创建；若驱动不支持
/// `VIDEO_SUPPORT` 则回退仅 `BGRA_SUPPORT`，并通过返回值第 3 项 `video_supported` 告知调用方切换着色器 CSC。
pub fn open_isolated_device_by_luid_with_video(
    luid: u64,
) -> std::result::Result<(ID3D11Device, ID3D11DeviceContext, bool), String> {
    if luid == 0 {
        return Err("适配器 LUID 为 0，无法匹配设备".to_string());
    }
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.map_err(|e| format!("CreateDXGIFactory1 失败：{e}"))?;
    let mut idx = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
        idx += 1;
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        let adapter_luid =
            ((desc.AdapterLuid.HighPart as u32 as u64) << 32) | (desc.AdapterLuid.LowPart as u64);
        if adapter_luid != luid {
            continue;
        }
        let attempts = [
            (
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                true,
            ),
            (D3D11_CREATE_DEVICE_BGRA_SUPPORT, false),
        ];
        let mut last_err = String::from("未执行任何创建尝试");
        for (flags, video_supported) in attempts {
            let mut device = None;
            let mut context = None;
            let hr = unsafe {
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    windows::Win32::Foundation::HMODULE::default(),
                    flags,
                    Some(&[
                        windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0,
                        windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_10_0,
                    ]),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            };
            match hr {
                Ok(()) => {
                    let device =
                        device.ok_or_else(|| "D3D11CreateDevice 未返回设备".to_string())?;
                    let context =
                        context.ok_or_else(|| "D3D11CreateDevice 未返回上下文".to_string())?;
                    if let Ok(multithread) = device.cast::<ID3D11Multithread>() {
                        unsafe {
                            let _ = multithread.SetMultithreadProtected(true);
                        }
                    }
                    return Ok((device, context, video_supported));
                }
                Err(e) => {
                    last_err = format!("按 LUID 0x{luid:016x} 创建独立 D3D11 设备失败：{e}");
                }
            }
        }
        return Err(last_err);
    }
    Err(format!("未找到 LUID 为 0x{luid:016x} 的 DXGI 适配器"))
}

/// 按给定适配器 `LUID`（打包为 `(HighPart << 32) | LowPart`）创建独立的 D3D11 设备与上下文。
///
/// 主要供跨进程桌面辅助器（`desktop-helper`）在与客户端相同的 GPU 适配器上建立零拷贝共享纹理；
/// 自动启用 `ID3D11Multithread::SetMultithreadProtected(true)`。
pub fn open_isolated_device_by_luid(
    luid: u64,
) -> std::result::Result<(ID3D11Device, ID3D11DeviceContext), String> {
    if luid == 0 {
        return Err("适配器 LUID 为 0，无法匹配设备".to_string());
    }
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.map_err(|e| format!("CreateDXGIFactory1 失败：{e}"))?;
    let mut idx = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
        idx += 1;
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        let adapter_luid =
            ((desc.AdapterLuid.HighPart as u32 as u64) << 32) | (desc.AdapterLuid.LowPart as u64);
        if adapter_luid != luid {
            continue;
        }
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[
                    windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0,
                    windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_10_0,
                ]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|e| format!("按 LUID 0x{luid:016x} 创建独立 D3D11 设备失败：{e}"))?;
        let device = device.ok_or_else(|| "D3D11CreateDevice 未返回设备".to_string())?;
        let context = context.ok_or_else(|| "D3D11CreateDevice 未返回上下文".to_string())?;
        if let Ok(multithread) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = multithread.SetMultithreadProtected(true);
            }
        }
        return Ok((device, context));
    }
    Err(format!("未找到 LUID 为 0x{luid:016x} 的 DXGI 适配器"))
}

/// 在指定 D3D11 设备上创建 `D3D11_QUERY_EVENT` 同步查询对象。
pub fn create_event_query(device: &ID3D11Device) -> std::result::Result<ID3D11Query, String> {
    let desc = D3D11_QUERY_DESC {
        Query: D3D11_QUERY_EVENT,
        MiscFlags: 0,
    };
    let mut query = None;
    unsafe { device.CreateQuery(&desc, Some(&mut query)) }
        .map_err(|e| format!("创建 D3D11_QUERY_EVENT 失败：{e}"))?;
    query.ok_or_else(|| "CreateQuery 未返回查询对象".to_string())
}

/// 阻塞等待 `D3D11_QUERY_EVENT` 完成（显式传入 4 字节 `BOOL` 缓冲区避开 `windows 0.58` `S_FALSE` 陷阱）。
///
/// - `Ok(())` 且 `done != 0`：`S_OK`，GPU 命令队列已执行到 `End(query)` 点；
/// - `Ok(())` 且 `done == 0`：`S_FALSE`，尚未完成，继续短自旋/让出直至超过 `timeout`；
/// - `Err(e)`（例如 TDR `DXGI_ERROR_DEVICE_REMOVED`）：立即返回错误，绝不死循环。
pub fn wait_gpu_query(
    context: &ID3D11DeviceContext,
    query: &ID3D11Query,
    timeout: Duration,
) -> std::result::Result<(), String> {
    let start = Instant::now();
    let mut spins = 0u32;
    loop {
        let mut done: u32 = 0;
        let res = unsafe {
            context.GetData(
                query,
                Some((&mut done as *mut u32).cast::<std::ffi::c_void>()),
                std::mem::size_of::<u32>() as u32,
                0,
            )
        };
        match res {
            Ok(()) if done != 0 => return Ok(()),
            Ok(()) => {}
            Err(err) => return Err(format!("等待 D3D11 GPU Query 失败：{err}")),
        }
        if start.elapsed() >= timeout {
            return Err(format!(
                "等待 D3D11 GPU Query 超时（{} ms）",
                timeout.as_millis()
            ));
        }
        if spins < 32 {
            spins += 1;
            std::hint::spin_loop();
        } else {
            std::thread::sleep(Duration::from_micros(500));
        }
    }
}

/// 诊断：设备移除原因（占位枚举，M3 完善）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceRemovedReason {
    /// 驱动超时检测与恢复（TDR）。
    Hung,
    /// 设备被物理移除/驱动重置。
    Removed,
    /// 驱动升级导致设备重建。
    DriverUpgrade,
    /// 未知原因。
    Unknown,
}

#[cfg(test)]
#[path = "interop_tests.rs"]
mod interop_tests;

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
