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

pub mod probe;

use std::sync::{Arc, Mutex, OnceLock};

use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    ID3D11VideoDevice, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_DECODER_CONFIG,
    D3D11_VIDEO_DECODER_DESC,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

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

struct SharedDeviceInner {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

/// 进程级共享 D3D11 设备单例。
pub struct SharedDevice {
    kind: DeviceKind,
    inner: Arc<Mutex<SharedDeviceInner>>,
    /// immediate context 管线状态互斥锁，防止多窗口渲染线程并发覆盖渲染目标/视口。
    render_lock: Mutex<()>,
}

static SHARED_DEVICE: OnceLock<std::result::Result<Arc<SharedDevice>, String>> = OnceLock::new();

impl SharedDevice {
    /// 获取或创建进程级设备单例。硬件设备创建失败时回落 WARP。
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

    fn create() -> std::result::Result<SharedDevice, String> {
        let attempts: [(
            DeviceKind,
            windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE,
        ); 2] = [
            (DeviceKind::Hardware, D3D_DRIVER_TYPE_HARDWARE),
            (DeviceKind::Warp, D3D_DRIVER_TYPE_WARP),
        ];
        let mut last_err = String::from("未执行任何创建尝试");
        for (kind, driver_type) in attempts {
            match Self::try_create_driver(driver_type) {
                Ok((device, context)) => {
                    let mt: ID3D11Multithread = device.cast().map_err(|e| e.to_string())?;
                    unsafe {
                        let _ = mt.SetMultithreadProtected(true);
                        if let Ok(dxgi_dev) =
                            device.cast::<windows::Win32::Graphics::Dxgi::IDXGIDevice1>()
                        {
                            // 将呈现队列上限收敛至 1 帧，避免默认 3 帧排队引入额外显示延迟
                            let _ = dxgi_dev.SetMaximumFrameLatency(1);
                        }
                    }
                    return Ok(Self {
                        kind,
                        inner: Arc::new(Mutex::new(SharedDeviceInner { device, context })),
                        render_lock: Mutex::new(()),
                    });
                }
                Err(err) => last_err = format!("{kind:?} 设备创建失败：{err}"),
            }
        }
        Err(last_err)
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

    /// 设备 COM 引用（Clone，借用安全）。
    pub fn device(&self) -> ID3D11Device {
        self.inner
            .lock()
            .expect("shared device lock")
            .device
            .clone()
    }

    /// 上下文 COM 引用（Clone，借用安全）。
    pub fn context(&self) -> ID3D11DeviceContext {
        self.inner
            .lock()
            .expect("shared device lock")
            .context
            .clone()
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

    /// 在共享设备上创建一张 NV12 纹理（解码输出落地 / 采集色彩转换输出 / 编码输入载体）。
    pub fn create_nv12_texture(
        &self,
        width: u32,
        height: u32,
    ) -> std::result::Result<ID3D11Texture2D, String> {
        let inner = self.inner.lock().expect("shared device lock");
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
        unsafe {
            inner
                .device
                .CreateTexture2D(&desc, None, Some(&mut texture))
        }
        .map_err(|err| format!("创建 NV12 纹理失败：{err:?}"))?;
        texture.ok_or_else(|| "CreateTexture2D 未返回纹理".to_string())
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
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0, D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
        D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
    };

    /// 实机：显卡报哪些硬件解码档、三种主流码流在各级分辨率下建不建得出解码器。
    /// `cargo test -p rc-d3d11 video_decoder_on_this_machine -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn video_decoder_on_this_machine() {
        let shared = SharedDevice::get().expect("D3D11");
        let profiles = shared.video_decoder_profiles();
        let name = |guid: &GUID| {
            [
                ("H.264", &D3D11_DECODER_PROFILE_H264_VLD_NOFGT),
                ("HEVC", &D3D11_DECODER_PROFILE_HEVC_VLD_MAIN),
                ("AV1", &D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0),
            ]
            .into_iter()
            .find(|(_, known)| *known == guid)
            .map(|(name, _)| name)
            .unwrap_or("其它")
        };
        eprintln!(
            "设备 {:?}：{} 个能输出 NV12 的解码档（{}）",
            shared.kind(),
            profiles.len(),
            profiles.iter().map(name).collect::<Vec<_>>().join(" / ")
        );
        for (label, profile) in [
            ("H.264", D3D11_DECODER_PROFILE_H264_VLD_NOFGT),
            ("HEVC", D3D11_DECODER_PROFILE_HEVC_VLD_MAIN),
            ("AV1", D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0),
        ] {
            let ladder: Vec<String> = [
                (5120u32, 2880u32),
                (4096, 2304),
                (3840, 2160),
                (2560, 1440),
                (1920, 1080),
            ]
            .into_iter()
            .map(|(w, h)| {
                format!(
                    "{w}x{h}={}",
                    shared.can_create_video_decoder(&profile, w, h)
                )
            })
            .collect();
            eprintln!("{label}：{}", ladder.join("  "));
        }
    }
}
