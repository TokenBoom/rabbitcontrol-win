//! DXGI Desktop Duplication 采集后端实装（M5a.2）。
//!
//! # 管线
//!
//! ```text
//! [采集专用设备] IDXGIOutput1::DuplicateOutput
//!   → AcquireNextFrame(≤16ms)                     （无变化 → Ok(None)，铁律 2）
//!   → CopyResource 到跨设备中转纹理 → ReleaseFrame → 等本设备 GPU 写完
//! [共享设备]     CopyResource 到自有 BGRA 纹理
//!   → VideoProcessorBlt BGRA → NV12               （BT.709 有限范围，缩放到协商分辨率；
//!                                                   每帧一张纹理环，编码器零拷贝输入；
//!                                                   要画指针时它当第二路输入一起混进去）
//!   → CapturedFrame { texture: FrameTexture::D3D11 }
//! ```
//!
//! # 两个设备
//!
//! 桌面复制放在**独立的 D3D11 设备**上（[`SharedDevice::open_isolated_device`]），帧经共享
//! 纹理中转到全进程共享设备。原因：`AcquireNextFrame` 是阻塞调用，等在共享设备上时会把
//! 同设备上其它线程的 D3D11 调用一并卡住——硬件编码器 MFT 的线程只能趁两次取帧的间隙
//! 推进，单帧编码从 ~3 ms 变成按显示器垂直同步周期（16.7 ms）跳（本机实测）。
//!
//! # 出帧的前提
//!
//! DWM 只在桌面有变化时合成，桌面复制也只在 DWM 合成之后才给帧。两种状态下连首帧
//! 都没有，后端统一按「挂起待重建」处理：
//!
//! - **显示器熄屏**：DWM 停止合成。上层（`host_bridge`）负责点亮显示器；
//! - **锁屏 / UAC 安全桌面**：用户桌面不再上屏。解锁后重建，管线强制 IDR 恢复。
//!
//! 挂起期间 `poll_invalidation` 持续上报、`rebuild` 持续返回可恢复错误，管线因此
//! 把采集线程停靠在 500ms 退避的重试循环里，而不是空转轮询。
//!
//! # 多显示器
//!
//! 后端建在哪个显示器上由 [`DxgiConfig::display`]（显示器 ID）决定：core 在控制端切屏后
//! 重建管线，把目标显示器的 ID 放进 `PipelineConfig.display_id` 交给平台层。可切换的
//! 显示器列表、ID 的规则在 [`crate::displays`]。
//!
//! # 变化区域
//!
//! 桌面复制每一帧都带元数据：相对上一帧，哪些地方重画过（脏矩形）、哪些画面搬了位置
//! （移动矩形）。后端在释放这一帧之前把元数据读出来，经 [`crate::dirty`] 归并后从两个
//! 口子报给 core：[`CapturedFrame::dirty`]（外接矩形，给编码器看变了多少）与
//! [`CaptureBackend::last_dirty_rects`]（逐个矩形，换算到编码输入尺寸）。三种语义
//! （未知 / 全屏、已知、明确零变化）见 [`crate::dirty`] 的模块文档；简单说：拿不准就按
//! 全屏报，报少了比报多了贵。画着指针时，指针挪走的和挪到的两块也算进变化区域。
//!
//! # 指针（控制端的鼠标模式，core v0.2.16）
//!
//! 控制端选「使用被控端鼠标」时 [`DxgiConfig::shows_cursor`] 打开，系统指针画进每一帧：
//! 位置取自桌面复制给的指针坐标，图像取自系统光标自己（[`rc_win32core::cursor`]），
//! 当视频处理器的第二路输入、按 alpha 混在桌面上，在色彩转换**之前**——和桌面像素走同一条
//! 量化 / 缩放的路，缩小流里指针跟着小、远端的指针位置才对得上。形状变了才重传纹理。
//!
//! 这时「桌面没动、指针动了」也算一帧（不然桌面静止时画面里的指针不动）；指针没变样的
//! 鼠标更新照旧丢掉。指针不进画面时（另两种模式）不出这种帧，铁律 2 不破。
//! [`pointer_overlay_self_check`] 在真显卡上读回验证过这条合成路径。
//!
//! # 已知限制（v1）
//!
//! - 屏幕旋转未做坐标补偿（指针位置同样没补偿）。

#![allow(unsafe_code)] // DXGI / D3D11 FFI 边界

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rc_appcore::perf_flags::{CscBackendPref, PerfFlags};
use rc_capture::{
    CaptureBackend, CaptureDiagCounters, CapturedFrame, DisplayInfo, FrameTexture,
    InvalidationReason, StillSnapshotSource,
};
use rc_d3d11::SharedDevice;
use rc_types::{CpuFrame, DisplayId, Error, PixelFormat, Rect, Resolution, Result};
use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Query, ID3D11Resource, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_QUERY_DESC, D3D11_QUERY_EVENT,
    D3D11_RESOURCE_MISC_SHARED, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_DESC, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT,
};

use crate::dirty::{self, Change, RawMove, RawRect};
use crate::DxgiConfig;

/// 重复帧判定阈值：AccumulatedFrames == 0 视为无内容更新。
const NO_CONTENT_FRAMES: u32 = 0;
/// 锁屏 / 熄屏状态的查询间隔（两种查询都是系统调用，不必每帧都查）。
const STATE_POLL_INTERVAL_US: u64 = 250_000;
/// 帧纹理环长度。
/// NV12 帧纹理环槽位数：1 采集写入 + 1 邮箱待取 + 2 异步硬件编码在途 + 4 余量，
/// 配合 `SharedDevice::in_flight_textures()` 无锁跳过在途槽，绝不阻塞、绝不覆写编码中纹理。
pub(crate) const NV12_RING: usize = 8;

/// 从 NV12 纹理环中无锁挑选下一个未被异步编码器占用的空闲槽位。
///
/// 最多扫描一圈（O(N) 常量时间，绝不阻塞）；若极端情况下全槽都在途，
/// 退回当前起始槽位并记一条 debug 日志以保证采集热路径不卡死。
pub(crate) fn pick_free_nv12_slot(
    ring: &[ID3D11Texture2D],
    ring_next: &mut usize,
    in_flight: &rc_d3d11::InFlightTextureSet,
) -> usize {
    let len = ring.len();
    if len == 0 {
        return 0;
    }
    let start = *ring_next % len;
    for offset in 0..len {
        let idx = (start + offset) % len;
        let ptr = Interface::as_raw(&ring[idx]) as usize;
        if !in_flight.contains(ptr) {
            *ring_next = (idx + 1) % len;
            return idx;
        }
    }
    tracing::debug!("[capture] NV12 纹理环 {len} 槽全部在途，退回槽位 {start} 以避免阻塞采集");
    *ring_next = (start + 1) % len;
    start
}

/// 可恢复的采集错误（资源问题按「重建可解决」上报，不拆会话）。
fn recoverable(msg: impl Into<String>) -> Error {
    Error::Capture {
        recoverable: true,
        msg: msg.into(),
    }
}

/// 纹理尺寸。
pub(crate) fn texture_size(texture: &ID3D11Texture2D) -> (u32, u32) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    (desc.Width, desc.Height)
}

/// 当前是否处于「桌面复制不出帧」的状态（锁屏 / UAC 安全桌面 / 显示器熄屏）。
fn desktop_is_unavailable() -> bool {
    rc_win32core::screen_is_locked() || rc_win32core::display_is_asleep()
}

/// NV12 输出尺寸：协商分辨率不超过桌面尺寸时按协商值缩放，否则输出桌面原尺寸
/// （宽高各取偶数，NV12 的半分辨率色度平面要求）。
fn output_size(negotiated: Option<Resolution>, width: u32, height: u32) -> (u32, u32) {
    match negotiated {
        Some(resolution) => (
            resolution.width.min(width) & !1,
            resolution.height.min(height) & !1,
        ),
        None => (width, height),
    }
}

/// 跨设备中转纹理：采集专用设备写、共享设备读。
pub(crate) struct Relay {
    /// 采集专用设备上的写端。
    pub(crate) writer: ID3D11Texture2D,
    /// 共享设备上的读端。
    pub(crate) reader: ID3D11Texture2D,
}

impl Relay {
    /// 在 `device` 上建一张可共享的 BGRA 纹理，并在共享设备上打开它。
    pub(crate) fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self> {
        let mut writer = None;
        unsafe {
            device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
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
                    MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
                },
                None,
                Some(&mut writer),
            )
        }
        .map_err(|e| Error::InvalidConfig(format!("创建中转纹理失败：{e}")))?;
        let writer = writer.ok_or_else(|| Error::InvalidConfig("中转纹理未返回".into()))?;
        let resource: IDXGIResource = writer
            .cast()
            .map_err(|e| Error::InvalidConfig(format!("中转纹理取共享接口失败：{e}")))?;
        let handle = unsafe { resource.GetSharedHandle() }
            .map_err(|e| Error::InvalidConfig(format!("取中转纹理共享句柄失败：{e}")))?;
        let reader = SharedDevice::get()
            .map_err(Error::InvalidConfig)?
            .open_shared_texture(handle)
            .map_err(Error::InvalidConfig)?;
        Ok(Self { writer, reader })
    }
}

/// 桌面复制源：独立的采集专用设备 + duplication + 中转纹理。
struct DuplicationSource {
    display: u32,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output: IDXGIOutput1,
    duplication: IDXGIOutputDuplication,
    desc: DXGI_OUTDUPL_DESC,
    /// 中转纹理（随桌面尺寸重建）。
    relay: Option<Relay>,
    /// 用来等本设备 GPU 工作做完的事件查询。
    done_query: ID3D11Query,
    /// 变化区域的元数据缓冲（脏矩形 / 移动矩形），逐帧复用。
    dirty_meta: Vec<RECT>,
    move_meta: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    /// 自上次（重）建 duplication 以来交出去的帧数：第一帧的变化区域按全屏算。
    frames_served: u64,
}

/// 取到的一帧：桌面尺寸、变化区域和指针状态。
struct AcquiredFrame {
    size: (u32, u32),
    change: Change,
    /// 桌面图像有没有更新；`false` 是「桌面没动、指针动了」，只有要画指针时才交出去。
    desktop_updated: bool,
    /// 指针此刻的状态。
    pointer: PointerSample,
}

/// 指针此刻的状态（桌面像素坐标）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PointerSample {
    visible: bool,
    x: i32,
    y: i32,
}

