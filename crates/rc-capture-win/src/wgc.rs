//! Windows Graphics Capture（WGC）按 HWND 窗口采集后端。
//!
//! 独立采集设备上运行 `Direct3D11CaptureFramePool::CreateFreeThreaded`，
//! 经跨设备共享纹理与 `SharedDevice` 上的视频处理器转成 BT.709 NV12 零拷贝交付编码器。

#![allow(unsafe_code)] // WGC WinRT / D3D11 FFI 边界

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use rc_capture::{
    CaptureBackend, CaptureDiagCounters, CapturedFrame, DisplayInfo, FrameTexture,
    InvalidationReason,
};
use rc_d3d11::SharedDevice;
use rc_types::{DisplayId, Error, Resolution, Result};
use windows::core::{IInspectable, Interface};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Query, ID3D11Resource, ID3D11Texture2D,
    ID3D11VideoContext1, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_QUERY_DESC,
    D3D11_QUERY_EVENT, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsWindow};

use crate::dxgi::{
    blt_to, create_converter, texture_size, Nv12Ring, Relay, VideoConverter, NV12_RING,
};
use crate::{WindowCaptureConfigWin, WindowContentInsetRect};

/// 按最大长边等比钳制窗口采集输出分辨率，对齐 NV12 所需的偶数宽高。
pub fn clamp_window_output_size(width: u32, height: u32, max_long_edge: u32) -> (u32, u32) {
    let w = width.max(2);
    let h = height.max(2);
    let max_edge = max_long_edge.max(2);
    let long = w.max(h);
    let (sw, sh) = if long > max_edge {
        let scale = max_edge as f64 / long as f64;
        (
            (w as f64 * scale).round() as u32,
            (h as f64 * scale).round() as u32,
        )
    } else {
        (w, h)
    };
    ((sw & !1).max(2), (sh & !1).max(2))
}

fn hwnd_from_id(window_id: u32) -> HWND {
    HWND(window_id as usize as *mut core::ffi::c_void)
}

fn window_initial_size(hwnd: HWND) -> (u32, u32) {
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok() {
        let w = (rect.right - rect.left).max(2) as u32;
        let h = (rect.bottom - rect.top).max(2) as u32;
        (w, h)
    } else {
        (640, 480)
    }
}

fn window_dpi_scale(hwnd: HWND) -> f32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 {
        1.0
    } else {
        dpi as f32 / 96.0
    }
}

/// 计算窗口相对外框矩形的 DWM 不可见阴影裁剪逻辑内容区（无隐形边框时返回全零以清除裁剪）。
fn compute_dwm_content_inset(hwnd: HWND, dpi_scale: f32) -> WindowContentInsetRect {
    let mut win_rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_err() {
        return WindowContentInsetRect::default();
    }
    let mut ext_rect = RECT::default();
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut ext_rect).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if hr.is_err() {
        return WindowContentInsetRect::default();
    }
    let left_px = (ext_rect.left - win_rect.left).max(0);
    let top_px = (ext_rect.top - win_rect.top).max(0);
    let right_px = (win_rect.right - ext_rect.right).max(0);
    let bottom_px = (win_rect.bottom - ext_rect.bottom).max(0);
    let content_w_px = (ext_rect.right - ext_rect.left).max(0);
    let content_h_px = (ext_rect.bottom - ext_rect.top).max(0);
    if content_w_px < 2
        || content_h_px < 2
        || (left_px == 0 && top_px == 0 && right_px == 0 && bottom_px == 0)
    {
        return WindowContentInsetRect::default();
    }
    let scale = dpi_scale.max(0.5);
    WindowContentInsetRect {
        x: left_px as f32 / scale,
        y: top_px as f32 / scale,
        width: content_w_px as f32 / scale,
        height: content_h_px as f32 / scale,
    }
}

