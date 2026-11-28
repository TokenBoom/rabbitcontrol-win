//! RabbitControl Windows 平台能力总成。
//!
//! 统一将 Windows 原生后端（DXGI/WGC 采集、Media Foundation 编解码、
//! D3D11 渲染、SendInput 输入、WASAPI 音频、Win32 剪贴板与显示器控制）
//! 注册至 rabbitcontrol-core 的抽象提供者槽位。
//!
//! 主程序 / 被控代理 / CLI 入口最早阶段调用 [`register_all`] 即可。
//! 编解码能力（H.264 / HEVC / AV1 各有哪些档）由 [`media_caps`] 真建真试探出来再上报。
//! 各后端共享 [`rc_d3d11::SharedDevice`] 设备与 [`rc_win32core`] 的
//! COM/消息/时钟设施，由本 crate 保证初始化顺序。

#![deny(missing_docs)]
#![forbid(unsafe_code)]

pub mod media_caps;

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_capture::CaptureBackend;
use rc_client_core::platform::{
    ClientPlatformHooks, DisplayModeSessionGuard, HardwareRendererOutput, PlatformDisplayMode,
    PreallocatedRenderSurface,
};
use rc_decode::Decoder;
use rc_encode::Encoder;
use rc_input::InputInjector;
use rc_pipeline::{CodecCapability, PipelineConfig, PlatformMediaProvider};
use rc_render::Renderer;
use rc_types::{Resolution, Result};

struct WinMediaProvider;

impl PlatformMediaProvider for WinMediaProvider {
    fn host_clock_us(&self) -> Option<u64> {
        Some(rc_win32core::host_time_us())
    }

    fn promote_current_thread_qos(&self) {
        rc_win32core::promote_current_thread_qos();
    }

    fn create_capture(
        &self,
        cfg: &PipelineConfig,
    ) -> Result<(Box<dyn CaptureBackend>, &'static str)> {
        let dxgi = rc_capture_win::new_backend(rc_capture_win::DxgiConfig {
            display: 0,
            fps: cfg.fps,
            resolution: Some(cfg.resolution.to_even()),
            origin_us: cfg.clock_origin_us,
        })?;
        Ok((Box::new(dxgi), "dxgi"))
    }

    fn create_encoder(&self, cfg: &PipelineConfig) -> Result<(Box<dyn Encoder>, &'static str)> {
        let enc = rc_encode_mf::MfEncoder::new(rc_pipeline::default_encoder_config(cfg))?;
        Ok((Box::new(enc), "mediafoundation"))
    }

    fn create_decoder(&self, cfg: &PipelineConfig) -> Result<(Box<dyn Decoder>, &'static str)> {
        // H.264 / HEVC / AV1 都按本机实际有的解码 MFT 来（硬件在前、软件兜底）；声明尺寸
        // 取协商出来的画面尺寸——商店的解码扩展认死理，不带尺寸配不起来
        let dec = rc_decode_mf::new_decoder(rc_decode_mf::MfDecoderConfig {
            codec: cfg.codec,
            frame_size: cfg.resolution.to_even(),
            max_resolution: Resolution::new(
                cfg.resolution.width.max(4096),
                cfg.resolution.height.max(4096),
            ),
            // 会话里的解码器按默认线程数跑；单线程只是能力探测时为了量得准
            single_thread: false,
        })?;
        Ok((Box::new(dec), "mediafoundation"))
    }

    /// 建连热路径会调：只读探测好的结果，探测没做完就当不支持（不在这里等探测）。
    fn supports_hevc(&self) -> bool {
        media_caps::supports_hevc()
    }

    /// 只有 core 的后台探测线程会调，在这里真建编码器 / 真编几帧是可以的。
    fn encode_capabilities(&self) -> Vec<CodecCapability> {
        media_caps::probed_or_probe().encode.clone()
    }

    fn decode_capabilities(&self) -> Vec<CodecCapability> {
        media_caps::probed_or_probe().decode.clone()
    }

    fn create_renderer(&self, cfg: &PipelineConfig) -> Result<(Box<dyn Renderer>, &'static str)> {
        let renderer = rc_render_win::D3d11Renderer::new(rc_render_win::D3d11RendererConfig {
            size: (cfg.resolution.width, cfg.resolution.height),
            vsync: false,
            session_start: None,
            cursor_compositing: true,
        })?;
        Ok((Box::new(renderer), "d3d11"))
    }
}

struct WinDisplayModeGuardWrapper(rc_capture_win::DisplayModeGuard);

impl DisplayModeSessionGuard for WinDisplayModeGuardWrapper {
    fn original_resolution(&self) -> Resolution {
        self.0.original_resolution()
    }

    fn switch_to(
        &mut self,
        target_w: u32,
        target_h: u32,
    ) -> std::result::Result<Resolution, String> {
        self.0.switch_to(target_w, target_h)
    }

    fn restore(&mut self) {
        self.0.restore();
    }
}

struct WinClientPlatformHooks;

impl ClientPlatformHooks for WinClientPlatformHooks {
    fn promote_current_thread_qos(&self) {
        rc_win32core::promote_current_thread_qos();
    }