impl DuplicationSource {
    /// 在独立设备上打开目标显示器的输出并创建 duplication。
    fn new(display: u32) -> Result<Self> {
        let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
        let device = shared
            .open_isolated_device()
            .map_err(Error::InvalidConfig)?;
        let context = unsafe { device.GetImmediateContext() }
            .map_err(|e| Error::InvalidConfig(format!("取采集设备上下文失败：{e}")))?;
        let output = crate::displays::open_output(display)?;
        let duplication = unsafe { output.DuplicateOutput(&device) }
            .map_err(|e| Error::InvalidConfig(format!("DuplicateOutput 失败：{e}")))?;
        let desc = unsafe { duplication.GetDesc() };
        // 变量名不能叫 `display`：`tracing` 宏把它当成自己的 `field::display` 简写
        let display_index = display;
        tracing::info!(
            "[capture] DXGI duplication 已建立：{}x{}（显示器 {}）",
            desc.ModeDesc.Width,
            desc.ModeDesc.Height,
            display_index
        );
        let mut query = None;
        unsafe {
            device.CreateQuery(
                &D3D11_QUERY_DESC {
                    Query: D3D11_QUERY_EVENT,
                    MiscFlags: 0,
                },
                Some(&mut query),
            )
        }
        .map_err(|e| Error::InvalidConfig(format!("创建采集完成查询失败：{e}")))?;
        let done_query = query.ok_or_else(|| Error::InvalidConfig("采集完成查询未返回".into()))?;
        Ok(Self {
            display,
            device,
            context,
            output,
            duplication,
            desc,
            relay: None,
            done_query,
            dirty_meta: Vec::new(),
            move_meta: Vec::new(),
            frames_served: 0,
        })
    }

    /// 当前桌面图像描述（尺寸等）。
    fn desc(&self) -> DXGI_OUTDUPL_DESC {
        self.desc
    }

    /// 确保中转纹理与桌面尺寸一致。
    fn ensure_relay(&mut self, width: u32, height: u32) -> Result<()> {
        if self
            .relay
            .as_ref()
            .is_some_and(|relay| texture_size(&relay.writer) == (width, height))
        {
            return Ok(());
        }
        self.relay = Some(Relay::new(&self.device, width, height)?);
        Ok(())
    }

    /// 中转纹理在共享设备上的读端（调用前须已成功 [`Self::acquire_into_relay`]）。
    fn relay_reader(&self) -> Result<ID3D11Texture2D> {
        self.relay
            .as_ref()
            .map(|relay| relay.reader.clone())
            .ok_or_else(|| Error::InvalidConfig("中转纹理尚未创建".into()))
    }

    /// 等到下一帧桌面更新并搬进中转纹理。返回桌面尺寸、这一帧的变化区域和指针状态。
    ///
    /// `pointer_frames`：要不要「桌面没动、指针动了」的帧。要画指针的话得要——不然桌面静止时
    /// 画面里的指针不会动；不画时照旧丢掉（铁律 2：鼠标-only 更新不产帧）。
    ///
    /// `Ok(None)`：超时、无内容更新，或访问丢失（此时置 `invalidation`）。
    fn acquire_into_relay(
        &mut self,
        timeout: Duration,
        invalidation: &mut Option<InvalidationReason>,
        pointer_frames: bool,
        diag: &CaptureDiagCounters,
    ) -> Result<Option<AcquiredFrame>> {
        let timeout_ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        let acquired = unsafe {
            self.duplication
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        };
        if let Err(err) = acquired {
            let code = err.code();
            if code == DXGI_ERROR_WAIT_TIMEOUT {
                return Ok(None);
            }
            if code == DXGI_ERROR_ACCESS_LOST {
                tracing::info!(
                    "[capture] duplication 访问丢失（锁屏 / 切换桌面 / 显示模式变化），等待重建"
                );
                *invalidation = Some(InvalidationReason::AccessLost);
                return Ok(None);
            }
            // 文案带「DXGI」：core 按这个关键字把它归到错误目录里 Windows 专属的
            // 「显示输出重置」（platform.windows.dxgi_lost），界面才知道该说「正在自动重建」
            return Err(recoverable(format!("DXGI AcquireNextFrame 失败：{err}")));
        }
        diag.callbacks_total.fetch_add(1, Ordering::Relaxed);

        let pointer = PointerSample {
            visible: info.PointerPosition.Visible.as_bool(),
            x: info.PointerPosition.Position.x,
            y: info.PointerPosition.Position.y,
        };
        // 变化区域的元数据只在这一帧释放之前读得到
        let change = self.read_change(&info);
        // 铁律 2：无内容更新（鼠标-only）不产帧——除非要跟着画指针
        let copied = self.copy_to_relay(resource.as_ref(), &info);
        // duplication 帧必须立即释放（契约：句柄仅到下一次采集）
        let _ = unsafe { self.duplication.ReleaseFrame() };
        let Some(size) = copied? else {
            if !pointer_frames {
                diag.filtered_empty_dirty.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
            // 桌面还是中转纹理里那一张；指针的状态照实带回去，画不画由上层定
            let relay = self
                .relay
                .as_ref()
                .ok_or_else(|| Error::InvalidConfig("中转纹理尚未创建".into()))?;
            return Ok(Some(AcquiredFrame {
                size: texture_size(&relay.writer),
                change: Change::Known(Vec::new()),
                desktop_updated: false,
                pointer,
            }));
        };
        self.wait_gpu();
        self.frames_served += 1;
        // 显示模式刚变过：这一帧照常交出去（上层随后重建），但元数据对的是另一个尺寸，按全屏算
        let change = if size == (self.desc.ModeDesc.Width, self.desc.ModeDesc.Height) {
            change
        } else {
            Change::Unknown
        };
        Ok(Some(AcquiredFrame {
            size,
            change,
            desktop_updated: true,
            pointer,
        }))
    }

    /// 读这一帧的变化区域（必须在 `ReleaseFrame` 之前）。读不出来按全屏算。
    fn read_change(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) -> Change {
        // 刚（重）建之后的第一帧：整屏都是新的，不用读
        if self.frames_served == 0 {
            return Change::Unknown;
        }
        // TotalMetadataBufferSize 是这一帧全部元数据（移动矩形 + 脏矩形 + 指针形状）的字节数，
        // 两次读各给它这么大一定够（微软示例的做法）
        let capacity = info.TotalMetadataBufferSize;
        // SAFETY: 缓冲按 capacity 字节分配，两次读都不超过它；duplication 活着且正持有这一帧
        let (moved, dirty_count) = unsafe {
            (
                read_meta(
                    &self.duplication,
                    capacity,
                    &mut self.move_meta,
                    IDXGIOutputDuplication::GetFrameMoveRects,
                ),
                read_meta(
                    &self.duplication,
                    capacity,
                    &mut self.dirty_meta,
                    IDXGIOutputDuplication::GetFrameDirtyRects,
                ),
            )
        };
        let (Some(moved), Some(dirty_count)) = (moved, dirty_count) else {
            return Change::Unknown;
        };
        let moved: Vec<RawMove> = self.move_meta[..moved]
            .iter()
            .map(|mv| RawMove {
                source: (mv.SourcePoint.x, mv.SourcePoint.y),
                destination: RawRect {
                    left: mv.DestinationRect.left,
                    top: mv.DestinationRect.top,
                    right: mv.DestinationRect.right,
                    bottom: mv.DestinationRect.bottom,
                },
            })
            .collect();
        let dirty: Vec<RawRect> = self.dirty_meta[..dirty_count]
            .iter()
            .map(|rect| RawRect {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            })
            .collect();
        dirty::classify(
            false,
            (self.desc.ModeDesc.Width, self.desc.ModeDesc.Height),
            Some((&dirty, &moved)),
        )
    }

    /// 把 duplication 交出的桌面帧拷进中转纹理，返回桌面尺寸；无内容更新返回 `Ok(None)`。
    fn copy_to_relay(
        &mut self,
        resource: Option<&IDXGIResource>,
        info: &DXGI_OUTDUPL_FRAME_INFO,
    ) -> Result<Option<(u32, u32)>> {
        if info.AccumulatedFrames == NO_CONTENT_FRAMES {
            return Ok(None);
        }
        let desktop: ID3D11Texture2D = resource
            .ok_or_else(|| recoverable("DXGI AcquireNextFrame 未返回桌面帧"))?
            .cast()
            .map_err(|e| recoverable(format!("DXGI 桌面帧非纹理：{e}")))?;
        let (width, height) = texture_size(&desktop);
        self.ensure_relay(width, height)?;
        let relay = self
            .relay
            .as_ref()
            .ok_or_else(|| Error::InvalidConfig("中转纹理尚未创建".into()))?;
        let src: ID3D11Resource = desktop
            .cast()
            .map_err(|e| recoverable(format!("DXGI 桌面帧转资源失败：{e}")))?;
        let dst: ID3D11Resource = relay
            .writer
            .cast()
            .map_err(|e| recoverable(format!("中转纹理转资源失败：{e}")))?;
        unsafe { self.context.CopyResource(&dst, &src) };
        Ok(Some((width, height)))
    }

    /// 等本设备的 GPU 工作做完：中转纹理写完，共享设备那侧才能读。
    fn wait_gpu(&self) {
        unsafe {
            self.context.End(&self.done_query);
            self.context.Flush();
            let mut spins = 0u32;
            while self.context.GetData(&self.done_query, None, 0, 0).is_err() {
                if spins < 50 {
                    spins += 1;
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(Duration::from_micros(250));
                }
            }
        }
    }

    /// 丢弃旧 duplication 重新建立；独立设备不可用时整个源一起重建（幂等，契约 C5）。
    fn rebuild(&mut self) -> Result<()> {
        // 新的 duplication：下一帧的变化区域又按全屏算（两条重建路径都要）
        self.frames_served = 0;
        match unsafe { self.output.DuplicateOutput(&self.device) } {
            Ok(duplication) => {
                // 赋值时旧的 duplication 随之释放
                self.desc = unsafe { duplication.GetDesc() };
                self.duplication = duplication;
                Ok(())
            }
            Err(err) => {
                tracing::warn!("[capture] 重建 duplication 失败，重建采集设备：{err}");
                *self = Self::new(self.display)?;
                Ok(())
            }
        }
    }
}

/// 把这一帧的一类变化元数据（移动矩形或脏矩形）读进 `buffer`，返回读到的条数。
///
/// `capacity` 是缓冲能装的字节数：调用方给 `TotalMetadataBufferSize`，一定够。读不到
/// 返回 `None`，调用方按全屏算。
///
/// 安全性：`buffer` 的容量不小于 `capacity` 字节，`read` 写入不超过它；调用方保证
/// duplication 活着、并且正持有这一帧（在 `ReleaseFrame` 之前）。
unsafe fn read_meta<T: Clone + Default>(
    duplication: &IDXGIOutputDuplication,
    capacity: u32,
    buffer: &mut Vec<T>,
    read: unsafe fn(&IDXGIOutputDuplication, u32, *mut T, *mut u32) -> windows::core::Result<()>,
) -> Option<usize> {
    let item = size_of::<T>() as u32;
    let count = capacity.div_ceil(item) as usize;
    if buffer.len() < count {
        buffer.resize(count, T::default());
    }
    let mut bytes = capacity;
    read(duplication, bytes, buffer.as_mut_ptr(), &mut bytes).ok()?;
    Some((bytes / item) as usize)
}

/// BGRA → NV12 视频处理器（输入为桌面尺寸，输出为协商分辨率；任一变化即重建）。
pub(crate) struct VideoConverter {
    context: ID3D11VideoContext1,
    processor: ID3D11VideoProcessor,
    /// 建输入视图要用的两样：指针图像的视图在会话中途按形状建。
    video_device: ID3D11VideoDevice,
    enumerator: ID3D11VideoProcessorEnumerator,
    input_view: ID3D11VideoProcessorInputView,
    /// 与 NV12 帧纹理环一一对应的输出视图。
    output_views: Vec<ID3D11VideoProcessorOutputView>,
}

/// 画到画面上去的指针：图像的输入视图、它在输出画面上的落点，和它在桌面坐标里盖住的那块
/// （报变化区域用）。
pub(crate) struct PointerOverlay {
    view: ID3D11VideoProcessorInputView,
    srv: ID3D11ShaderResourceView,
    cursor_size: (u32, u32),
    placement: PointerPlacement,
    /// 盖住的区域（桌面像素坐标，已裁到桌面内）。
    rect: RawRect,
    /// 形状标识（和「智能鼠标」钩子报给 core 的是同一个数）。
    shape_id: u64,
}

/// 静止补帧的抓帧请求与结果（core v0.2.17 的 [`StillSnapshotSource`]）。
///
/// core 在**会话线程**上要快照，而抓帧要用的视频处理器、读回都在**采集线程**的上下文里，
/// 所以这里只是个交接盒：会话线程留下请求，采集线程下一次被叫到（屏幕静止时它仍在轮询，
/// 十几毫秒一轮）把帧抓好放进来；会话线程下一拍来取（core 取不到会 100 ms 后重试）。
/// 桌面一动，抓好还没取走的帧就作废——补丁块要是照着旧画面做的，贴到新画面上就是错的。
#[derive(Debug, Default)]
struct StillSnapshot {
    /// 会话线程下了请求。
    requested: AtomicBool,
    /// 采集线程抓好的帧。
    frame: Mutex<Option<CpuFrame>>,
}

impl StillSnapshot {
    /// 桌面变了 / 采集重建：抓好没取走的帧作废。
    fn discard(&self) {
        if let Ok(mut frame) = self.frame.lock() {
            *frame = None;
        }
    }
}

impl StillSnapshotSource for StillSnapshot {
    fn snapshot_still_frame(&self) -> Option<CpuFrame> {
        if let Ok(mut frame) = self.frame.lock() {
            if let Some(frame) = frame.take() {
                return Some(frame);
            }
        }
        self.requested.store(true, Ordering::Release);
        // 这一拍先空手回去；采集线程抓好之后下一拍来取
        None
    }
}

/// 抓静止快照用的纹理：流尺寸的 BGRA 输出和它的读回暂存（按需建，尺寸变了重建）。
struct StillTextures {
    /// 视频处理器的输出目标（BGRA，和编码输入一个尺寸）。
    output: ID3D11Texture2D,
    view: ID3D11VideoProcessorOutputView,
    /// CPU 可读的暂存纹理，同尺寸。
    staging: ID3D11Texture2D,
    size: (u32, u32),
}

/// 指针落在输出画面的哪里（输出像素坐标），以及取图像的哪一块。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PointerPlacement {
    dest: RECT,
    source: RECT,
}