/// WGC 按 HWND 单窗口采集后端。
pub struct WgcWindowBackend {
    cfg: WindowCaptureConfigWin,
    hwnd: HWND,
    display: DisplayInfo,
    iso_device: ID3D11Device,
    iso_context: ID3D11DeviceContext,
    d3d_device: IDirect3DDevice,
    done_query: ID3D11Query,
    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: (u32, u32),
    pool_buffer_count: i32,
    last_reported_inset: Option<WindowContentInsetRect>,
    /// 分辨率切换上报 `ResolutionChanged` 前暂存在 `relay` 中的新尺寸首帧元数据（防静屏缩放丢帧）。
    pending_resized_frame: Option<(u32, u32, u32, u32, f32)>,
    closed: Arc<AtomicBool>,
    frame_wake: Arc<(Mutex<u64>, Condvar)>,
    last_wake_seq: u64,
    relay: Option<Relay>,
    bgra_copy: Option<ID3D11Texture2D>,
    nv12_ring: Option<Nv12Ring>,
    converter: Option<VideoConverter>,
    converter_sizes: ((u32, u32), (u32, u32)),
    invalidation: Option<InvalidationReason>,
    seq: u64,
    diag: Arc<CaptureDiagCounters>,
    encode_device: Arc<SharedDevice>,
    _encode_pin: rc_d3d11::EncodeDevicePinGuard,
}

unsafe impl Send for WgcWindowBackend {}

impl WgcWindowBackend {
    /// 为目标 `window_id`（HWND）建立 WGC 自由线程帧池并开始采集。
    pub fn new(cfg: WindowCaptureConfigWin) -> Result<Self> {
        let hwnd = hwnd_from_id(cfg.window_id);
        if cfg.window_id == 0 || !unsafe { IsWindow(hwnd) }.as_bool() {
            return Err(InvalidationReason::WindowClosed
                .to_capture_error(format!("目标窗口 {} 不存在或已关闭", cfg.window_id)));
        }

        let _com = rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded)
            .map_err(Error::InvalidConfig)?;

        let encode_pin = rc_d3d11::pin_encode_device().map_err(Error::InvalidConfig)?;
        let encode_device = Arc::clone(encode_pin.device());
        let iso_device = encode_device
            .open_isolated_device()
            .map_err(Error::InvalidConfig)?;
        let iso_context = unsafe { iso_device.GetImmediateContext() }
            .map_err(|e| Error::InvalidConfig(format!("取 WGC 采集上下文失败：{e}")))?;

        let mut query = None;
        unsafe {
            iso_device.CreateQuery(
                &D3D11_QUERY_DESC {
                    Query: D3D11_QUERY_EVENT,
                    MiscFlags: 0,
                },
                Some(&mut query),
            )
        }
        .map_err(|e| Error::InvalidConfig(format!("创建 WGC 完成查询失败：{e}")))?;
        let done_query = query.ok_or_else(|| Error::InvalidConfig("WGC 查询未返回".into()))?;