    fn begin_latency_critical_activity(
        &self,
        reason: &str,
        interactive: bool,
    ) -> Option<Box<dyn Any + Send>> {
        rc_win32core::PowerRequest::begin(reason, interactive)
            .ok()
            .map(|r| Box::new(r) as Box<dyn Any + Send>)
    }

    fn main_display_logical_resolution(&self) -> Option<Resolution> {
        rc_capture_win::main_display_logical_resolution()
    }

    fn main_display_backing_resolution(&self) -> Option<Resolution> {
        rc_capture_win::main_display_backing_resolution()
    }

    fn list_main_display_modes(&self) -> Vec<PlatformDisplayMode> {
        rc_capture_win::list_main_display_modes()
            .into_iter()
            .map(|m| PlatformDisplayMode {
                width: m.width,
                height: m.height,
                is_hidpi: m.is_hidpi,
            })
            .collect()
    }

    fn capture_display_mode_guard(&self) -> Option<Box<dyn DisplayModeSessionGuard>> {
        rc_capture_win::DisplayModeGuard::capture_current()
            .map(|g| Box::new(WinDisplayModeGuardWrapper(g)) as Box<dyn DisplayModeSessionGuard>)
    }

    fn capture_wallpaper_jpeg(&self, max_width: u32, max_height: u32) -> Option<Vec<u8>> {
        rc_capture_win::main_display_wallpaper_jpeg(max_width, max_height)
    }

    fn lock_screen_now(&self) -> bool {
        rc_capture_win::lock_screen_now()
    }

    // 被控端「熄屏 / 锁屏就不出帧」的三个钩子（DXGI 桌面复制的出帧前提，见
    // `rc_capture_win::dxgi` 模块文档）：core 在建会话管线前唤醒显示器、
    // 会话中每 250ms 巡检锁屏并告知控制端、熄屏且未锁屏时自动唤醒。
    fn wake_display_if_asleep(&self) -> std::result::Result<Option<Box<dyn Any + Send>>, String> {
        rc_win32core::wake_display_if_asleep(
            "RabbitControl 被控会话唤醒显示器",
            Duration::from_millis(2500),
        )
        .map(|guard| guard.map(|guard| Box::new(guard) as Box<dyn Any + Send>))
    }

    fn is_display_asleep(&self) -> bool {
        rc_win32core::display_is_asleep()
    }

    fn is_screen_locked(&self) -> bool {
        rc_win32core::screen_is_locked()
    }

    fn create_main_display_injector(&self) -> Option<Box<dyn InputInjector>> {
        rc_input_win::InputBridge::for_main_display()
            .ok()
            .map(|b| Box::new(b) as Box<dyn InputInjector>)
    }

    fn create_hardware_renderer(
        &self,
        width: u32,
        height: u32,
        session_start: Instant,
        preallocated: Option<&PreallocatedRenderSurface>,
    ) -> std::result::Result<HardwareRendererOutput, String> {
        let cfg = rc_render_win::D3d11RendererConfig {
            size: (width, height),
            vsync: false,
            session_start: Some(session_start),
            cursor_compositing: true,
        };
        let renderer = match preallocated {
            Some(surface) => rc_render_win::D3d11Renderer::from_raw_panel(surface.raw_ptr(), cfg)
                .map_err(|e| e.to_string())?,
            None => rc_render_win::D3d11Renderer::new(cfg).map_err(|e| e.to_string())?,
        };
        let layer_addr = renderer.surface_ptr();
        Ok(HardwareRendererOutput {
            renderer: Box::new(renderer),
            layer_addr,
            label: "d3d11",
        })
    }

    /// Windows 的系统代理：「Internet 选项 → 连接 → 局域网设置」里手动配置的代理服务器。
    ///
    /// 没开、或只配了自动配置脚本（PAC）时返回 `None`，core 会回退到环境变量。
    fn resolve_system_proxy(&self) -> Option<rc_client_core::proxy::ProxyConfig> {
        let found = rc_win32core::net::system_proxy()?;
        Some(rc_client_core::proxy::ProxyConfig {
            mode: rc_client_core::proxy::ProxyMode::Manual,
            protocol: Some(if found.socks5 {
                rc_client_core::proxy::ProxyProtocol::Socks5
            } else {
                rc_client_core::proxy::ProxyProtocol::Http
            }),
            host: found.host,
            port: found.port,
            ..Default::default()
        })
    }

    /// 本机主网卡 MAC（「远程开机」上报用）。
    ///
    /// 只在用户打开了「允许远程唤醒本机」时才给：用户没开，就不该把硬件地址报给服务端。
    /// core 在建信令客户端时会调一次，所以开关一开、下次重连（或重启）就带上。
    fn primary_mac_address(&self) -> Option<String> {
        let prefs_path = rc_client_core::app_prefs::default_prefs_path();
        if !rc_client_core::app_prefs::load_from_path(&prefs_path).allow_wol {
            return None;
        }
        rc_win32core::net::primary_mac_address()
    }
}

/// 幂等注册全部 Windows 硬件提供者与原生钩子（应在主程序/Agent/CLI 入口最早阶段调用）。
pub fn register_all() {
    let _ = rc_pipeline::register_platform_provider(Arc::new(WinMediaProvider));
    let _ = rc_audio_win::register();
    let _ = rc_clipboard_win::register();
    let _ = rc_client_core::platform::register_platform_hooks(Arc::new(WinClientPlatformHooks));
}