/// 算指针落在输出画面的哪里：图像先按「输出 / 桌面」等比缩放（流被缩小的话指针跟着小，
/// 远端的指针位置才对得上），再裁到画面内；裁掉的部分从取图区域里扣掉，露出来的不变形。
/// 整张都在画面外返回 `None`。`at` 是指针热点在桌面坐标里的位置。
fn pointer_placement(
    image: (i32, i32),
    hotspot: (i32, i32),
    at: (i32, i32),
    frame: (i32, i32),
    output: (i32, i32),
) -> Option<PointerPlacement> {
    if image.0 <= 0
        || image.1 <= 0
        || frame.0 <= 0
        || frame.1 <= 0
        || output.0 <= 0
        || output.1 <= 0
    {
        return None;
    }
    let (image, frame, output) = (
        (i64::from(image.0), i64::from(image.1)),
        (i64::from(frame.0), i64::from(frame.1)),
        (i64::from(output.0), i64::from(output.1)),
    );
    let floor = |num: i64, den: i64| num.div_euclid(den);
    let ceil = |num: i64, den: i64| -(-num).div_euclid(den);
    // 图像四角：桌面坐标 → 输出坐标（左上向下取整、右下向上取整，宁大勿小）
    let left = i64::from(at.0 - hotspot.0);
    let top = i64::from(at.1 - hotspot.1);
    let scaled = (
        floor(left * output.0, frame.0),
        floor(top * output.1, frame.1),
        ceil((left + image.0) * output.0, frame.0),
        ceil((top + image.1) * output.1, frame.1),
    );
    let clipped = (
        scaled.0.max(0),
        scaled.1.max(0),
        scaled.2.min(output.0),
        scaled.3.min(output.1),
    );
    if clipped.2 <= clipped.0 || clipped.3 <= clipped.1 {
        return None;
    }
    // 取图区域：裁掉的边按同一比例往回算（露出来的那块左 / 上不缺像素），夹在图像范围内
    let (scaled_w, scaled_h) = (scaled.2 - scaled.0, scaled.3 - scaled.1);
    let (left, top, right, bottom) = (
        ceil((clipped.0 - scaled.0) * image.0, scaled_w),
        ceil((clipped.1 - scaled.1) * image.1, scaled_h),
        floor((clipped.2 - scaled.0) * image.0, scaled_w),
        floor((clipped.3 - scaled.1) * image.1, scaled_h),
    );
    let (left, top) = (left.clamp(0, image.0), top.clamp(0, image.1));
    let (right, bottom) = (right.clamp(left, image.0), bottom.clamp(top, image.1));
    Some(PointerPlacement {
        dest: RECT {
            left: clipped.0 as i32,
            top: clipped.1 as i32,
            right: clipped.2 as i32,
            bottom: clipped.3 as i32,
        },
        source: RECT {
            left: left as i32,
            top: top as i32,
            right: right as i32,
            bottom: bottom as i32,
        },
    })
}

/// 帧纹理保活守卫（Arc 存入 CapturedFrame.resource_guard）。
pub(crate) struct Nv12Guard {
    pub(crate) _texture: ID3D11Texture2D,
}
// COM 引用自身线程安全（仅存活到编码器读取完本帧）
unsafe impl Send for Nv12Guard {}
unsafe impl Sync for Nv12Guard {}

/// DXGI Desktop Duplication 采集后端。
pub struct DxgiBackend {
    cfg: DxgiConfig,
    display: DisplayInfo,
    seq: u64,
    /// 桌面复制源（在独立的采集专用设备上）。
    source: DuplicationSource,
    bgra_copy: Option<ID3D11Texture2D>,
    /// NV12 帧纹理环（每帧一张，尺寸变化时重建）。
    nv12_ring: Vec<ID3D11Texture2D>,
    ring_next: usize,
    converter: Option<VideoConverter>,
    shader_converter: Option<crate::csc::ShaderConverter>,
    /// 指针图像的输入视图与着色器视图，按形状标识复用（形状没变就不重传纹理）。
    overlay: Option<(
        u64,
        ID3D11VideoProcessorInputView,
        ID3D11ShaderResourceView,
        (u32, u32),
    )>,
    /// 上一帧画上去的指针：形状标识 + 盖住的区域（桌面像素坐标）。没画是 `None`。
    drawn: Option<(u64, RawRect)>,
    /// 上一帧的指针叠加（视图和落点）：抓静止快照时照原样再叠一遍，快照才和视频帧一个样。
    last_overlay: Option<PointerOverlay>,
    /// 静止补帧的抓帧请求与结果：core 在会话线程上要，采集线程做。
    still: Arc<StillSnapshot>,
    /// 抓静止快照用的几张纹理（流尺寸的 BGRA 输出和读回暂存），按需建。
    still_textures: Option<StillTextures>,
    /// 待重建的失效原因。`Some` 期间不出帧，直到 `rebuild` 成功才清零。
    invalidation: Option<InvalidationReason>,
    /// 上次查询锁屏 / 熄屏状态的主机时钟（微秒），用来节流查询。
    state_checked_at_us: Option<u64>,
    /// 自上次（重）建 duplication 以来是否还没出过帧（首帧日志用）。
    awaiting_first_frame: bool,
    /// 最近一帧交出去时报的变化区域（编码输入尺寸的像素坐标），见 [`CaptureBackend::last_dirty_rects`]。
    last_dirty_rects: Vec<Rect>,
    /// 变化区域的链条还连着：上一帧取出来之后成功交出去了，所以这一帧的变化区域接得上。
    /// 中途有一帧取了没交出去，下一帧的元数据是相对那一帧的，就不能信。
    change_chain_ok: bool,
    /// 采集层无锁诊断计数器（core v0.2.26：供 1 秒帧级对账调试日志读取）。
    diag: Arc<CaptureDiagCounters>,
}

impl DxgiBackend {
    /// 枚举目标输出并创建 duplication。
    ///
    /// 锁屏 / 熄屏状态下 duplication 照样建得出来，只是不出帧：此时不报错，
    /// 直接进入「挂起待重建」态（返回 `Ok`），避免上层降级到假后端。
    pub fn new(cfg: DxgiConfig) -> Result<Self> {
        let source = DuplicationSource::new(cfg.display)?;
        let desc = source.desc();
        let display = DisplayInfo {
            id: DisplayId(cfg.display),
            resolution: Resolution::new(desc.ModeDesc.Width, desc.ModeDesc.Height),
            scale: 1.0,
            hdr: false,
        };
        let mut backend = Self {
            cfg,
            display,
            seq: 0,
            source,
            bgra_copy: None,
            nv12_ring: Vec::new(),
            ring_next: 0,
            converter: None,
            shader_converter: None,
            overlay: None,
            drawn: None,
            last_overlay: None,
            still: Arc::new(StillSnapshot::default()),
            still_textures: None,
            invalidation: None,
            state_checked_at_us: None,
            awaiting_first_frame: true,
            last_dirty_rects: Vec::new(),
            change_chain_ok: false,
            diag: Arc::new(CaptureDiagCounters::default()),
        };
        backend.refresh_suspension();
        Ok(backend)
    }