        let dxgi_device: IDXGIDevice = iso_device
            .cast()
            .map_err(|e| Error::InvalidConfig(format!("取 DXGI 设备接口失败：{e}")))?;
        let d3d_inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
            .map_err(|e| {
                Error::InvalidConfig(format!("CreateDirect3D11DeviceFromDXGIDevice 失败：{e}"))
            })?;
        let d3d_device: IDirect3DDevice = d3d_inspectable
            .cast()
            .map_err(|e| Error::InvalidConfig(format!("转换 IDirect3DDevice 失败：{e}")))?;

        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| Error::InvalidConfig(format!("取 WGC Interop 工厂失败：{e}")))?;
        let item: GraphicsCaptureItem =
            unsafe { interop.CreateForWindow(hwnd) }.map_err(|e| Error::Capture {
                recoverable: true,
                msg: format!("WGC CreateForWindow({}) 失败：{e}", cfg.window_id),
            })?;

        let item_size = item.Size().unwrap_or_else(|_| {
            let (w, h) = window_initial_size(hwnd);
            SizeInt32 {
                Width: w as i32,
                Height: h as i32,
            }
        });
        let pool_w = item_size.Width.max(2) as u32;
        let pool_h = item_size.Height.max(2) as u32;
        let (out_w, out_h) = clamp_window_output_size(pool_w, pool_h, cfg.max_long_edge);

        let frame_wake = Arc::new((Mutex::new(0u64), Condvar::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let closed_cb = Arc::clone(&closed);
        let closed_wake = Arc::clone(&frame_wake);
        let _ = item.Closed(
            &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                closed_cb.store(true, Ordering::Release);
                let (lock, cv) = &*closed_wake;
                if let Ok(mut seq) = lock.lock() {
                    *seq = seq.wrapping_add(1);
                    cv.notify_all();
                }
                Ok(())
            }),
        );

        let pool_buffer_count = if cfg.is_floating_popover { 1 } else { 2 };
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &d3d_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            pool_buffer_count,
            SizeInt32 {
                Width: pool_w as i32,
                Height: pool_h as i32,
            },
        )
        .map_err(|e| Error::InvalidConfig(format!("创建 WGC 帧池失败：{e}")))?;

        let wake_cb = Arc::clone(&frame_wake);
        let _ = frame_pool.FrameArrived(&TypedEventHandler::<
            Direct3D11CaptureFramePool,
            IInspectable,
        >::new(move |_, _| {
            let (lock, cv) = &*wake_cb;
            if let Ok(mut seq) = lock.lock() {
                *seq = seq.wrapping_add(1);
                cv.notify_one();
            }
            Ok(())
        }));

        let session = frame_pool
            .CreateCaptureSession(&item)
            .map_err(|e| Error::InvalidConfig(format!("创建 WGC 采集会话失败：{e}")))?;
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(false);
        session
            .StartCapture()
            .map_err(|e| Error::InvalidConfig(format!("启动 WGC 采集失败：{e}")))?;

        let initial_scale = window_dpi_scale(hwnd);
        let display = DisplayInfo {
            id: DisplayId(cfg.window_id),
            resolution: Resolution::new(out_w, out_h),
            scale: initial_scale,
            hdr: false,
        };
        let initial_inset = compute_dwm_content_inset(hwnd, initial_scale);
        let last_reported_inset = if let Some(ref cb) = cfg.on_content_inset {
            cb(cfg.window_id, initial_inset);
            Some(initial_inset)
        } else {
            None
        };

        Ok(Self {
            cfg,
            hwnd,
            display,
            iso_device,
            iso_context,
            d3d_device,
            done_query,
            _item: item,
            frame_pool,
            session,
            pool_size: (pool_w, pool_h),
            pool_buffer_count,
            last_reported_inset,
            pending_resized_frame: None,
            closed,
            frame_wake,
            last_wake_seq: 0,
            relay: None,
            bgra_copy: None,
            nv12_ring: None,
            converter: None,
            converter_sizes: ((0, 0), (0, 0)),
            invalidation: None,
            seq: 0,
            diag: Arc::new(CaptureDiagCounters::default()),
            encode_device,
            _encode_pin: encode_pin,
        })
    }

    fn wait_gpu(&self) {
        unsafe {
            self.iso_context.End(&self.done_query);
            self.iso_context.Flush();
            let mut spins = 0u32;
            while self
                .iso_context
                .GetData(&self.done_query, None, 0, 0)
                .is_err()
            {
                if spins < 50 {
                    spins += 1;
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(Duration::from_micros(250));
                }
            }
        }
    }

    fn ensure_relay(&mut self, width: u32, height: u32) -> Result<()> {
        if self
            .relay
            .as_ref()
            .is_some_and(|relay| texture_size(&relay.writer) == (width, height))
        {
            return Ok(());
        }
        self.relay = Some(Relay::new_on(
            &self.iso_device,
            &self.encode_device,
            width,
            height,
        )?);
        Ok(())
    }

    fn ensure_pools(&mut self, in_w: u32, in_h: u32, out_w: u32, out_h: u32) -> Result<()> {
        if self.converter.is_some() && self.converter_sizes == ((in_w, in_h), (out_w, out_h)) {
            return Ok(());
        }
        self.converter = None;
        self.nv12_ring = None;
        self.bgra_copy = None;

        let shared = Arc::clone(&self.encode_device);
        let device = shared.device();
        let mut bgra = None;
        unsafe {
            device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: in_w,
                    Height: in_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                },
                None,
                Some(&mut bgra),
            )
        }
        .map_err(|e| Error::InvalidConfig(format!("创建 WGC BGRA 纹理失败：{e}")))?;
        let bgra = bgra.ok_or_else(|| Error::InvalidConfig("WGC BGRA 纹理未返回".into()))?;

        let nv12_vec = (0..NV12_RING)
            .map(|_| shared.create_nv12_texture(out_w, out_h))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Error::InvalidConfig)?;
        let nv12_arr: [ID3D11Texture2D; NV12_RING] = nv12_vec
            .try_into()
            .map_err(|_| Error::InvalidConfig("WGC NV12 纹理环长度不匹配".into()))?;
        let nv12_ring = Nv12Ring::new(nv12_arr);

        let fps = self.cfg.target_fps.max(1);
        let frame_rate = DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        };
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputWidth: in_w,
            InputHeight: in_h,
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: frame_rate,
            OutputFrameRate: frame_rate,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            OutputWidth: out_w,
            OutputHeight: out_h,
        };
        let context: ID3D11VideoContext1 = shared
            .context()
            .cast()
            .map_err(|e| Error::InvalidConfig(format!("上下文无视频接口：{e}")))?;
        let converter = unsafe {
            create_converter(
                &device,
                &context,
                &bgra,
                nv12_ring.textures(),
                &content_desc,
            )?
        };
        self.bgra_copy = Some(bgra);
        self.nv12_ring = Some(nv12_ring);
        self.converter = Some(converter);
        self.converter_sizes = ((in_w, in_h), (out_w, out_h));
        Ok(())
    }

    fn drain_latest_frame(&mut self) -> Option<windows::Graphics::Capture::Direct3D11CaptureFrame> {
        let mut latest = None;
        while let Ok(frame) = self.frame_pool.TryGetNextFrame() {
            latest = Some(frame);
        }
        latest
    }

    fn deliver_relay_frame(
        &mut self,
        in_w: u32,
        in_h: u32,
        out_w: u32,
        out_h: u32,
    ) -> Result<Option<CapturedFrame>> {
        let Some(relay_reader) = self.relay.as_ref().map(|r| r.reader.clone()) else {
            return Err(Error::InvalidConfig("WGC 中转纹理缺失".into()));
        };
        self.ensure_pools(in_w, in_h, out_w, out_h)?;
        let (Some(converter), Some(bgra)) = (self.converter.as_ref(), self.bgra_copy.as_ref())
        else {
            return Err(Error::InvalidConfig("WGC 视频处理器缺失".into()));
        };
        let shared = Arc::clone(&self.encode_device);
        let Some(ring) = self.nv12_ring.as_mut() else {
            return Err(Error::InvalidConfig("WGC NV12 环缺失".into()));
        };
        let Some((index, guard)) = ring.acquire_free(shared.in_flight_textures()) else {
            return Ok(None);
        };
        crate::dxgi::copy_resource_on(&shared, &relay_reader, bgra)?;
        blt_to(converter, index, None)?;
        // 非阻塞 Flush 建立 3D/VP 队列到独立视频编码引擎的内核跨引擎 fence。
        unsafe {
            shared.context().Flush();
        }

        self.seq += 1;
        let now_us = rc_win32core::host_time_us();
        let origin = self.cfg.clock_origin_us.unwrap_or(0);
        let ts = now_us.saturating_sub(origin.min(now_us)) as u32;
        self.diag.delivered_frames.fetch_add(1, Ordering::Relaxed);
        let raw_ptr = guard.raw_ptr();
        Ok(Some(CapturedFrame {
            texture: FrameTexture::D3D11(raw_ptr),
            timestamp: rc_types::Timestamp(ts),
            dirty: None,
            seq: rc_types::CaptureSeq(self.seq),
            is_repeat: false,
            resource_guard: Some(Arc::new(guard)),
        }))
    }
}