    /// 丢弃全部帧相关的 GPU 资源（duplication 重建 / 尺寸变化时调用）。
    fn drop_frame_resources(&mut self) {
        self.converter = None;
        self.shader_converter = None;
        self.nv12_ring.clear();
        self.ring_next = 0;
        self.bgra_copy = None;
        self.overlay = None;
        self.drawn = None;
        self.last_overlay = None;
        self.still_textures = None;
        self.still.discard();
    }

    /// 清掉变化区域（duplication 重建之后调用）：旧帧的脏区不能留给重建后的首帧。
    fn forget_changes(&mut self) {
        self.last_dirty_rects.clear();
        self.change_chain_ok = false;
    }

    /// 确保 BGRA 拷贝纹理 / NV12 帧纹理环 / 视频处理器与当前桌面尺寸一致。
    fn ensure_pools(&mut self, width: u32, height: u32) -> Result<()> {
        let size_ok = self
            .bgra_copy
            .as_ref()
            .is_some_and(|texture| texture_size(texture) == (width, height));
        if size_ok {
            return Ok(());
        }
        self.drop_frame_resources();
        let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
        let device = shared.device();
        let mut bgra = None;
        unsafe {
            device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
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
        .map_err(|e| Error::InvalidConfig(format!("创建 BGRA 拷贝纹理失败：{e}")))?;
        let bgra = bgra.ok_or_else(|| Error::InvalidConfig("BGRA 拷贝纹理未返回".into()))?;

        let (out_width, out_height) = output_size(self.cfg.resolution, width, height);
        let nv12_ring = (0..NV12_RING)
            .map(|_| shared.create_nv12_texture(out_width, out_height))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Error::InvalidConfig)?;
        let fps = self.cfg.fps.max(1);
        let frame_rate = DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        };
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputWidth: width,
            InputHeight: height,
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: frame_rate,
            OutputFrameRate: frame_rate,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            OutputWidth: out_width,
            OutputHeight: out_height,
        };
        let context: ID3D11VideoContext1 = shared
            .context()
            .cast()
            .map_err(|e| Error::InvalidConfig(format!("上下文无视频接口：{e}")))?;
        let converter =
            unsafe { create_converter(&device, &context, &bgra, &nv12_ring, &content_desc)? };
        let shader_converter =
            if matches!(PerfFlags::from_env().csc_backend, CscBackendPref::Shader) {
                match crate::csc::ShaderConverter::new(
                    &device,
                    &shared.context(),
                    &bgra,
                    &nv12_ring,
                    (out_width, out_height),
                ) {
                    Ok(sc) => {
                        tracing::info!("[capture] 已启用 HLSL 着色器色彩转换路径 (RC_CSC=shader)");
                        Some(sc)
                    }
                    Err(err) => {
                        tracing::warn!(
                            "[capture] 初始化 HLSL 着色器色彩转换失败，回退 VideoProcessor：{err}"
                        );
                        None
                    }
                }
            } else {
                None
            };
        self.bgra_copy = Some(bgra);
        self.nv12_ring = nv12_ring;
        self.ring_next = 0;
        self.converter = Some(converter);
        self.shader_converter = shader_converter;
        Ok(())
    }

    /// 共享设备上：中转纹理 → 自有 BGRA 纹理 → NV12 帧纹理环的下一张（硬件转换 + 缩放）。
    /// 要画指针的话，转换时把它当第二路输入叠在上面（在色彩转换之前，和桌面像素走同一条
    /// 量化 / 缩放的路）。
    fn convert_to_nv12(
        &mut self,
        relay: ID3D11Texture2D,
        width: u32,
        height: u32,
        overlay: Option<&PointerOverlay>,
    ) -> Result<ID3D11Texture2D> {
        self.ensure_pools(width, height)?;
        let (Some(converter), Some(bgra)) = (self.converter.as_ref(), self.bgra_copy.as_ref())
        else {
            return Err(Error::InvalidConfig("视频处理器缺失".into()));
        };
        let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
        let index = pick_free_nv12_slot(
            &self.nv12_ring,
            &mut self.ring_next,
            shared.in_flight_textures(),
        );
        let Some(nv12) = self.nv12_ring.get(index) else {
            return Err(Error::InvalidConfig("NV12 帧纹理环缺失".into()));
        };
        copy_resource(&relay, bgra)?;
        if let Some(sc) = self.shader_converter.as_ref() {
            let ptr = overlay.map(|o| crate::csc::ShaderPointer {
                srv: &o.srv,
                cursor_size: o.cursor_size,
                source: o.placement.source,
                dest: o.placement.dest,
            });
            // 与同进程 D3D11 渲染线程共用 immediate context 3D 管线状态，持 render_lock 串行化。
            let _render_guard = shared.lock_render();
            sc.convert(index, ptr.as_ref())?;
            unsafe {
                shared.context().Flush();
            }
        } else {
            blt_to(converter, index, overlay)?;
            // 非阻塞 Flush 将 3D/VP 队列的 NV12 写入推进内核调度器，建立跨 GPU 引擎 fence，
            // 防止独立视频编码引擎（NVENC/oneVPL/AMF）提前读取到上一帧未完成的显存数据。
            unsafe {
                shared.context().Flush();
            }
        }
        Ok(nv12.clone())
    }

    /// 这一帧要画的指针：指针可见、读得出系统光标、并且有露在桌面里的部分。其余情况 `None`。
    ///
    /// 形状变了才重传纹理（指针的形状远比位置少变）。`frame` 是桌面尺寸、`output` 是编码输入
    /// 尺寸，都是像素。
    fn pointer_overlay(
        &mut self,
        pointer: PointerSample,
        frame: (u32, u32),
        output: (u32, u32),
    ) -> Result<Option<PointerOverlay>> {
        if !pointer.visible {
            return Ok(None);
        }
        let Some(cursor) = rc_win32core::cursor::current_cursor() else {
            // 读不到（安全桌面上会这样）：这一帧不画，不当作出错
            return Ok(None);
        };
        let Some(image) = cursor.image else {
            return Ok(None);
        };
        let Some(placement) = pointer_placement(
            (image.width as i32, image.height as i32),
            (image.hotspot_x, image.hotspot_y),
            (pointer.x, pointer.y),
            (frame.0 as i32, frame.1 as i32),
            (output.0 as i32, output.1 as i32),
        ) else {
            return Ok(None);
        };
        let shape_id = image.shape_id();
        let (view, srv, cursor_size) = match &self.overlay {
            Some((known, view, srv, size)) if *known == shape_id => {
                (view.clone(), srv.clone(), *size)
            }
            _ => {
                let converter = self
                    .converter
                    .as_ref()
                    .ok_or_else(|| Error::InvalidConfig("视频处理器缺失".into()))?;
                let (view, srv) = upload_pointer(converter, &image)?;
                let size = (image.width, image.height);
                self.overlay = Some((shape_id, view.clone(), srv.clone(), size));
                (view, srv, size)
            }
        };
        // 盖住的区域：桌面坐标，裁到桌面内（报变化区域用）
        let rect = RawRect {
            left: (pointer.x - image.hotspot_x).max(0),
            top: (pointer.y - image.hotspot_y).max(0),
            right: (pointer.x - image.hotspot_x + image.width as i32).min(frame.0 as i32),
            bottom: (pointer.y - image.hotspot_y + image.height as i32).min(frame.1 as i32),
        };
        Ok(Some(PointerOverlay {
            view,
            srv,
            cursor_size,
            placement,
            rect,
            shape_id,
        }))
    }

    /// 有静止快照的请求就抓一张（每次取帧之后都调：屏幕静止时采集线程照样在轮询）。
    fn serve_still_snapshot(&mut self) -> Result<()> {
        if !self.still.requested.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        // 挂起 / 还没出过帧：没有画面可抓。让 core 过 100 ms 再来
        if self.invalidation.is_some() || self.converter.is_none() {
            return Ok(());
        }
        let Some(relay) = self.source.relay.as_ref().map(|relay| relay.reader.clone()) else {
            return Ok(());
        };
        match self.read_still_snapshot(&relay) {
            Ok(frame) => {
                *self
                    .still
                    .frame
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(frame);
            }
            // 抓不到不算采集出错：core 会再来要
            Err(err) => tracing::debug!("[capture] 静止快照没抓到：{err}"),
        }
        Ok(())
    }

    /// 抓一张静止快照：中转纹理里的桌面（加上和上一帧一样的指针）经视频处理器缩到编码输入
    /// 尺寸、输出成 BGRA，再读回内存。
    ///
    /// 和视频帧走**同一个视频处理器、同样的缩放**：补丁块的像素网格才和视频帧严格对齐
    /// （core 要求快照和流的尺寸一致；换一个缩放器，块的四边就会和视频错位）。直接取转换成
    /// NV12 之前的桌面，所以是 RGB 的原图，没有色度抽样和量化的损失。
    fn read_still_snapshot(&mut self, relay: &ID3D11Texture2D) -> Result<CpuFrame> {
        let (width, height) = texture_size(relay);
        let (out_width, out_height) = output_size(self.cfg.resolution, width, height);
        self.ensure_pools(width, height)?;
        self.ensure_still_textures(out_width, out_height)?;
        let (Some(converter), Some(bgra), Some(still)) = (
            self.converter.as_ref(),
            self.bgra_copy.as_ref(),
            self.still_textures.as_ref(),
        ) else {
            return Err(Error::InvalidConfig("抓静止快照的资源没建齐".into()));
        };
        copy_resource(relay, bgra)?;
        let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
        let readback = unsafe {
            // 视频帧那一路输出的是 BT.709 有限范围的 NV12；这里要全范围的 RGB。色彩空间是
            // 视频处理器上的状态，换过去、转完立刻换回来，下一帧视频不受影响
            converter.context.VideoProcessorSetOutputColorSpace1(
                &converter.processor,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            let blit = blt_into(converter, &still.view, self.last_overlay.as_ref());
            converter.context.VideoProcessorSetOutputColorSpace1(
                &converter.processor,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
            blit?;
            read_back_bgra(&shared.context(), &still.output, &still.staging, still.size)
        };
        tracing::debug!("[capture] 静止快照：桌面 {width}x{height} → {out_width}x{out_height}");
        readback
    }

    /// 抓静止快照用的两张纹理（BGRA 输出、读回暂存）和输出视图，尺寸变了重建。
    fn ensure_still_textures(&mut self, width: u32, height: u32) -> Result<()> {
        if self
            .still_textures
            .as_ref()
            .is_some_and(|textures| textures.size == (width, height))
        {
            return Ok(());
        }
        let converter = self
            .converter
            .as_ref()
            .ok_or_else(|| Error::InvalidConfig("视频处理器缺失".into()))?;
        let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
        let device = shared.device();
        let output = create_bgra_texture(&device, width, height, 0)?;
        let mut staging = None;
        unsafe {
            device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                },
                None,
                Some(&mut staging),
            )
        }
        .map_err(|e| Error::InvalidConfig(format!("创建静止快照的读回纹理失败：{e}")))?;
        let staging = staging.ok_or_else(|| Error::InvalidConfig("读回纹理未返回".into()))?;
        let view = create_output_view(converter, &output)?;
        self.still_textures = Some(StillTextures {
            output,
            view,
            staging,
            size: (width, height),
        });
        Ok(())
    }

    /// 节流查询锁屏 / 熄屏状态，进入挂起。
    ///
    /// 只置位不清零：清零统一发生在 `rebuild` 成功之后，这样失效在重建前持续上报
    /// （采集契约），管线也知道该等谁来恢复。
    fn refresh_suspension(&mut self) {
        if self.invalidation.is_some() {
            return;
        }
        let now = rc_win32core::host_time_us();
        if self
            .state_checked_at_us
            .is_some_and(|at| now.saturating_sub(at) < STATE_POLL_INTERVAL_US)
        {
            return;
        }
        self.state_checked_at_us = Some(now);
        if desktop_is_unavailable() {
            tracing::info!("[capture] 锁屏或显示器熄屏：采集挂起（解锁 / 亮屏后自动恢复）");
            self.invalidation = Some(InvalidationReason::SessionLocked);
        }
    }
}