impl Drop for WgcWindowBackend {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

impl CaptureBackend for WgcWindowBackend {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        if self.closed.load(Ordering::Acquire) || !unsafe { IsWindow(self.hwnd) }.as_bool() {
            self.invalidation = Some(InvalidationReason::WindowClosed);
            return Err(InvalidationReason::WindowClosed
                .to_capture_error(format!("目标窗口 {} 已关闭", self.cfg.window_id)));
        }
        if unsafe { IsIconic(self.hwnd) }.as_bool() {
            self.invalidation = Some(InvalidationReason::WindowMinimized);
            return Ok(None);
        }

        let mut latest = self.drain_latest_frame();
        // 若 `rebuild()` 前暂存了新尺寸首帧且当前尚未有更新帧到达，立刻交付该暂存帧（防静屏缩放卡旧帧/黑屏）。
        if latest.is_none() {
            if let Some((in_w, in_h, out_w, out_h, dpi_scale)) = self.pending_resized_frame.take() {
                self.display.resolution = Resolution::new(out_w, out_h);
                self.display.scale = dpi_scale;
                return self.deliver_relay_frame(in_w, in_h, out_w, out_h);
            }
        } else {
            self.pending_resized_frame = None;
        }
        if latest.is_none() && !timeout.is_zero() {
            let (lock, cv) = &*self.frame_wake;
            if let Ok(guard) = lock.lock() {
                if *guard == self.last_wake_seq {
                    let (guard, _) = cv
                        .wait_timeout(guard, timeout)
                        .unwrap_or_else(|e| e.into_inner());
                    self.last_wake_seq = *guard;
                } else {
                    self.last_wake_seq = *guard;
                }
            }
            latest = self.drain_latest_frame();
        }