/// 创建视频处理器与输入 / 输出视图。
///
/// 色彩空间显式指定：输入是全范围 sRGB 桌面（BGRA），输出是 BT.709 有限范围 NV12——
/// 与 macOS 被控端（`420v` + BT.709）及各平台渲染端着色器严格对齐；不指定的话驱动
/// 默认按 BT.601 转换，会有色偏。
pub(crate) unsafe fn create_converter(
    device: &ID3D11Device,
    context: &ID3D11VideoContext1,
    input: &ID3D11Texture2D,
    outputs: &[ID3D11Texture2D],
    content_desc: &D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
) -> Result<VideoConverter> {
    let video_device: ID3D11VideoDevice = device
        .cast()
        .map_err(|e| Error::InvalidConfig(format!("设备无视频接口：{e}")))?;
    let enumerator: ID3D11VideoProcessorEnumerator = video_device
        .CreateVideoProcessorEnumerator(content_desc)
        .map_err(|e| Error::InvalidConfig(format!("创建视频处理器枚举失败：{e}")))?;
    let processor = video_device
        .CreateVideoProcessor(&enumerator, 0)
        .map_err(|e| Error::InvalidConfig(format!("创建视频处理器失败：{e}")))?;
    let mut input_view = None;
    video_device
        .CreateVideoProcessorInputView(
            input,
            &enumerator,
            &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            },
            Some(&mut input_view),
        )
        .map_err(|e| Error::InvalidConfig(format!("输入视图创建失败：{e}")))?;
    let Some(input_view) = input_view else {
        return Err(Error::InvalidConfig("视频处理器视图未返回".into()));
    };
    let output_views = outputs
        .iter()
        .map(|output| {
            let mut view = None;
            video_device
                .CreateVideoProcessorOutputView(
                    output,
                    &enumerator,
                    &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                        },
                    },
                    Some(&mut view),
                )
                .map_err(|e| Error::InvalidConfig(format!("输出视图创建失败：{e}")))?;
            view.ok_or_else(|| Error::InvalidConfig("视频处理器视图未返回".into()))
        })
        .collect::<Result<Vec<_>>>()?;
    context.VideoProcessorSetStreamColorSpace1(
        &processor,
        0,
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    );
    context.VideoProcessorSetOutputColorSpace1(
        &processor,
        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    );
    Ok(VideoConverter {
        context: context.clone(),
        processor,
        video_device,
        enumerator,
        input_view,
        output_views,
    })
}

/// 把指针图像传上显卡，建好视频处理器的输入视图（之后每帧把它当第二路输入叠在桌面上）。
fn upload_pointer(
    converter: &VideoConverter,
    image: &rc_win32core::cursor::CursorImage,
) -> Result<(ID3D11VideoProcessorInputView, ID3D11ShaderResourceView)> {
    if image.width == 0 || image.height == 0 {
        return Err(Error::InvalidConfig("指针图像是空的".into()));
    }
    let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
    let device = shared.device();
    let texture = create_bgra_texture(&device, image.width, image.height, 0)?;
    let resource: ID3D11Resource = texture
        .cast()
        .map_err(|e| Error::InvalidConfig(format!("指针纹理转资源失败：{e}")))?;
    let row_bytes = image.width as usize * 4;
    // SAFETY: UpdateSubresource 按行读 `row_bytes` 字节、共 `height` 行，正好是 bgra 的长度
    unsafe {
        shared.context().UpdateSubresource(
            &resource,
            0,
            None,
            image.bgra.as_ptr().cast(),
            row_bytes as u32,
            0,
        )
    };
    let srv = crate::csc::create_bgra_srv(&device, &texture)?;
    let mut view = None;
    // SAFETY: 纹理、枚举器和描述都是有效的对象，输出指针指向一个合法的 Option
    unsafe {
        converter.video_device.CreateVideoProcessorInputView(
            &texture,
            &converter.enumerator,
            &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            },
            Some(&mut view),
        )
    }
    .map_err(|e| Error::InvalidConfig(format!("指针输入视图创建失败：{e}")))?;
    let view = view.ok_or_else(|| Error::InvalidConfig("指针输入视图未返回".into()))?;
    Ok((view, srv))
}

/// 指针作为第二路输入时视频处理器的流号。
const POINTER_STREAM: u32 = 1;

impl CaptureBackend for DxgiBackend {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        self.refresh_suspension();
        if self.invalidation.is_some() {
            return Ok(None);
        }
        let mut access_lost = None;
        let acquired = self.source.acquire_into_relay(
            timeout,
            &mut access_lost,
            self.cfg.shows_cursor,
            &self.diag,
        );
        if let Some(reason) = access_lost {
            self.invalidation = Some(reason);
        }
        let Some(AcquiredFrame {
            size: (width, height),
            change,
            desktop_updated,
            pointer,
        }) = acquired?
        else {
            // 屏幕静止时的常态：顺手看看有没有静止快照的请求
            self.serve_still_snapshot()?;
            return Ok(None);
        };
        // 这一帧已经从 duplication 取出来了：成功交出去之前先当链条断了
        let change_chain_ok = self.change_chain_ok;
        self.change_chain_ok = false;
        let relay = self.source.relay_reader()?;

        // 分辨率变化：这一帧照常交出去，下一次采集前上层 rebuild
        let desktop = self.source.desc();
        if desktop_updated && (width != desktop.ModeDesc.Width || height != desktop.ModeDesc.Height)
        {
            tracing::info!("[capture] 显示分辨率变化 → {width}x{height}，等待重建");
            self.invalidation = Some(InvalidationReason::ResolutionChanged);
        }
        // 桌面变了：抓好还没取走的静止快照是旧画面的，作废
        if desktop_updated {
            self.still.discard();
        }

        self.ensure_pools(width, height)?;
        let (out_width, out_height) = output_size(self.cfg.resolution, width, height);
        // 要画指针的话，这一帧画成什么样；不画就是什么都没画
        let overlay = if self.cfg.shows_cursor {
            self.pointer_overlay(pointer, (width, height), (out_width, out_height))?
        } else {
            None
        };
        let now_drawn = overlay
            .as_ref()
            .map(|overlay| (overlay.shape_id, overlay.rect));
        // 桌面没动、指针也没变样：这一帧和上一帧一个像素都不差，不交（铁律 2）。指针帧不交
        // 不算断链——下一帧桌面的元数据对的是上一个桌面帧，和它无关
        if !desktop_updated && now_drawn == self.drawn {
            self.diag
                .filtered_empty_dirty
                .fetch_add(1, Ordering::Relaxed);
            self.change_chain_ok = change_chain_ok;
            self.serve_still_snapshot()?;
            return Ok(None);
        }
        // 变化区域：桌面自己变的，加上指针挪走的和挪到的两块。上一帧没交出去的话桌面的
        // 元数据接不上，按全屏算
        let mut change = if change_chain_ok {
            change
        } else {
            Change::Unknown
        };
        if let Change::Known(rects) = &mut change {
            for (_, rect) in self.drawn.into_iter().chain(now_drawn) {
                if let Some(rect) = rect.to_rect((width, height)) {
                    rects.push(rect);
                }
            }
        }
        let nv12 = self.convert_to_nv12(relay, width, height, overlay.as_ref())?;
        self.drawn = now_drawn;
        self.last_overlay = overlay;
        self.seq += 1;
        if self.awaiting_first_frame {
            self.awaiting_first_frame = false;
            tracing::info!("[capture] 首帧 {width}x{height} → 编码输入 {out_width}x{out_height}");
        }
        // 变化区域换算到编码输入尺寸。
        let change = dirty::to_output(&change, (width, height), (out_width, out_height));
        self.last_dirty_rects.clear();
        self.last_dirty_rects.extend_from_slice(change.rects());
        self.change_chain_ok = true;
        let now_us = rc_win32core::host_time_us();
        let origin = self.cfg.origin_us.unwrap_or(0);
        let ts = now_us.saturating_sub(origin.min(now_us)) as u32;
        self.diag.delivered_frames.fetch_add(1, Ordering::Relaxed);
        Ok(Some(CapturedFrame {
            texture: FrameTexture::D3D11(Interface::as_raw(&nv12)),
            timestamp: rc_types::Timestamp(ts),
            dirty: change.frame_dirty(),
            seq: rc_types::CaptureSeq(self.seq),
            is_repeat: false,
            resource_guard: Some(Arc::new(Nv12Guard { _texture: nv12 })),
        }))
    }

    fn poll_invalidation(&mut self) -> Option<InvalidationReason> {
        self.invalidation
    }

    fn rebuild(&mut self) -> Result<()> {
        // 锁屏 / 熄屏还没解除：重建了也不出帧。返回可恢复错误，管线退避约 500ms 后重试。
        if desktop_is_unavailable() {
            self.invalidation = Some(InvalidationReason::SessionLocked);
            return Err(InvalidationReason::SessionLocked
                .to_capture_error("锁屏或显示器熄屏，采集挂起待恢复"));
        }
        let resuming = self.invalidation == Some(InvalidationReason::SessionLocked);
        self.drop_frame_resources();
        self.forget_changes();
        self.invalidation = None;
        if let Err(err) = self.source.rebuild() {
            // 重建失败：失效持续上报，管线按退避重试
            self.invalidation = Some(InvalidationReason::AccessLost);
            return Err(err);
        }
        let desc = self.source.desc();
        self.display.resolution = Resolution::new(desc.ModeDesc.Width, desc.ModeDesc.Height);
        self.awaiting_first_frame = true;
        if resuming {
            tracing::info!("[capture] 采集恢复：duplication 已重建");
        }
        Ok(())
    }

    fn display_info(&self) -> DisplayInfo {
        self.display
    }

    fn last_dirty_rects(&self) -> &[Rect] {
        &self.last_dirty_rects
    }

    /// 静止快照的来源（core v0.2.17 的静止无损补帧）：抓帧在采集线程上做，见 [`StillSnapshot`]。
    fn still_snapshot_source(&self) -> Option<Arc<dyn StillSnapshotSource>> {
        Some(self.still.clone())
    }

    /// DXGI 桌面复制由真实显示刷新节拍驱动（`AcquireNextFrame` 阻塞等下一帧），
    /// 允许 core v0.2.22 的 `CapMailbox` 在消费端短时抖动时用最新帧覆盖陈旧帧。
    fn is_realtime_source(&self) -> bool {
        true
    }

    /// 采集层无锁诊断计数器（core v0.2.26：1 秒帧级对账调试日志）。
    fn diag_counters(&self) -> Option<Arc<CaptureDiagCounters>> {
        Some(Arc::clone(&self.diag))
    }

    fn backend_name(&self) -> &'static str {
        "DXGI"
    }
}

/// 诊断：验证「抓静止快照」这条路径——桌面经视频处理器缩到一半、输出成 BGRA、读回。纯灰 128
/// 的 320×180 桌面正中有一块 64×64 的白方块；缩成 160×90 之后四角该还是 128、正中该是 255。
/// 不依赖桌面内容，锁屏时也能跑。
pub fn still_snapshot_self_check() -> std::result::Result<[[u8; 3]; 2], String> {
    const WIDTH: u32 = 320;
    const HEIGHT: u32 = 180;
    const GRAY: u8 = 128;
    let (out_width, out_height) = (WIDTH / 2, HEIGHT / 2);

    let shared = SharedDevice::get().map_err(|e| e.to_string())?;
    let device = shared.device();
    let video_context: ID3D11VideoContext1 = shared
        .context()
        .cast()
        .map_err(|e| format!("上下文无视频接口：{e}"))?;
    let desktop = create_bgra_texture(&device, WIDTH, HEIGHT, 0).map_err(|e| e.to_string())?;
    // 桌面像素：灰底，正中 64×64 白
    let mut pixels: Vec<u8> = Vec::with_capacity((WIDTH * HEIGHT * 4) as usize);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let white = (128..192).contains(&x) && (58..122).contains(&y);
            pixels.extend_from_slice(&[if white { 255 } else { GRAY }; 3]);
            pixels.push(255);
        }
    }
    let desktop_resource: ID3D11Resource = desktop.cast().map_err(|e| e.to_string())?;
    unsafe {
        shared.context().UpdateSubresource(
            &desktop_resource,
            0,
            None,
            pixels.as_ptr().cast(),
            WIDTH * 4,
            0,
        )
    };
    let frame_rate = DXGI_RATIONAL {
        Numerator: 60,
        Denominator: 1,
    };
    let converter = unsafe {
        create_converter(
            &device,
            &video_context,
            &desktop,
            &[],
            &D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputWidth: WIDTH,
                InputHeight: HEIGHT,
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: frame_rate,
                OutputFrameRate: frame_rate,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                OutputWidth: out_width,
                OutputHeight: out_height,
            },
        )
    }
    .map_err(|e| e.to_string())?;
    let output =
        create_bgra_texture(&device, out_width, out_height, 0).map_err(|e| e.to_string())?;
    let view = create_output_view(&converter, &output).map_err(|e| e.to_string())?;
    let mut staging = None;
    unsafe {
        device.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: out_width,
                Height: out_height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            },
            None,
            Some(&mut staging),
        )
    }
    .map_err(|e| format!("创建读回纹理失败：{e}"))?;
    let staging = staging.ok_or("读回纹理未返回")?;
    unsafe {
        converter.context.VideoProcessorSetOutputColorSpace1(
            &converter.processor,
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        );
    }
    blt_into(&converter, &view, None).map_err(|e| e.to_string())?;
    let frame = unsafe {
        read_back_bgra(
            &shared.context(),
            &output,
            &staging,
            (out_width, out_height),
        )
    }
    .map_err(|e| e.to_string())?;
    let pixel = |x: usize, y: usize| -> [u8; 3] {
        let at = (y * out_width as usize + x) * 4;
        frame.data[at..at + 3].try_into().unwrap()
    };
    Ok([
        pixel(4, 4),
        pixel(out_width as usize / 2, out_height as usize / 2),
    ])
}