        if self.closed.load(Ordering::Acquire) || !unsafe { IsWindow(self.hwnd) }.as_bool() {
            self.invalidation = Some(InvalidationReason::WindowClosed);
            return Err(InvalidationReason::WindowClosed
                .to_capture_error(format!("目标窗口 {} 已关闭", self.cfg.window_id)));
        }
        let Some(frame) = latest else {
            return Ok(None);
        };
        self.diag.callbacks_total.fetch_add(1, Ordering::Relaxed);

        let content_size = frame.ContentSize().unwrap_or(SizeInt32 {
            Width: self.pool_size.0 as i32,
            Height: self.pool_size.1 as i32,
        });
        let cw = content_size.Width.max(2) as u32;
        let ch = content_size.Height.max(2) as u32;
        if (cw, ch) != self.pool_size
            && self
                .frame_pool
                .Recreate(
                    &self.d3d_device,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    self.pool_buffer_count,
                    SizeInt32 {
                        Width: cw as i32,
                        Height: ch as i32,
                    },
                )
                .is_ok()
        {
            self.pool_size = (cw, ch);
        }

        let dpi_scale = window_dpi_scale(self.hwnd);
        if let Some(ref cb) = self.cfg.on_content_inset {
            let inset = compute_dwm_content_inset(self.hwnd, dpi_scale);
            if self.last_reported_inset != Some(inset) {
                self.last_reported_inset = Some(inset);
                cb(self.cfg.window_id, inset);
            }
        }

        let surface = frame
            .Surface()
            .map_err(|e| Error::InvalidConfig(format!("取 WGC 帧表面失败：{e}")))?;
        let access: IDirect3DDxgiInterfaceAccess = surface
            .cast()
            .map_err(|e| Error::InvalidConfig(format!("取 WGC DXGI 接口失败：{e}")))?;
        let src_tex: ID3D11Texture2D = unsafe { access.GetInterface() }
            .map_err(|e| Error::InvalidConfig(format!("取 WGC D3D11 纹理失败：{e}")))?;
        let (in_w, in_h) = texture_size(&src_tex);
        if in_w < 2 || in_h < 2 || (in_w, in_h) != (cw, ch) {
            // 跳过 Recreate 前来自旧尺寸帧池的截断/带黑边过渡脏帧
            return Ok(None);
        }

        self.ensure_relay(in_w, in_h)?;
        let Some(relay) = self.relay.as_ref() else {
            return Err(Error::InvalidConfig("WGC 中转纹理缺失".into()));
        };
        let src_res: ID3D11Resource = src_tex
            .cast()
            .map_err(|e| Error::InvalidConfig(format!("WGC 纹理转资源失败：{e}")))?;
        let dst_res: ID3D11Resource = relay
            .writer
            .cast()
            .map_err(|e| Error::InvalidConfig(format!("WGC 中转纹理转资源失败：{e}")))?;
        unsafe { self.iso_context.CopyResource(&dst_res, &src_res) };
        self.wait_gpu();
        // 拷入 relay 后立即释放 WGC 帧槽，避免单槽弹窗帧池（pool_buffer_count == 1）占死
        drop(src_res);
        drop(src_tex);
        drop(access);
        drop(surface);
        drop(frame);

        let (out_w, out_h) = clamp_window_output_size(in_w, in_h, self.cfg.max_long_edge);
        let next_res = Resolution::new(out_w, out_h);
        if next_res != self.display.resolution {
            self.display.resolution = next_res;
            self.display.scale = dpi_scale;
            self.pending_resized_frame = Some((in_w, in_h, out_w, out_h, dpi_scale));
            self.invalidation = Some(InvalidationReason::ResolutionChanged);
            return Err(
                InvalidationReason::ResolutionChanged.to_capture_error(format!(
                    "窗口 {} 分辨率变更为 {}x{}",
                    self.cfg.window_id, out_w, out_h
                )),
            );
        }
        self.display.scale = dpi_scale;

        self.deliver_relay_frame(in_w, in_h, out_w, out_h)
    }

    fn poll_invalidation(&mut self) -> Option<InvalidationReason> {
        if self.closed.load(Ordering::Acquire) || !unsafe { IsWindow(self.hwnd) }.as_bool() {
            self.invalidation = Some(InvalidationReason::WindowClosed);
        } else if unsafe { IsIconic(self.hwnd) }.as_bool() {
            self.invalidation = Some(InvalidationReason::WindowMinimized);
        }
        self.invalidation
    }

    fn rebuild(&mut self) -> Result<()> {
        if self.closed.load(Ordering::Acquire) || !unsafe { IsWindow(self.hwnd) }.as_bool() {
            self.invalidation = Some(InvalidationReason::WindowClosed);
            return Err(InvalidationReason::WindowClosed
                .to_capture_error(format!("目标窗口 {} 已关闭", self.cfg.window_id)));
        }
        if unsafe { IsIconic(self.hwnd) }.as_bool() {
            self.invalidation = Some(InvalidationReason::WindowMinimized);
            return Err(InvalidationReason::WindowMinimized
                .to_capture_error("目标窗口当前处于最小化状态，等待恢复"));
        }
        self.invalidation = None;
        Ok(())
    }

    fn display_info(&self) -> DisplayInfo {
        self.display
    }

    fn is_realtime_source(&self) -> bool {
        true
    }

    fn diag_counters(&self) -> Option<Arc<CaptureDiagCounters>> {
        Some(Arc::clone(&self.diag))
    }

    fn backend_name(&self) -> &'static str {
        "WGC"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_window_output_size_preserves_aspect_and_even_bounds() {
        assert_eq!(clamp_window_output_size(1920, 1080, 2560), (1920, 1080));
        assert_eq!(clamp_window_output_size(3841, 2161, 2560), (2560, 1440));
        assert_eq!(clamp_window_output_size(1, 1, 2560), (2, 2));
        assert_eq!(clamp_window_output_size(1001, 1601, 2560), (1000, 1600));
    }
}