/// 诊断：实测一次 BGRA → NV12 视频处理器转换（含缩放）的 GPU 耗时，单位毫秒。
///
/// 连做 `iterations` 次后用事件查询等 GPU 做完，返回（连做时每次耗时，逐次等待时每次耗时，
/// 空载基线）。被控端帧率上不去时用它判断是不是固定功能视频处理器成了瓶颈。
pub fn conversion_gpu_ms(
    input: (u32, u32),
    output: (u32, u32),
    iterations: u32,
) -> Result<(f32, f32, f32)> {
    let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
    let device = shared.device();
    let context = shared.context();
    let video_context: ID3D11VideoContext1 = shared
        .context()
        .cast()
        .map_err(|e| Error::InvalidConfig(format!("上下文无视频接口：{e}")))?;
    let mut bgra = None;
    unsafe {
        device.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: input.0,
                Height: input.1,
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
    .map_err(|e| Error::InvalidConfig(format!("创建输入纹理失败：{e}")))?;
    let bgra = bgra.ok_or_else(|| Error::InvalidConfig("输入纹理未返回".into()))?;
    let nv12_ring = (0..NV12_RING)
        .map(|_| shared.create_nv12_texture(output.0, output.1))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Error::InvalidConfig)?;
    let frame_rate = DXGI_RATIONAL {
        Numerator: 60,
        Denominator: 1,
    };
    let converter = unsafe {
        create_converter(
            &device,
            &video_context,
            &bgra,
            &nv12_ring,
            &D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputWidth: input.0,
                InputHeight: input.1,
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: frame_rate,
                OutputFrameRate: frame_rate,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                OutputWidth: output.0,
                OutputHeight: output.1,
            },
        )?
    };
    let mut query = None;
    unsafe {
        device.CreateQuery(
            &D3D11_QUERY_DESC {
                Query: D3D11_QUERY_EVENT,
                MiscFlags: 0,
            },
            Some(&mut query),
        )
    }
    .map_err(|e| Error::InvalidConfig(format!("创建计时查询失败：{e}")))?;
    let query: ID3D11Query = query.ok_or_else(|| Error::InvalidConfig("计时查询未返回".into()))?;
    // 事件查询在它之前的全部 GPU 工作做完之后才变为可用
    let wait_gpu = || unsafe {
        context.End(&query);
        context.Flush();
        while context.GetData(&query, None, 0, 0).is_err() {
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    // 与采集后端一样轮转使用帧纹理环
    let mut ring_next = 0;
    let mut convert = || {
        let index = ring_next;
        ring_next = (index + 1) % converter.output_views.len();
        blt_to(&converter, index, None)
    };
    convert()?;
    wait_gpu();
    let started = std::time::Instant::now();
    for _ in 0..iterations.max(1) {
        convert()?;
    }
    wait_gpu();
    let batched_ms = started.elapsed().as_secs_f32() * 1000.0 / iterations.max(1) as f32;
    // 逐次等待：每次转换后都等 GPU 做完再开始下一次（看单次的真实时延）
    let singles = iterations.div_ceil(4).clamp(1, 30);
    let started = std::time::Instant::now();
    for _ in 0..singles {
        convert()?;
        wait_gpu();
    }
    let single_ms = started.elapsed().as_secs_f32() * 1000.0 / singles as f32;
    let started = std::time::Instant::now();
    wait_gpu();
    Ok((
        batched_ms,
        single_ms,
        started.elapsed().as_secs_f32() * 1000.0,
    ))
}

/// 在设备之间 / 设备内整张拷贝 BGRA 纹理。
pub(crate) fn copy_resource(src: &ID3D11Texture2D, dst: &ID3D11Texture2D) -> Result<()> {
    let src: ID3D11Resource = src
        .cast()
        .map_err(|e| Error::InvalidConfig(format!("源纹理转资源失败：{e}")))?;
    let dst: ID3D11Resource = dst
        .cast()
        .map_err(|e| Error::InvalidConfig(format!("目标纹理转资源失败：{e}")))?;
    // 拷贝走共享设备的上下文：两个纹理都在共享设备上（中转纹理的读端也是）
    unsafe {
        SharedDevice::get()
            .map_err(Error::InvalidConfig)?
            .context()
            .CopyResource(&dst, &src)
    };
    Ok(())
}

/// 把视频处理器输入视图的内容转换到输出纹理环第 `index` 张（硬件转换 + 缩放）。`overlay`
/// 是这一帧要叠上去的指针：当第二路输入，按 alpha 混在桌面上，落在算好的位置。
pub(crate) fn blt_to(
    converter: &VideoConverter,
    index: usize,
    overlay: Option<&PointerOverlay>,
) -> Result<()> {
    let Some(output_view) = converter.output_views.get(index) else {
        return Err(Error::InvalidConfig("NV12 帧纹理环缺失".into()));
    };
    blt_into(converter, output_view, overlay)
}

/// [`blt_to`] 的本体：转到一个指定的输出视图上（静止快照也从这里走，输出是 BGRA）。
fn blt_into(
    converter: &VideoConverter,
    output_view: &ID3D11VideoProcessorOutputView,
    overlay: Option<&PointerOverlay>,
) -> Result<()> {
    unsafe {
        if let Some(overlay) = overlay {
            let (processor, context) = (&converter.processor, &converter.context);
            context.VideoProcessorSetStreamFrameFormat(
                processor,
                POINTER_STREAM,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            context.VideoProcessorSetStreamColorSpace1(
                processor,
                POINTER_STREAM,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            context.VideoProcessorSetStreamAutoProcessingMode(
                processor,
                POINTER_STREAM,
                windows::Win32::Foundation::FALSE,
            );
            context.VideoProcessorSetStreamSourceRect(
                processor,
                POINTER_STREAM,
                windows::Win32::Foundation::TRUE,
                Some(&overlay.placement.source),
            );
            context.VideoProcessorSetStreamDestRect(
                processor,
                POINTER_STREAM,
                windows::Win32::Foundation::TRUE,
                Some(&overlay.placement.dest),
            );
            // 按 alpha 混在桌面上：指针图像是直通 alpha
            context.VideoProcessorSetStreamAlpha(
                processor,
                POINTER_STREAM,
                windows::Win32::Foundation::TRUE,
                1.0,
            );
        }
    }
    let stream = |view: &ID3D11VideoProcessorInputView| D3D11_VIDEO_PROCESSOR_STREAM {
        Enable: windows::Win32::Foundation::TRUE,
        OutputIndex: 0,
        InputFrameOrField: 0,
        PastFrames: 0,
        FutureFrames: 0,
        ppPastSurfaces: std::ptr::null_mut(),
        pInputSurface: std::mem::ManuallyDrop::new(Some(view.clone())),
        ppFutureSurfaces: std::ptr::null_mut(),
        ppPastSurfacesRight: std::ptr::null_mut(),
        pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
        ppFutureSurfacesRight: std::ptr::null_mut(),
    };
    // 没有指针就只给一路；数组里多出来的那一路不传过去
    let mut streams = [
        stream(&converter.input_view),
        overlay.map_or_else(D3D11_VIDEO_PROCESSOR_STREAM::default, |o| stream(&o.view)),
    ];
    let count = 1 + usize::from(overlay.is_some());
    let blit_result = unsafe {
        let result = converter.context.VideoProcessorBlt(
            &converter.processor,
            output_view,
            0,
            &streams[..count],
        );
        // 流结构里的输入表面是我们克隆出来的引用，视频处理器用完就还回去——不然每帧漏一个
        // 引用计数（以前这里靠不释放躲过 double-release，引用就一直在涨）
        for stream in &mut streams[..count] {
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
        }
        result
    };
    blit_result.map_err(|e| Error::InvalidConfig(format!("色彩转换失败：{e}")))
}

/// 给一张纹理建视频处理器的输出视图。
fn create_output_view(
    converter: &VideoConverter,
    output: &ID3D11Texture2D,
) -> Result<ID3D11VideoProcessorOutputView> {
    let mut view = None;
    // SAFETY: 纹理和枚举器都是有效对象，输出指针指向一个合法的 Option
    unsafe {
        converter.video_device.CreateVideoProcessorOutputView(
            output,
            &converter.enumerator,
            &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            },
            Some(&mut view),
        )
    }
    .map_err(|e| Error::InvalidConfig(format!("输出视图创建失败：{e}")))?;
    view.ok_or_else(|| Error::InvalidConfig("视频处理器视图未返回".into()))
}

/// 把视频处理器刚写好的 BGRA 输出读回成一帧 CPU 图像（行紧密排列）。
///
/// SAFETY: 调用方保证 `output` 上的转换已经提交到 `context`，`staging` 和它同尺寸。
unsafe fn read_back_bgra(
    context: &ID3D11DeviceContext,
    output: &ID3D11Texture2D,
    staging: &ID3D11Texture2D,
    size: (u32, u32),
) -> Result<CpuFrame> {
    let source: ID3D11Resource = output
        .cast()
        .map_err(|e| Error::InvalidConfig(format!("快照输出纹理转资源失败：{e}")))?;
    let target: ID3D11Resource = staging
        .cast()
        .map_err(|e| Error::InvalidConfig(format!("快照读回纹理转资源失败：{e}")))?;
    context.CopyResource(&target, &source);
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    context
        .Map(&target, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        .map_err(|e| Error::Capture {
            recoverable: true,
            msg: format!("静止快照读回失败：{e}"),
        })?;
    let row_bytes = size.0 as usize * 4;
    let pitch = mapped.RowPitch as usize;
    let mut data = vec![0u8; row_bytes * size.1 as usize];
    for (row, line) in data.chunks_mut(row_bytes).enumerate() {
        // SAFETY: 映射期间每行 `pitch` 字节可读，`pitch` 不小于 `row_bytes`，共 `size.1` 行
        line.copy_from_slice(std::slice::from_raw_parts(
            (mapped.pData as *const u8).add(row * pitch),
            row_bytes,
        ));
    }
    context.Unmap(&target, 0);
    Ok(CpuFrame {
        width: size.0,
        height: size.1,
        format: PixelFormat::Bgra8,
        stride: size.0 * 4,
        data,
    })
}

/// 诊断：验证「指针叠在画面上」这条合成路径，读回四个位置的亮度：指针不在的地方、指针不透明
/// 的地方、半透明的地方、全透明的地方。纯灰 128 的桌面上叠一张 8×8 的白色指针（左 4 列不
/// 透明、中 3 列 alpha 128、最右一列全透明），按 BT.709 有限范围四处的亮度该是
/// 126 / 235 / 181 / 126 上下。不依赖桌面内容，锁屏时也能跑。
///
/// 四处都对得上才算过：过不了说明这台显卡的视频处理器不按 alpha 混第二路输入，
/// 「使用被控端鼠标」时指针会画错——把它报出来，别让用户以为是自己看花了。
pub fn pointer_overlay_self_check() -> std::result::Result<[u8; 4], String> {
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

    const WIDTH: u32 = 320;
    const HEIGHT: u32 = 180;
    const GRAY: u8 = 128;
    // 指针左上角落在 (100, 60)
    const AT: (i32, i32) = (100, 60);

    let shared = SharedDevice::get().map_err(|e| e.to_string())?;
    let device = shared.device();
    let context = shared.context();
    let video_context: ID3D11VideoContext1 = shared
        .context()
        .cast()
        .map_err(|e| format!("上下文无视频接口：{e}"))?;
    let desktop = create_bgra_texture(&device, WIDTH, HEIGHT, 0).map_err(|e| e.to_string())?;
    let gray: Vec<u8> = [GRAY, GRAY, GRAY, 255u8]
        .iter()
        .copied()
        .cycle()
        .take((WIDTH * HEIGHT * 4) as usize)
        .collect();
    let desktop_resource: ID3D11Resource = desktop.cast().map_err(|e| e.to_string())?;
    unsafe {
        context.UpdateSubresource(
            &desktop_resource,
            0,
            None,
            gray.as_ptr().cast(),
            WIDTH * 4,
            0,
        )
    };
    let nv12 = shared
        .create_nv12_texture(WIDTH, HEIGHT)
        .map_err(|e| e.to_string())?;
    let frame_rate = DXGI_RATIONAL {
        Numerator: 60,
        Denominator: 1,
    };
    let converter = unsafe {
        create_converter(
            &device,
            &video_context,
            &desktop,
            std::slice::from_ref(&nv12),
            &D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputWidth: WIDTH,
                InputHeight: HEIGHT,
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: frame_rate,
                OutputFrameRate: frame_rate,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                OutputWidth: WIDTH,
                OutputHeight: HEIGHT,
            },
        )
    }
    .map_err(|e| e.to_string())?;
    // 8×8 的白色指针：左边 4 列不透明、中间 3 列 alpha 128、最后一列全透明（行优先存放）
    let mut bgra = Vec::with_capacity(8 * 8 * 4);
    for _row in 0..8 {
        for col in 0..8 {
            let alpha = match col {
                0..=3 => 255,
                4..=6 => 128,
                _ => 0,
            };
            bgra.extend_from_slice(&[255, 255, 255, alpha]);
        }
    }
    let image = rc_win32core::cursor::CursorImage {
        width: 8,
        height: 8,
        hotspot_x: 0,
        hotspot_y: 0,
        bgra,
    };
    let (view, srv) = upload_pointer(&converter, &image).map_err(|e| e.to_string())?;
    let placement = pointer_placement(
        (8, 8),
        (0, 0),
        AT,
        (WIDTH as i32, HEIGHT as i32),
        (WIDTH as i32, HEIGHT as i32),
    )
    .ok_or("指针落点算不出来")?;
    let overlay = PointerOverlay {
        view,
        srv,
        cursor_size: (8, 8),
        placement,
        rect: RawRect {
            left: AT.0,
            top: AT.1,
            right: AT.0 + 8,
            bottom: AT.1 + 8,
        },
        shape_id: image.shape_id(),
    };
    blt_to(&converter, 0, Some(&overlay)).map_err(|e| e.to_string())?;

    // 读回：NV12 → 暂存纹理 → CPU
    let mut staging = None;
    unsafe {
        device.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: WIDTH,
                Height: HEIGHT,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            },
            None,
            Some(&mut staging),
        )
    }
    .map_err(|e| format!("创建读回暂存纹理失败：{e}"))?;
    let staging = staging.ok_or("读回暂存纹理未返回")?;
    let nv12_resource: ID3D11Resource = nv12.cast().map_err(|e| e.to_string())?;
    let staging_resource: ID3D11Resource = staging.cast().map_err(|e| e.to_string())?;
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    let sample = unsafe {
        context.CopyResource(&staging_resource, &nv12_resource);
        context
            .Map(&staging_resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("读回映射失败：{e}"))?;
        let base = mapped.pData as *const u8;
        let pitch = mapped.RowPitch as usize;
        let luma = |x: i32, y: i32| *base.add(y as usize * pitch + x as usize);
        // 桌面里指针不在的地方 / 指针不透明的那几列 / 半透明的那几列 / 全透明的那一列
        let samples = [
            luma(20, 20),
            luma(AT.0 + 1, AT.1 + 4),
            luma(AT.0 + 5, AT.1 + 4),
            luma(AT.0 + 7, AT.1 + 4),
        ];
        context.Unmap(&staging_resource, 0);
        samples
    };
    Ok(sample)
}

/// 在 `device` 上建一张 BGRA 纹理（`misc_flags`：跨设备共享时传 `D3D11_RESOURCE_MISC_SHARED`）。
pub(crate) fn create_bgra_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    misc_flags: u32,
) -> Result<ID3D11Texture2D> {
    let mut texture = None;
    unsafe {
        device.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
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
                MiscFlags: misc_flags,
            },
            None,
            Some(&mut texture),
        )
    }
    .map_err(|e| Error::InvalidConfig(format!("创建 BGRA 纹理失败：{e}")))?;
    texture.ok_or_else(|| Error::InvalidConfig("BGRA 纹理未返回".into()))
}

/// 诊断：验证跨设备中转链路（采集专用设备 → 共享纹理 → 共享设备 → NV12）。
///
/// 在采集专用设备上写一张纯灰 BGRA 纹理，走与真实帧完全相同的路径搬到共享设备并转换成
/// NV12，读回中心像素，返回（亮度，U）。不依赖桌面内容，锁屏 / 熄屏时也能跑。
pub fn relay_self_check() -> std::result::Result<(u8, u8), String> {
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

    const WIDTH: u32 = 320;
    const HEIGHT: u32 = 180;
    const GRAY: u8 = 128;

    let mut source = DuplicationSource::new(0).map_err(|e| e.to_string())?;
    let src = create_bgra_texture(&source.device, WIDTH, HEIGHT, 0).map_err(|e| e.to_string())?;
    let pixels: Vec<u8> = [GRAY, GRAY, GRAY, 255u8]
        .iter()
        .copied()
        .cycle()
        .take((WIDTH * HEIGHT * 4) as usize)
        .collect();
    let src_resource: ID3D11Resource = src.cast().map_err(|e| e.to_string())?;
    unsafe {
        source.context.UpdateSubresource(
            &src_resource,
            0,
            None,
            pixels.as_ptr().cast(),
            WIDTH * 4,
            0,
        )
    };
    source
        .ensure_relay(WIDTH, HEIGHT)
        .map_err(|e| e.to_string())?;
    let writer = source
        .relay
        .as_ref()
        .ok_or("中转纹理尚未创建")?
        .writer
        .clone();
    // 与真实帧一样：在采集专用设备上拷进中转纹理，等它写完，再交给共享设备
    let writer_resource: ID3D11Resource = writer.cast().map_err(|e| e.to_string())?;
    unsafe { source.context.CopyResource(&writer_resource, &src_resource) };
    source.wait_gpu();
    let reader = source.relay_reader().map_err(|e| e.to_string())?;

    let shared = SharedDevice::get().map_err(|e| e.to_string())?;
    let device = shared.device();
    let context = shared.context();
    let bgra = create_bgra_texture(&device, WIDTH, HEIGHT, 0).map_err(|e| e.to_string())?;
    let reader_resource: ID3D11Resource = reader.cast().map_err(|e| e.to_string())?;
    let bgra_resource: ID3D11Resource = bgra.cast().map_err(|e| e.to_string())?;
    unsafe { context.CopyResource(&bgra_resource, &reader_resource) };
    let nv12 = shared
        .create_nv12_texture(WIDTH, HEIGHT)
        .map_err(|e| e.to_string())?;
    let video_context: ID3D11VideoContext1 = shared
        .context()
        .cast()
        .map_err(|e| format!("上下文无视频接口：{e}"))?;
    let frame_rate = DXGI_RATIONAL {
        Numerator: 60,
        Denominator: 1,
    };
    let converter = unsafe {
        create_converter(
            &device,
            &video_context,
            &bgra,
            std::slice::from_ref(&nv12),
            &D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputWidth: WIDTH,
                InputHeight: HEIGHT,
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: frame_rate,
                OutputFrameRate: frame_rate,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                OutputWidth: WIDTH,
                OutputHeight: HEIGHT,
            },
        )
    }
    .map_err(|e| e.to_string())?;
    blt_to(&converter, 0, None).map_err(|e| e.to_string())?;

    // 读回：NV12 → 暂存纹理 → CPU
    let mut staging = None;
    unsafe {
        device.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: WIDTH,
                Height: HEIGHT,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            },
            None,
            Some(&mut staging),
        )
    }
    .map_err(|e| format!("创建读回暂存纹理失败：{e}"))?;
    let staging = staging.ok_or("读回暂存纹理未返回")?;
    let nv12_resource: ID3D11Resource = nv12.cast().map_err(|e| e.to_string())?;
    let staging_resource: ID3D11Resource = staging.cast().map_err(|e| e.to_string())?;
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    let sample = unsafe {
        context.CopyResource(&staging_resource, &nv12_resource);
        context
            .Map(&staging_resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("读回映射失败：{e}"))?;
        let base = mapped.pData as *const u8;
        let pitch = mapped.RowPitch as usize;
        let luma = *base.add((HEIGHT / 2) as usize * pitch + (WIDTH / 2) as usize);
        let chroma = *base
            .add(HEIGHT as usize * pitch + (HEIGHT / 4) as usize * pitch + (WIDTH / 2) as usize);
        context.Unmap(&staging_resource, 0);
        (luma, chroma)
    };
    Ok(sample)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_with(tag: u8) -> CpuFrame {
        CpuFrame {
            width: 1,
            height: 1,
            format: PixelFormat::Bgra8,
            stride: 4,
            data: vec![tag; 4],
        }
    }

    #[test]
    fn still_snapshot_is_requested_then_served_then_taken_once() {
        let still = StillSnapshot::default();
        // 会话线程第一次来要：留下请求，这一拍空手回去
        assert!(still.snapshot_still_frame().is_none());
        assert!(still.requested.load(Ordering::Acquire));
        // 采集线程看到请求、取走，抓好放进盒子
        assert!(still.requested.swap(false, Ordering::AcqRel));
        *still.frame.lock().unwrap() = Some(frame_with(7));
        // 会话线程来取：拿到抓好的那张，不重复下请求
        let served = still.snapshot_still_frame().expect("抓好的一张");
        assert_eq!(served.data, vec![7; 4]);
        assert!(!still.requested.load(Ordering::Acquire));
        // 只发一次：再来就是下新请求
        assert!(still.snapshot_still_frame().is_none());
        assert!(still.requested.load(Ordering::Acquire));
    }

    #[test]
    fn a_still_snapshot_goes_stale_when_the_desktop_moves() {
        let still = StillSnapshot::default();
        *still.frame.lock().unwrap() = Some(frame_with(1));
        // 桌面动了：抓好的旧画面作废，不能贴到新画面上
        still.discard();
        assert!(still.snapshot_still_frame().is_none());
    }

    /// 实机：静止快照的读回（桌面经视频处理器缩到一半、输出 BGRA）。
    /// `cargo test -p rc-capture-win still_snapshot -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn still_snapshot_scales_and_reads_back() {
        let [corner, center] = still_snapshot_self_check().expect("自检跑完");
        eprintln!("静止快照自检：四角 {corner:?} / 正中 {center:?}（期望 128 / 255）");
        for (name, pixel, want) in [("四角", corner, 128), ("正中", center, 255)] {
            for channel in pixel {
                assert!(
                    (i16::from(channel) - want).abs() <= 2,
                    "{name}处 {pixel:?}，期望 {want}"
                );
            }
        }
    }

    /// 实机：指针叠加的合成（视频处理器第二路输入按 alpha 混）。
    /// `cargo test -p rc-capture-win pointer_overlay -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn pointer_overlay_blends_by_alpha() {
        let samples = pointer_overlay_self_check().expect("自检跑完");
        eprintln!("指针叠加自检：桌面 {} / 不透明 {} / 半透明 {} / 全透明 {}（期望 126 / 235 / 181 / 126）", samples[0], samples[1], samples[2], samples[3]);
        let near = |got: u8, want: i32| (i32::from(got) - want).abs() <= 12;
        assert!(near(samples[0], 126), "桌面处 {}/126", samples[0]);
        assert!(near(samples[1], 235), "不透明处 {}/235", samples[1]);
        assert!(near(samples[2], 181), "半透明处 {}/181", samples[2]);
        assert!(near(samples[3], 126), "全透明处 {}/126", samples[3]);
    }

    #[test]
    fn pointer_placement_scales_and_clips() {
        let full = pointer_placement((32, 32), (4, 4), (100, 60), (320, 180), (320, 180)).unwrap();
        assert_eq!(
            full.dest,
            RECT {
                left: 96,
                top: 56,
                right: 128,
                bottom: 88
            }
        );
        assert_eq!(
            full.source,
            RECT {
                left: 0,
                top: 0,
                right: 32,
                bottom: 32
            }
        );
        // 流缩到一半：指针跟着缩，位置按比例
        let scaled = pointer_placement((32, 32), (4, 4), (100, 60), (320, 180), (160, 90)).unwrap();
        assert_eq!(
            scaled.dest,
            RECT {
                left: 48,
                top: 28,
                right: 64,
                bottom: 44
            }
        );
        assert_eq!(
            scaled.source,
            RECT {
                left: 0,
                top: 0,
                right: 32,
                bottom: 32
            }
        );
        // 伸出左上角：露出来的 30×31 画在 (0,0)，取图区域扣掉画面外的 2 列 1 行
        let corner = pointer_placement((32, 32), (4, 4), (2, 3), (320, 180), (320, 180)).unwrap();
        assert_eq!(
            corner.dest,
            RECT {
                left: 0,
                top: 0,
                right: 30,
                bottom: 31
            }
        );
        assert_eq!(
            corner.source,
            RECT {
                left: 2,
                top: 1,
                right: 32,
                bottom: 32
            }
        );
        // 伸出右下角同理
        let far = pointer_placement((32, 32), (0, 0), (310, 170), (320, 180), (320, 180)).unwrap();
        assert_eq!(
            far.dest,
            RECT {
                left: 310,
                top: 170,
                right: 320,
                bottom: 180
            }
        );
        assert_eq!(
            far.source,
            RECT {
                left: 0,
                top: 0,
                right: 10,
                bottom: 10
            }
        );
        // 整张在画面外
        assert!(pointer_placement((32, 32), (0, 0), (400, 60), (320, 180), (320, 180)).is_none());
        assert!(pointer_placement((32, 32), (0, 0), (-40, 60), (320, 180), (320, 180)).is_none());
    }

    #[test]
    fn negotiated_resolution_is_clamped_to_the_desktop_and_even() {
        let desktop = (3840, 2160);
        assert_eq!(output_size(None, 3840, 2160), desktop);
        assert_eq!(
            output_size(Some(Resolution::new(1920, 1080)), 3840, 2160),
            (1920, 1080)
        );
        // 协商分辨率比桌面还大：不放大，输出桌面原尺寸
        assert_eq!(
            output_size(Some(Resolution::new(4096, 2160)), 3840, 2160),
            desktop
        );
        // 奇数尺寸取偶
        assert_eq!(
            output_size(Some(Resolution::new(1919, 1079)), 3840, 2160),
            (1918, 1078)
        );
    }
}
