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
use std::time::{Duration, Instant};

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
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_DESC, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_MOVE_RECT,
};

use crate::cross_gpu::{FrameRelay, SameGpuRelay};
use crate::dirty::{self, Change, RawMove, RawRect};
use crate::dxgi_recovery::{
    HelperReturnDebounce, RecoveryAction, RecoveryBackoff, SilentHealGate, SilentHealPreconditions,
};
use crate::helper_client::{
    default_arrow_cursor_image, HelperCaptureClient, HelperFrameData, HelperFrameOutcome,
};
use crate::nv12_ring::Nv12Guard;
pub(crate) use crate::nv12_ring::{Nv12Ring, NV12_RING};
use crate::DxgiConfig;

/// 重复帧判定阈值：AccumulatedFrames == 0 视为无内容更新。
const NO_CONTENT_FRAMES: u32 = 0;
/// 锁屏 / 熄屏状态的查询间隔（两种查询都是系统调用，不必每帧都查）。
const STATE_POLL_INTERVAL_US: u64 = 250_000;

/// 可恢复的采集错误（资源问题按「重建可解决」上报，不拆会话）。
fn recoverable(msg: impl Into<String>) -> Error {
    Error::Capture {
        recoverable: true,
        msg: msg.into(),
    }
}

/// 判断目标采集显示器是否属于本进程托管的虚拟显示器（兼容 `display == 0` 指向无头主虚拟屏的场景）。
fn target_is_managed_virtual_display(display: u32) -> bool {
    if display != 0 {
        return rc_vdd_win::registry::is_managed_display_id(display);
    }
    let managed = rc_vdd_win::registry::snapshot();
    if managed.is_empty() {
        return false;
    }
    if let Some(primary) = crate::displays::primary_device_name() {
        if managed
            .iter()
            .any(|r| r.device_name.eq_ignore_ascii_case(&primary))
        {
            return true;
        }
    }
    managed.iter().any(|r| r.is_main)
}

/// 目标采集显示器是否因物理显示器熄屏而应进入挂起态（托管虚拟屏不受物理显示器电源态阻塞）。
fn target_display_is_asleep(display: u32) -> bool {
    rc_win32core::display_is_asleep() && !target_is_managed_virtual_display(display)
}

/// 纹理尺寸。
pub(crate) fn texture_size(texture: &ID3D11Texture2D) -> (u32, u32) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    (desc.Width, desc.Height)
}

/// 三态采集源：正常桌面 0 ms 直采 / 锁屏与 UAC 经 Session N 桌面辅助器零拷贝 / 熄屏或便携锁屏挂起。
enum CaptureSource {
    /// 正常未锁屏交互桌面（99% 场景）：独立采集设备直采，0.00 ms 额外开销。
    Direct(DuplicationSource),
    /// 锁屏 / UAC 安全桌面：经 `desktop-helper` 3 槽只读 NT 共享纹理（或匿名 SHM）零拷贝采集。
    Helper(HelperCaptureClient),
    /// 显示器熄屏，或便携无服务模式处于锁屏/UAC：干净挂起等待唤醒或解锁。
    Suspended,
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

/// 跨设备中转纹理：采集专用设备写、目标编码设备读（自检与 WGC 同卡复用）。
pub(crate) struct Relay {
    /// 采集专用设备上的写端。
    pub(crate) writer: ID3D11Texture2D,
    /// 共享/编码设备上的读端。
    pub(crate) reader: ID3D11Texture2D,
}

impl Relay {
    /// 在 `device` 上建一张可共享的 BGRA 纹理，并在指定 `encode_device` 上打开它。
    pub(crate) fn new_on(
        device: &ID3D11Device,
        encode_device: &SharedDevice,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let inner = SameGpuRelay::new(device, encode_device, width, height)?;
        Ok(Self {
            writer: inner.writer,
            reader: inner.reader,
        })
    }
}

/// 桌面复制源：显示器所属 GPU 的采集专用设备 + duplication + 同卡/跨卡中转桥。
///
/// 字段声明顺序有意将子 COM 对象（`duplication` / `relay` / `done_query`）置于父对象
/// （`output` / `context` / `device`）之前，确保析构时严格先释放子接口再释放设备。
struct DuplicationSource {
    same_gpu: bool,
    duplication: Option<IDXGIOutputDuplication>,
    /// 中转桥（同卡零拷贝共享纹理 / 跨卡双 Staging 桥，随桌面尺寸重建）。
    relay: Option<FrameRelay>,
    /// 用来等本设备 GPU 工作做完的事件查询。
    done_query: ID3D11Query,
    output: IDXGIOutput1,
    context: ID3D11DeviceContext,
    device: ID3D11Device,
    desc: DXGI_OUTDUPL_DESC,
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
    /// 在目标显示器实际所属 GPU 上建立独立采集设备并创建 duplication；
    /// 当显示器所属 GPU 与 `encode_device` 一致时走零拷贝共享纹理，不一致时自动启用跨卡 Staging 桥接。
    fn new(display: u32, encode_device: &Arc<SharedDevice>) -> Result<Self> {
        if rc_win32core::is_prelogin_mode() {
            return Err(recoverable(
                "登录前受限模式禁止 Direct 桌面直采，必须经 desktop-helper 采集",
            ));
        }
        let (output, output_luid) = crate::displays::open_output_with_luid(display)?;
        let encode_luid = encode_device.adapter_info().luid;
        let mut same_gpu = encode_device.kind() == rc_d3d11::DeviceKind::Hardware
            && output_luid != 0
            && output_luid == encode_luid;
        let (device, context) = if same_gpu {
            let device = encode_device
                .open_isolated_device()
                .map_err(Error::InvalidConfig)?;
            let context = unsafe { device.GetImmediateContext() }
                .map_err(|e| Error::InvalidConfig(format!("取采集设备上下文失败：{e}")))?;
            (device, context)
        } else {
            let display_index = display;
            match rc_d3d11::open_isolated_device_by_luid(output_luid) {
                Ok(pair) => {
                    tracing::info!(
                        display_id = display_index,
                        capture_luid = format_args!("0x{output_luid:016x}"),
                        encode_luid = format_args!("0x{encode_luid:016x}"),
                        encode_gpu = %encode_device.adapter_info().description,
                        "[capture] 显示器与目标编码显卡不在同一 GPU，启用跨显卡 Staging 帧桥接"
                    );
                    pair
                }
                Err(luid_err) => {
                    // IddCx 间接虚拟显示适配器（如 Parsec VDD）在部分 WDDM 配置下无独立 D3D11 渲染设备，
                    // 由主编码 GPU 渲染合成：回退至编码设备的独立隔离 D3D11 设备建 DuplicateOutput。
                    tracing::info!(
                        display_id = display_index,
                        capture_luid = format_args!("0x{output_luid:016x}"),
                        encode_luid = format_args!("0x{encode_luid:016x}"),
                        "[capture] 按输出 LUID 创建采集设备失败（{luid_err}），回退编码卡独立隔离设备"
                    );
                    let device = encode_device
                        .open_isolated_device()
                        .map_err(|e| Error::InvalidConfig(format!("{luid_err}；回退失败：{e}")))?;
                    let context = unsafe { device.GetImmediateContext() }
                        .map_err(|e| Error::InvalidConfig(format!("取采集设备上下文失败：{e}")))?;
                    same_gpu = encode_device.kind() == rc_d3d11::DeviceKind::Hardware;
                    (device, context)
                }
            }
        };
        let duplication = unsafe { output.DuplicateOutput(&device) }
            .map_err(|e| Error::InvalidConfig(format!("DuplicateOutput 失败：{e}")))?;
        let desc = unsafe { duplication.GetDesc() };
        // 变量名不能叫 `display`：`tracing` 宏把它当成自己的 `field::display` 简写
        let display_index = display;
        tracing::info!(
            "[capture] DXGI duplication 已建立：{}x{}（显示器 {}，{}）",
            desc.ModeDesc.Width,
            desc.ModeDesc.Height,
            display_index,
            if same_gpu {
                "同卡零拷贝"
            } else {
                "跨卡桥接"
            }
        );
        let done_query = rc_d3d11::create_event_query(&device).map_err(Error::InvalidConfig)?;
        Ok(Self {
            same_gpu,
            duplication: Some(duplication),
            relay: None,
            done_query,
            output,
            context,
            device,
            desc,
            dirty_meta: Vec::new(),
            move_meta: Vec::new(),
            frames_served: 0,
        })
    }

    /// 当前桌面图像描述（尺寸等）。
    fn desc(&self) -> DXGI_OUTDUPL_DESC {
        self.desc
    }

    /// 确保中转桥与桌面尺寸一致。
    fn ensure_relay(
        &mut self,
        encode_device: &Arc<SharedDevice>,
        width: u32,
        height: u32,
    ) -> Result<()> {
        if self
            .relay
            .as_ref()
            .is_some_and(|relay| relay.size() == (width, height))
        {
            return Ok(());
        }
        self.relay = Some(FrameRelay::new(
            &self.device,
            encode_device,
            self.same_gpu,
            width,
            height,
        )?);
        Ok(())
    }

    /// 将当前中转桥中的最新桌面帧搬入编码设备的 `dst_bgra`（同卡零拷贝 / 跨卡双 Staging）。
    fn transfer_relay_to_bgra(
        &self,
        encode_device: &SharedDevice,
        dst_bgra: &ID3D11Texture2D,
    ) -> Result<()> {
        let relay = self
            .relay
            .as_ref()
            .ok_or_else(|| Error::InvalidConfig("中转纹理尚未创建".into()))?;
        relay.transfer_to_encode_bgra(&self.context, encode_device, dst_bgra)
    }

    /// 等到下一帧桌面更新并搬进中转纹理。返回桌面尺寸、这一帧的变化区域和指针状态。
    ///
    /// `pointer_frames`：要不要「桌面没动、指针动了」的帧。要画指针的话得要——不然桌面静止时
    /// 画面里的指针不会动；不画时照旧丢掉（铁律 2：鼠标-only 更新不产帧）。
    ///
    /// `Ok(None)`：超时、无内容更新，或访问丢失（此时置 `invalidation`）。
    fn acquire_into_relay(
        &mut self,
        encode_device: &Arc<SharedDevice>,
        timeout: Duration,
        invalidation: &mut Option<InvalidationReason>,
        pointer_frames: bool,
        diag: &CaptureDiagCounters,
    ) -> Result<Option<AcquiredFrame>> {
        let Some(duplication) = self.duplication.as_ref() else {
            *invalidation = Some(InvalidationReason::AccessLost);
            return Ok(None);
        };
        let timeout_ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        let acquired =
            unsafe { duplication.AcquireNextFrame(timeout_ms, &mut info, &mut resource) };
        if let Err(err) = acquired {
            let code = err.code();
            if code == DXGI_ERROR_WAIT_TIMEOUT {
                return Ok(None);
            }
            if code == DXGI_ERROR_ACCESS_LOST {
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
        let copied = self.copy_to_relay(encode_device, resource.as_ref(), &info);
        // duplication 帧必须立即释放（契约：句柄仅到下一次采集）
        if let Some(duplication) = self.duplication.as_ref() {
            let _ = unsafe { duplication.ReleaseFrame() };
        }
        let Some(size) = copied? else {
            if !pointer_frames {
                diag.filtered_empty_dirty.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
            // 桌面还是中转纹理里那一张；若重建后尚未收到过任何桌面帧（relay == None），
            // 则没有底图可叠加指针，直接跳过等待首帧桌面内容，绝不返回致命错误。
            let Some(relay) = self.relay.as_ref() else {
                diag.filtered_empty_dirty.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            };
            return Ok(Some(AcquiredFrame {
                size: relay.size(),
                change: Change::Known(Vec::new()),
                desktop_updated: false,
                pointer,
            }));
        };
        self.wait_gpu()?;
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
        let Some(duplication) = self.duplication.as_ref() else {
            return Change::Unknown;
        };
        // TotalMetadataBufferSize 是这一帧全部元数据（移动矩形 + 脏矩形 + 指针形状）的字节数，
        // 两次读各给它这么大一定够（微软示例的做法）
        let capacity = info.TotalMetadataBufferSize;
        // SAFETY: 缓冲按 capacity 字节分配，两次读都不超过它；duplication 活着且正持有这一帧
        let (moved, dirty_count) = unsafe {
            (
                read_meta(
                    duplication,
                    capacity,
                    &mut self.move_meta,
                    IDXGIOutputDuplication::GetFrameMoveRects,
                ),
                read_meta(
                    duplication,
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
        encode_device: &Arc<SharedDevice>,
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
        self.ensure_relay(encode_device, width, height)?;
        let relay = self
            .relay
            .as_ref()
            .ok_or_else(|| Error::InvalidConfig("中转纹理尚未创建".into()))?;
        let src: ID3D11Resource = desktop
            .cast()
            .map_err(|e| recoverable(format!("DXGI 桌面帧转资源失败：{e}")))?;
        let dst: ID3D11Resource = relay
            .capture_writer()
            .cast()
            .map_err(|e| recoverable(format!("中转纹理转资源失败：{e}")))?;
        unsafe { self.context.CopyResource(&dst, &src) };
        Ok(Some((width, height)))
    }

    /// 等本设备的 GPU 工作做完：中转纹理写完，编码设备那侧才能读（复用 `rc_d3d11::wait_gpu_query`）。
    fn wait_gpu(&self) -> Result<()> {
        unsafe {
            self.context.End(&self.done_query);
            self.context.Flush();
        }
        rc_d3d11::wait_gpu_query(&self.context, &self.done_query, Duration::from_millis(200))
            .map_err(|e| recoverable(format!("DXGI GPU 写入同步失败：{e}")))
    }

    /// 检查当前 `IDXGIOutput1` 所属 `IDXGIFactory1` 是否仍为最新显示拓扑（冷路径）。
    fn is_factory_current(&self) -> bool {
        let Ok(adapter) = (unsafe { self.output.GetParent::<IDXGIAdapter1>() }) else {
            return false;
        };
        let Ok(factory) = (unsafe { adapter.GetParent::<IDXGIFactory1>() }) else {
            return false;
        };
        unsafe { factory.IsCurrent().as_bool() }
    }

    /// 先释放旧 duplication 与中转纹理，再在当前设备/输出上原地重建（契约 C5）。
    ///
    /// 若 DXGI factory 已过期或原地 `DuplicateOutput` 失败，直接返回 `Err`，由调用方先彻底
    /// `drop(self)` 再执行 `DuplicationSource::new` 整源重建，杜绝新旧 duplication 并发冲突。
    fn rebuild_in_place(&mut self) -> Result<()> {
        // 新的 duplication：下一帧的变化区域又按全屏算，同时先彻底释放旧 duplication 与中转纹理。
        self.frames_served = 0;
        self.duplication = None;
        self.relay = None;
        if !self.is_factory_current() {
            return Err(recoverable(
                "DXGI factory 已过期，需重新枚举输出并重建采集设备",
            ));
        }
        let duplication = unsafe { self.output.DuplicateOutput(&self.device) }.map_err(|err| {
            recoverable(format!(
                "DuplicateOutput 原地重建失败（0x{:08x}）：{err}",
                err.code().0 as u32
            ))
        })?;
        self.desc = unsafe { duplication.GetDesc() };
        self.duplication = Some(duplication);
        Ok(())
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

/// 指针纹理缓存项（按 `shape_id` 复用，保留热点供辅助器缺省光标回退）。
type CachedCursorOverlay = (
    u64,
    ID3D11VideoProcessorInputView,
    ID3D11ShaderResourceView,
    (u32, u32),
    (i32, i32),
);

/// DXGI Desktop Duplication 采集后端（支持正常直采 / 锁屏 UAC 桌面辅助器 / 挂起三态无缝切换）。
pub struct DxgiBackend {
    cfg: DxgiConfig,
    display: DisplayInfo,
    seq: u64,
    /// 三态采集源（正常直采 / 安全桌面辅助器 / 挂起）。
    source: CaptureSource,
    bgra_copy: Option<ID3D11Texture2D>,
    /// NV12 帧纹理环（每帧一张，含全生命周期槽位占位守卫；尺寸变化时整组重建）。
    nv12_ring: Option<Nv12Ring>,
    converter: Option<VideoConverter>,
    shader_converter: Option<crate::csc::ShaderConverter>,
    /// 指针图像的输入视图与着色器视图，按形状标识复用（形状没变就不重传纹理）。
    overlay: Option<CachedCursorOverlay>,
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
    /// 自上次（重）建以来是否还没出过帧（首帧日志、静止快照门控与 0 帧防风暴判定共用）。
    awaiting_first_frame: bool,
    /// 最近一帧交出去时报的变化区域（编码输入尺寸的像素坐标），见 [`CaptureBackend::last_dirty_rects`]。
    last_dirty_rects: Vec<Rect>,
    /// 变化区域的链条还连着：上一帧取出来之后成功交出去了，所以这一帧的变化区域接得上。
    change_chain_ok: bool,
    /// 采集层无锁诊断计数器（core v0.2.26：供 1 秒帧级对账调试日志读取）。
    diag: Arc<CaptureDiagCounters>,
    /// 重建退避与重复日志折叠器（彻底消除 250/s 访问丢失日志风暴）。
    recovery: RecoveryBackoff,
    /// 正常桌面瞬态 `ACCESS_LOST` 静默自愈门控（2 秒冷却 + 独立 5 秒日志折叠）。
    silent_heal: SilentHealGate,
    /// `Helper → Direct` 300 ms 稳定防抖器（防 UAC/锁屏切换期抖动震荡）。
    return_debounce: HelperReturnDebounce,
    /// 本轮采集源建立后已成功交付的帧数（纯诊断字段，冷路径日志使用）。
    frames_since_rebuild: u64,
    /// 本轮采集失效恢复的起点时间（首帧交付后归零并输出 `recovery_ms`）。
    recovery_started_at: Option<Instant>,
    /// 本轮采集失效期间的重建尝试次数（首帧交付后归零）。
    recovery_attempts: u32,
    /// 最近一次建立采集源的路径标签（纯诊断字段）。
    last_rebuild_path: &'static str,
    /// 静默自愈已为新分辨率建好 `Direct` 采集源，仅待 `HostPipeline::rebuild()` 确认并上报 `CapMsg::Rebuilt`。
    silent_healed_resolution_pending: bool,
    /// 本次被控会话锁定的编码 D3D11 设备（声明在纹理/转换器之后，保证 COM 析构顺序安全）。
    encode_device: Arc<SharedDevice>,
    /// 会话级编码设备代际引用计数守卫（Drop 在全部 GPU 资源释放之后执行）。
    _encode_pin: rc_d3d11::EncodeDevicePinGuard,
}

impl DxgiBackend {
    /// 初始化三态采集后端：
    /// - 熄屏：进入 `Suspended` + `SessionLocked`（交给 `io_pump` 点亮唤醒）；
    /// - 锁屏 / UAC：优先连接 Session N `desktop-helper` 立即以真实硬编管线出帧；无服务便携模式回退 `Suspended`；
    /// - 正常桌面：直接建本进程 `DuplicationSource`（0.00 ms 额外开销）。
    pub fn new(cfg: DxgiConfig) -> Result<Self> {
        let encode_pin = rc_d3d11::pin_encode_device().map_err(Error::InvalidConfig)?;
        let encode_device = Arc::clone(encode_pin.device());
        let (source, display, invalidation) = if target_display_is_asleep(cfg.display) {
            let info = crate::displays::display_info_for(cfg.display).unwrap_or(DisplayInfo {
                id: DisplayId(cfg.display),
                resolution: Resolution::new(1920, 1080),
                scale: 1.0,
                hdr: false,
            });
            tracing::info!("[capture] 初始检测到显示器熄屏：进入挂起态等待亮屏唤醒");
            (
                CaptureSource::Suspended,
                info,
                Some(InvalidationReason::SessionLocked),
            )
        } else if rc_win32core::is_prelogin_mode() || rc_win32core::is_secure_desktop_or_locked() {
            match HelperCaptureClient::connect(cfg.display, cfg.shows_cursor, &encode_device) {
                Ok(helper) => {
                    let info = DisplayInfo {
                        id: DisplayId(cfg.display),
                        resolution: Resolution::new(helper.width(), helper.height()),
                        scale: 1.0,
                        hdr: false,
                    };
                    tracing::info!(
                        "[capture] 锁屏/安全桌面冷启动：已接入 desktop-helper（{}x{}）",
                        helper.width(),
                        helper.height()
                    );
                    (CaptureSource::Helper(helper), info, None)
                }
                Err(err) => {
                    let info =
                        crate::displays::display_info_for(cfg.display).unwrap_or(DisplayInfo {
                            id: DisplayId(cfg.display),
                            resolution: Resolution::new(1920, 1080),
                            scale: 1.0,
                            hdr: false,
                        });
                    tracing::info!(
                        "[capture] 锁屏/安全桌面且 desktop-helper 不可达（便携模式）：挂起待解锁（{err}）"
                    );
                    (
                        CaptureSource::Suspended,
                        info,
                        Some(InvalidationReason::SessionLocked),
                    )
                }
            }
        } else {
            match DuplicationSource::new(cfg.display, &encode_device) {
                Ok(src) => {
                    let desc = src.desc();
                    let info = DisplayInfo {
                        id: DisplayId(cfg.display),
                        resolution: Resolution::new(desc.ModeDesc.Width, desc.ModeDesc.Height),
                        scale: 1.0,
                        hdr: false,
                    };
                    (CaptureSource::Direct(src), info, None)
                }
                Err(_) if rc_win32core::is_secure_desktop_or_locked_fresh() => {
                    // 启动瞬间恰好切入锁屏/UAC（绕过 50 ms 微缓存实时复检）：自动切换 Helper 或便携挂起，绝不降级假后端
                    match HelperCaptureClient::connect(
                        cfg.display,
                        cfg.shows_cursor,
                        &encode_device,
                    ) {
                        Ok(helper) => {
                            let info = DisplayInfo {
                                id: DisplayId(cfg.display),
                                resolution: Resolution::new(helper.width(), helper.height()),
                                scale: 1.0,
                                hdr: false,
                            };
                            (CaptureSource::Helper(helper), info, None)
                        }
                        Err(_) => {
                            let info = crate::displays::display_info_for(cfg.display).unwrap_or(
                                DisplayInfo {
                                    id: DisplayId(cfg.display),
                                    resolution: Resolution::new(1920, 1080),
                                    scale: 1.0,
                                    hdr: false,
                                },
                            );
                            (
                                CaptureSource::Suspended,
                                info,
                                Some(InvalidationReason::SessionLocked),
                            )
                        }
                    }
                }
                Err(err) => return Err(err),
            }
        };

        Ok(Self {
            cfg,
            display,
            seq: 0,
            source,
            bgra_copy: None,
            nv12_ring: None,
            converter: None,
            shader_converter: None,
            overlay: None,
            drawn: None,
            last_overlay: None,
            still: Arc::new(StillSnapshot::default()),
            still_textures: None,
            invalidation,
            state_checked_at_us: None,
            awaiting_first_frame: true,
            last_dirty_rects: Vec::new(),
            change_chain_ok: false,
            diag: Arc::new(CaptureDiagCounters::default()),
            recovery: RecoveryBackoff::new(),
            silent_heal: SilentHealGate::new(),
            return_debounce: HelperReturnDebounce::new(),
            frames_since_rebuild: 0,
            recovery_started_at: None,
            recovery_attempts: 0,
            last_rebuild_path: "init",
            silent_healed_resolution_pending: false,
            encode_device,
            _encode_pin: encode_pin,
        })
    }

    /// 丢弃全部帧相关的 GPU 资源（duplication 重建 / 尺寸变化时调用）。
    fn drop_frame_resources(&mut self) {
        self.converter = None;
        self.shader_converter = None;
        self.nv12_ring = None;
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

    /// 确保 BGRA 拷贝纹理 / NV12 帧纹理环 / 视频处理器与当前桌面尺寸一致；返回是否发生了重建。
    fn ensure_pools(&mut self, width: u32, height: u32) -> Result<bool> {
        let size_ok = self
            .bgra_copy
            .as_ref()
            .is_some_and(|texture| texture_size(texture) == (width, height));
        if size_ok {
            return Ok(false);
        }
        self.drop_frame_resources();
        let shared = Arc::clone(&self.encode_device);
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
        let nv12_vec = (0..NV12_RING)
            .map(|_| shared.create_nv12_texture(out_width, out_height))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Error::InvalidConfig)?;
        let nv12_arr: [ID3D11Texture2D; NV12_RING] = nv12_vec
            .try_into()
            .map_err(|_| Error::InvalidConfig("NV12 纹理环长度不匹配".into()))?;
        let nv12_ring = Nv12Ring::new(nv12_arr);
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
        let converter = unsafe {
            create_converter(
                &device,
                &context,
                &bgra,
                nv12_ring.textures(),
                &content_desc,
            )?
        };
        let shader_converter =
            if matches!(PerfFlags::from_env().csc_backend, CscBackendPref::Shader) {
                match crate::csc::ShaderConverter::new(
                    &device,
                    &shared.context(),
                    &bgra,
                    nv12_ring.textures(),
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
        self.nv12_ring = Some(nv12_ring);
        self.converter = Some(converter);
        self.shader_converter = shader_converter;
        Ok(true)
    }

    /// 编码设备上：将已经写入 `self.bgra_copy` 的桌面帧（加上可选指针）转换并缩放至下一张 NV12 帧纹理。
    ///
    /// 若全部 8 个环槽位均仍在邮箱/编码队列/编码器在途中，返回 `Ok(None)` 跳过本帧，绝不覆写活跃 GPU 纹理。
    fn convert_bgra_to_nv12(
        &mut self,
        overlay: Option<&PointerOverlay>,
    ) -> Result<Option<Nv12Guard>> {
        let Some(converter) = self.converter.as_ref() else {
            return Err(Error::InvalidConfig("视频处理器缺失".into()));
        };
        let Some(ring) = self.nv12_ring.as_mut() else {
            return Err(Error::InvalidConfig("NV12 帧纹理环缺失".into()));
        };
        let shared = &self.encode_device;
        let Some((index, guard)) = ring.acquire_free(shared.in_flight_textures()) else {
            return Ok(None);
        };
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
        Ok(Some(guard))
    }

    /// 这一帧要画的指针：
    /// - `explicit_image` 为 `Some`（辅助器新上报形状）或 `Direct` 态读取系统光标；
    /// - `allow_fallback == true`（`Helper` 态）时，若无新形状优先复用缓存 `self.overlay`，
    ///   缓存亦为空时回退内置 16×16 默认箭头，确保锁屏/UAC 指针永不隐身。
    fn pointer_overlay(
        &mut self,
        pointer: PointerSample,
        frame: (u32, u32),
        output: (u32, u32),
        explicit_image: Option<rc_win32core::cursor::CursorImage>,
        allow_fallback: bool,
    ) -> Result<Option<PointerOverlay>> {
        // Helper 态先消费并缓存随帧下发的光标形状，即使本帧 pointer.visible == false 也不丢弃，
        // 避免与辅助器侧 last_cursor_shape_id 去重状态永久失步。
        if allow_fallback {
            if let Some(image) = explicit_image {
                let shape_id = image.shape_id();
                let hotspot = (image.hotspot_x, image.hotspot_y);
                let already_cached =
                    matches!(&self.overlay, Some((known, ..)) if *known == shape_id);
                if !already_cached {
                    let converter = self
                        .converter
                        .as_ref()
                        .ok_or_else(|| Error::InvalidConfig("视频处理器缺失".into()))?;
                    let (view, srv) = upload_pointer(&self.encode_device, converter, &image)?;
                    self.overlay =
                        Some((shape_id, view, srv, (image.width, image.height), hotspot));
                }
            }
        }
        if !pointer.visible {
            return Ok(None);
        }

        let (shape_id, view, srv, cursor_size, hotspot) = if allow_fallback {
            if let Some((shape_id, view, srv, size, hotspot)) = &self.overlay {
                (*shape_id, view.clone(), srv.clone(), *size, *hotspot)
            } else {
                let fallback = default_arrow_cursor_image();
                let shape_id = fallback.shape_id();
                let hotspot = (fallback.hotspot_x, fallback.hotspot_y);
                let converter = self
                    .converter
                    .as_ref()
                    .ok_or_else(|| Error::InvalidConfig("视频处理器缺失".into()))?;
                let (view, srv) = upload_pointer(&self.encode_device, converter, &fallback)?;
                let size = (fallback.width, fallback.height);
                self.overlay = Some((shape_id, view.clone(), srv.clone(), size, hotspot));
                (shape_id, view, srv, size, hotspot)
            }
        } else {
            let Some(cursor) = rc_win32core::cursor::current_cursor() else {
                return Ok(None);
            };
            let Some(image) = cursor.image else {
                return Ok(None);
            };
            let shape_id = image.shape_id();
            let hotspot = (image.hotspot_x, image.hotspot_y);
            match &self.overlay {
                Some((known, view, srv, size, _)) if *known == shape_id => {
                    (shape_id, view.clone(), srv.clone(), *size, hotspot)
                }
                _ => {
                    let converter = self
                        .converter
                        .as_ref()
                        .ok_or_else(|| Error::InvalidConfig("视频处理器缺失".into()))?;
                    let (view, srv) = upload_pointer(&self.encode_device, converter, &image)?;
                    let size = (image.width, image.height);
                    self.overlay = Some((shape_id, view.clone(), srv.clone(), size, hotspot));
                    (shape_id, view, srv, size, hotspot)
                }
            }
        };

        let Some(placement) = pointer_placement(
            (cursor_size.0 as i32, cursor_size.1 as i32),
            hotspot,
            (pointer.x, pointer.y),
            (frame.0 as i32, frame.1 as i32),
            (output.0 as i32, output.1 as i32),
        ) else {
            return Ok(None);
        };
        let rect = RawRect {
            left: (pointer.x - hotspot.0).max(0),
            top: (pointer.y - hotspot.1).max(0),
            right: (pointer.x - hotspot.0 + cursor_size.0 as i32).min(frame.0 as i32),
            bottom: (pointer.y - hotspot.1 + cursor_size.1 as i32).min(frame.1 as i32),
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

    /// 有静止快照的请求就抓一张（三态统一直接读取已落盘的 `self.bgra_copy`，无自拷贝且受首帧门控）。
    fn serve_still_snapshot(&mut self) -> Result<()> {
        if !self.still.requested.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        // 挂起 / 资源未就绪 / 重建后尚未出过首帧：没有有效画面可抓，让 core 100 ms 后重试
        if self.invalidation.is_some()
            || self.converter.is_none()
            || self.awaiting_first_frame
            || self.bgra_copy.is_none()
        {
            return Ok(());
        }
        match self.read_still_snapshot_from_bgra() {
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

    /// 直接以 `self.bgra_copy`（已绑定为 `converter.input_view`）作为输入，缩放到编码输入尺寸读回 BGRA。
    fn read_still_snapshot_from_bgra(&mut self) -> Result<CpuFrame> {
        let Some(bgra) = self.bgra_copy.as_ref() else {
            return Err(Error::InvalidConfig("BGRA 拷贝纹理缺失".into()));
        };
        let (width, height) = texture_size(bgra);
        let (out_width, out_height) = output_size(self.cfg.resolution, width, height);
        self.ensure_still_textures(out_width, out_height)?;
        let (Some(converter), Some(still)) =
            (self.converter.as_ref(), self.still_textures.as_ref())
        else {
            return Err(Error::InvalidConfig("抓静止快照的资源没建齐".into()));
        };
        let shared = Arc::clone(&self.encode_device);
        let readback = unsafe {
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
        let device = self.encode_device.device();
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

    /// 节流检查显示器熄屏与锁屏/安全桌面切换：
    /// - 显示器熄屏：任意状态下置 `SessionLocked`（触发上层 `mid_session_wake` 亮屏唤醒）；
    /// - `Direct` 态下检测到锁屏/UAC：置 `AccessLost`（经 `HostPipeline` 0 ms `rebuild()` 无缝切 `Helper` + 强制 IDR）。
    fn refresh_state_transition(&mut self) {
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
        if target_display_is_asleep(self.cfg.display) {
            tracing::info!("[capture] 显示器熄屏：采集挂起并通知上层亮屏唤醒");
            self.silent_healed_resolution_pending = false;
            self.invalidation = Some(InvalidationReason::SessionLocked);
            return;
        }
        if matches!(self.source, CaptureSource::Direct(_))
            && rc_win32core::is_secure_desktop_or_locked()
        {
            tracing::info!("[capture] 检测到锁屏/UAC 安全桌面：触发 0 ms 重建切入 desktop-helper");
            self.silent_healed_resolution_pending = false;
            self.invalidation = Some(InvalidationReason::AccessLost);
        }
    }

    /// 标记本次失效为 `AccessLost`（若重建后尚未交付首帧或 1 秒内极短命抖动，同步通知退避器防风暴并折叠日志）。
    fn mark_access_lost(&mut self, log_key: &str, message: &str) {
        let now = Instant::now();
        self.silent_healed_resolution_pending = false;
        self.recovery_started_at.get_or_insert(now);
        self.recovery
            .mark_loss(now, self.awaiting_first_frame, self.frames_since_rebuild);
        if let Some(folded) = self.recovery.should_log(log_key, now) {
            let power = rc_win32core::power::display_power();
            let locked_or_secure = rc_win32core::is_secure_desktop_or_locked();
            let desktop_not_default = rc_win32core::desktop::input_desktop_is_not_default();
            if folded > 0 {
                tracing::info!(
                    "[capture] {message}（此前 5 秒已折叠 {folded} 次；power={power:?}, locked_or_secure={locked_or_secure}, desktop_not_default={desktop_not_default}, awaiting_first_frame={}, frames_since_rebuild={}）",
                    self.awaiting_first_frame,
                    self.frames_since_rebuild
                );
            } else {
                tracing::info!(
                    "[capture] {message}（power={power:?}, locked_or_secure={locked_or_secure}, desktop_not_default={desktop_not_default}, awaiting_first_frame={}, frames_since_rebuild={}）",
                    self.awaiting_first_frame,
                    self.frames_since_rebuild
                );
            }
        }
        self.invalidation = Some(InvalidationReason::AccessLost);
    }

    /// 正常亮屏桌面突发 `DXGI_ERROR_ACCESS_LOST` 时的单次静默自愈（冷路径，不触发上层 `capture_suspended`）。
    ///
    /// 严格门控（经 [`SilentHealGate`] 强制 2 秒冷却且排除熄屏/锁屏/安全桌面/0 帧循环）：
    /// - 先彻底释放旧 `duplication` 与中转纹理后原地重建；若 factory 过期或原地失败，先 `drop` 旧源再整源重建；
    /// - 同分辨率重建成功时保持 `invalidation = None`，下一拍立刻输出全屏脏区新帧，彻底消除 670 ms 冻结与误弹「正在唤醒」；
    /// - 分辨率变化时置 `ResolutionChanged` 通知 `HostPipeline` 更新协商分辨率；
    /// - 自愈失败或新源 0 帧再次失效时，交回 `HostPipeline` + [`RecoveryBackoff`]，绝不自旋、不阻塞停机。
    fn try_silent_direct_self_heal(&mut self) -> bool {
        let now = Instant::now();
        let display_asleep = target_display_is_asleep(self.cfg.display);
        let prelogin_mode = rc_win32core::is_prelogin_mode();
        let locked_or_secure = rc_win32core::is_secure_desktop_or_locked();
        let desktop_not_default = rc_win32core::desktop::input_desktop_is_not_default();
        if !self.silent_heal.try_acquire(
            SilentHealPreconditions {
                awaiting_first_frame: self.awaiting_first_frame,
                display_asleep,
                prelogin_mode,
                locked_or_secure,
                desktop_not_default,
            },
            now,
        ) {
            return false;
        }

        self.recovery_started_at.get_or_insert(now);
        self.recovery_attempts = self.recovery_attempts.saturating_add(1);
        self.recovery.record_rebuild_started(now);
        let prev_frames = self.frames_since_rebuild;
        self.return_debounce.reset();
        self.drop_frame_resources();
        self.forget_changes();

        let existing_direct = match std::mem::replace(&mut self.source, CaptureSource::Suspended) {
            CaptureSource::Direct(src) => src,
            other => {
                self.source = other;
                return false;
            }
        };
        let prev_desc = existing_direct.desc();
        let prev_size = (prev_desc.ModeDesc.Width, prev_desc.ModeDesc.Height);
        let factory_current = existing_direct.is_factory_current();

        let mut src = existing_direct;
        let healed = match src.rebuild_in_place() {
            Ok(()) => Ok((src, "silent_in_place", None)),
            Err(in_place_err) => {
                drop(src);
                // 原地重建失败期间若恰好熄屏或切入锁屏/UAC，立即中止静默自愈，交由正常挂起/Helper 路径处理
                if target_display_is_asleep(self.cfg.display)
                    || rc_win32core::is_secure_desktop_or_locked_fresh()
                {
                    return false;
                }
                DuplicationSource::new(self.cfg.display, &self.encode_device)
                    .map(|fresh| (fresh, "silent_fresh", Some(in_place_err.to_string())))
            }
        };

        match healed {
            Ok((fresh_src, path, fallback_reason)) => {
                let new_desc = fresh_src.desc();
                let new_size = (new_desc.ModeDesc.Width, new_desc.ModeDesc.Height);
                self.display.resolution = Resolution::new(new_size.0, new_size.1);
                self.source = CaptureSource::Direct(fresh_src);
                self.awaiting_first_frame = true;
                self.frames_since_rebuild = 0;
                self.last_rebuild_path = path;
                if new_size != prev_size {
                    self.silent_healed_resolution_pending = true;
                    self.invalidation = Some(InvalidationReason::ResolutionChanged);
                } else {
                    self.silent_healed_resolution_pending = false;
                    self.invalidation = None;
                }
                if let Some(folded) = self.silent_heal.should_log(now) {
                    let power = rc_win32core::power::display_power();
                    let reason_suffix = fallback_reason
                        .as_deref()
                        .map(|r| format!(", fallback_reason={r}"))
                        .unwrap_or_default();
                    let fold_suffix = if folded > 0 {
                        format!("，此前 5 秒已折叠 {folded} 次")
                    } else {
                        String::new()
                    };
                    tracing::info!(
                        "[capture] DXGI ACCESS_LOST 静默自愈完成（path={path}, factory_current={factory_current}, power={power:?}, prev_frames={prev_frames}, size={}x{}→{}x{}{reason_suffix}{fold_suffix}）",
                        prev_size.0,
                        prev_size.1,
                        new_size.0,
                        new_size.1
                    );
                }
                true
            }
            Err(err) => {
                // 正常桌面整源重建也失败：标记 awaiting_first_frame 使随后的 mark_access_lost 进入 25 ms 退避，
                // 避免 HostPipeline 在 0 ms 后立刻重复锤击 DuplicationSource::new。
                self.awaiting_first_frame = true;
                self.frames_since_rebuild = 0;
                if let Some(folded) = self
                    .recovery
                    .should_log("direct_silent_heal_err", Instant::now())
                {
                    tracing::info!(
                        "[capture] DXGI ACCESS_LOST 静默自愈失败，转交管线重建（factory_current={factory_current}, prev_frames={prev_frames}, folded={folded}）：{err}"
                    );
                }
                false
            }
        }
    }

    /// 统一完成指针叠加、BGRA → NV12 转换、脏区缩放与 `CapturedFrame` 封装（`Direct` 与 `Helper` 共用）。
    #[allow(clippy::too_many_arguments)]
    fn finish_frame_from_bgra(
        &mut self,
        width: u32,
        height: u32,
        change: Change,
        desktop_updated: bool,
        pointer: PointerSample,
        explicit_cursor: Option<rc_win32core::cursor::CursorImage>,
        allow_cursor_fallback: bool,
        change_chain_ok: bool,
    ) -> Result<Option<CapturedFrame>> {
        let (out_width, out_height) = output_size(self.cfg.resolution, width, height);
        let overlay = if self.cfg.shows_cursor {
            self.pointer_overlay(
                pointer,
                (width, height),
                (out_width, out_height),
                explicit_cursor,
                allow_cursor_fallback,
            )?
        } else {
            None
        };
        let now_drawn = overlay
            .as_ref()
            .map(|overlay| (overlay.shape_id, overlay.rect));
        if !desktop_updated && now_drawn == self.drawn {
            self.diag
                .filtered_empty_dirty
                .fetch_add(1, Ordering::Relaxed);
            self.change_chain_ok = change_chain_ok;
            self.serve_still_snapshot()?;
            return Ok(None);
        }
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
        let Some(guard) = self.convert_bgra_to_nv12(overlay.as_ref())? else {
            return Ok(None);
        };
        self.drawn = now_drawn;
        self.last_overlay = overlay;
        self.seq += 1;
        self.frames_since_rebuild = self.frames_since_rebuild.saturating_add(1);
        let now_frame = Instant::now();
        if self.awaiting_first_frame {
            self.awaiting_first_frame = false;
            let mode = match &self.source {
                CaptureSource::Direct(_) => "Direct",
                CaptureSource::Helper(_) => "Helper",
                CaptureSource::Suspended => "Suspended",
            };
            if let Some(started) = self.recovery_started_at.take() {
                let recovery_ms = started.elapsed().as_millis();
                let attempts = std::mem::take(&mut self.recovery_attempts);
                let path = self.last_rebuild_path;
                if let Some(folded) = self.recovery.should_log_recovery_first_frame(now_frame) {
                    let fold_suffix = if folded > 0 {
                        format!("，此前 5 秒已折叠 {folded} 次")
                    } else {
                        String::new()
                    };
                    tracing::info!(
                        "[capture] 首帧[{mode}] {width}x{height} → 编码输入 {out_width}x{out_height}（恢复耗时 {recovery_ms} ms，路径={path}，尝试 {attempts} 次{fold_suffix}）"
                    );
                }
            } else {
                tracing::info!(
                    "[capture] 首帧[{mode}] {width}x{height} → 编码输入 {out_width}x{out_height}"
                );
            }
        }
        self.recovery
            .record_frame_delivered(now_frame, self.frames_since_rebuild);
        let change = dirty::to_output(&change, (width, height), (out_width, out_height));
        self.last_dirty_rects.clear();
        self.last_dirty_rects.extend_from_slice(change.rects());
        self.change_chain_ok = true;
        let now_us = rc_win32core::host_time_us();
        let origin = self.cfg.origin_us.unwrap_or(0);
        let ts = now_us.saturating_sub(origin.min(now_us)) as u32;
        self.diag.delivered_frames.fetch_add(1, Ordering::Relaxed);
        let raw_ptr = guard.raw_ptr();
        Ok(Some(CapturedFrame {
            texture: FrameTexture::D3D11(raw_ptr),
            timestamp: rc_types::Timestamp(ts),
            dirty: change.frame_dirty(),
            seq: rc_types::CaptureSeq(self.seq),
            is_repeat: false,
            resource_guard: Some(Arc::new(guard)),
        }))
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

/// 把指针图像传上目标编码显卡，建好视频处理器的输入视图（之后每帧把它当第二路输入叠在桌面上）。
fn upload_pointer(
    shared: &SharedDevice,
    converter: &VideoConverter,
    image: &rc_win32core::cursor::CursorImage,
) -> Result<(ID3D11VideoProcessorInputView, ID3D11ShaderResourceView)> {
    if image.width == 0 || image.height == 0 {
        return Err(Error::InvalidConfig("指针图像是空的".into()));
    }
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
        self.refresh_state_transition();
        if self.invalidation.is_some() {
            return Ok(None);
        }

        match &mut self.source {
            CaptureSource::Suspended => {
                self.invalidation = Some(
                    if target_display_is_asleep(self.cfg.display)
                        || rc_win32core::is_prelogin_mode()
                        || rc_win32core::is_secure_desktop_or_locked()
                    {
                        InvalidationReason::SessionLocked
                    } else {
                        InvalidationReason::AccessLost
                    },
                );
                Ok(None)
            }
            CaptureSource::Direct(source) => {
                let mut access_lost = None;
                let acquired = source.acquire_into_relay(
                    &self.encode_device,
                    timeout,
                    &mut access_lost,
                    self.cfg.shows_cursor,
                    &self.diag,
                );
                if access_lost.is_some() {
                    if self.try_silent_direct_self_heal() {
                        return Ok(None);
                    }
                    self.mark_access_lost(
                        "direct_access_lost",
                        "duplication 访问丢失（锁屏 / 切换桌面 / 显示模式变化），等待重建",
                    );
                    return Ok(None);
                }
                let Some(AcquiredFrame {
                    size: (width, height),
                    change,
                    desktop_updated,
                    pointer,
                }) = acquired?
                else {
                    self.serve_still_snapshot()?;
                    return Ok(None);
                };
                let change_chain_ok = self.change_chain_ok;
                self.change_chain_ok = false;
                let desktop = match &self.source {
                    CaptureSource::Direct(s) => s.desc(),
                    _ => return Ok(None),
                };
                if desktop_updated
                    && (width != desktop.ModeDesc.Width || height != desktop.ModeDesc.Height)
                {
                    tracing::info!("[capture] 显示分辨率变化 → {width}x{height}，等待重建");
                    self.invalidation = Some(InvalidationReason::ResolutionChanged);
                }
                if desktop_updated {
                    self.still.discard();
                }
                let pools_recreated = self.ensure_pools(width, height)?;
                let Some(bgra) = self.bgra_copy.as_ref() else {
                    return Err(Error::InvalidConfig("BGRA 拷贝纹理缺失".into()));
                };
                // 仅桌面实际更新（或池刚重建）时搬运帧，纯指针移动零跨卡 PCIe 传输
                if desktop_updated || pools_recreated {
                    if let CaptureSource::Direct(s) = &self.source {
                        s.transfer_relay_to_bgra(&self.encode_device, bgra)?;
                    }
                }
                self.finish_frame_from_bgra(
                    width,
                    height,
                    change,
                    desktop_updated,
                    pointer,
                    None,
                    false,
                    change_chain_ok,
                )
            }
            CaptureSource::Helper(_) => {
                let (surf_w, surf_h) = match &self.source {
                    CaptureSource::Helper(h) => (h.width(), h.height()),
                    _ => return Ok(None),
                };
                let _ = self.ensure_pools(surf_w, surf_h)?;
                let shared = Arc::clone(&self.encode_device);
                let Some(bgra) = self.bgra_copy.as_ref() else {
                    return Err(Error::InvalidConfig("BGRA 拷贝纹理缺失".into()));
                };
                let outcome = match &mut self.source {
                    CaptureSource::Helper(h) => h.acquire_into_bgra(timeout, bgra, &shared),
                    _ => return Ok(None),
                };
                let outcome = match outcome {
                    Ok(o) => o,
                    Err(err) => {
                        self.mark_access_lost(
                            "helper_ipc_error",
                            &format!("desktop-helper 采帧异常，触发重建：{err}"),
                        );
                        return Ok(None);
                    }
                };
                match outcome {
                    HelperFrameOutcome::Timeout { desktop_is_default } => {
                        if !rc_win32core::is_prelogin_mode()
                            && self.return_debounce.observe(
                                desktop_is_default,
                                rc_win32core::is_secure_desktop_or_locked(),
                                Instant::now(),
                            )
                        {
                            tracing::info!(
                                "[capture] 普通 Default 桌面已稳定 ≥ 300 ms：触发 0 ms 重建切回 Direct 直采"
                            );
                            self.invalidation = Some(InvalidationReason::AccessLost);
                            return Ok(None);
                        }
                        self.serve_still_snapshot()?;
                        Ok(None)
                    }
                    HelperFrameOutcome::AccessLost => {
                        self.mark_access_lost(
                            "helper_access_lost",
                            "desktop-helper 报告桌面切换或访问丢失，等待重建",
                        );
                        Ok(None)
                    }
                    HelperFrameOutcome::Frame(HelperFrameData {
                        width,
                        height,
                        desktop_updated,
                        pointer_visible,
                        pointer_x,
                        pointer_y,
                        cursor_shape,
                        desktop_is_default,
                        change,
                    }) => {
                        self.diag.callbacks_total.fetch_add(1, Ordering::Relaxed);
                        if !rc_win32core::is_prelogin_mode()
                            && self.return_debounce.observe(
                                desktop_is_default,
                                rc_win32core::is_secure_desktop_or_locked(),
                                Instant::now(),
                            )
                        {
                            tracing::info!(
                                "[capture] 普通 Default 桌面已稳定 ≥ 300 ms：交出本帧后切回 Direct 直采"
                            );
                            self.invalidation = Some(InvalidationReason::AccessLost);
                        }
                        if desktop_updated {
                            self.still.discard();
                        }
                        let change_chain_ok = self.change_chain_ok;
                        self.change_chain_ok = false;
                        let pointer = PointerSample {
                            visible: pointer_visible,
                            x: pointer_x,
                            y: pointer_y,
                        };
                        self.finish_frame_from_bgra(
                            width,
                            height,
                            change,
                            desktop_updated,
                            pointer,
                            cursor_shape,
                            true,
                            change_chain_ok,
                        )
                    }
                }
            }
        }
    }

    fn poll_invalidation(&mut self) -> Option<InvalidationReason> {
        self.invalidation
    }

    fn rebuild(&mut self) -> Result<()> {
        let now = Instant::now();
        // 若静默自愈已刚为新分辨率建好 Direct 源，此处直接清零 invalidation 确认给 HostPipeline
        // （触发 CapMsg::Rebuilt(live_res) + 强制 IDR），避免重复销毁并二次创建 IDXGIOutputDuplication。
        if std::mem::take(&mut self.silent_healed_resolution_pending)
            && self.invalidation == Some(InvalidationReason::ResolutionChanged)
            && matches!(self.source, CaptureSource::Direct(_))
            && !target_display_is_asleep(self.cfg.display)
            && !rc_win32core::is_secure_desktop_or_locked_fresh()
        {
            self.invalidation = None;
            return Ok(());
        }

        let resuming = self.invalidation == Some(InvalidationReason::SessionLocked);
        let force_fresh_source = self.recovery.has_zero_frame_failure()
            || matches!(
                self.invalidation,
                Some(InvalidationReason::DisplayChanged | InvalidationReason::DeviceRemoved)
            );
        self.recovery_started_at.get_or_insert(now);
        self.recovery_attempts = self.recovery_attempts.saturating_add(1);
        self.return_debounce.reset();
        self.drop_frame_resources();
        self.forget_changes();

        // 防 250/s 风暴：连续 0 帧或 1 秒内极短命抖动失败先短睡退避（≤ 50 ms），超 2 次交还 HostPipeline 500 ms 可取消退避
        match self.recovery.on_rebuild_enter(now) {
            RecoveryAction::Immediate => {}
            RecoveryAction::SleepThenRetry(delay) => std::thread::sleep(delay),
            RecoveryAction::HandoverToPipeline => {
                self.source = CaptureSource::Suspended;
                self.invalidation = Some(InvalidationReason::AccessLost);
                return Err(recoverable("DXGI 连续 0 帧访问丢失，交由采集管线退避重试"));
            }
        }

        // 1. 显示器熄屏：先释放旧源，保持 SessionLocked 触发上层亮屏唤醒（托管虚拟屏不受物理屏电源态阻塞）
        if target_display_is_asleep(self.cfg.display) {
            self.source = CaptureSource::Suspended;
            self.invalidation = Some(InvalidationReason::SessionLocked);
            return Err(InvalidationReason::SessionLocked
                .to_capture_error("显示器熄屏，采集挂起待亮屏唤醒"));
        }

        // 2. 锁屏 / UAC 安全桌面 / 登录前受限模式：优先接入 Session N desktop-helper；不可达时保持挂起绝不回落 Direct
        if rc_win32core::is_prelogin_mode() || rc_win32core::is_secure_desktop_or_locked() {
            self.source = CaptureSource::Suspended;
            match HelperCaptureClient::connect(
                self.cfg.display,
                self.cfg.shows_cursor,
                &self.encode_device,
            ) {
                Ok(helper) => {
                    self.display.resolution = Resolution::new(helper.width(), helper.height());
                    tracing::info!(
                        "[capture] 已切入 desktop-helper 采集（{}x{}）",
                        helper.width(),
                        helper.height()
                    );
                    self.source = CaptureSource::Helper(helper);
                    self.invalidation = None;
                    self.awaiting_first_frame = true;
                    self.frames_since_rebuild = 0;
                    self.last_rebuild_path = "helper";
                    return Ok(());
                }
                Err(err) => {
                    if let Some(folded) = self
                        .recovery
                        .should_log("helper_unavailable", Instant::now())
                    {
                        tracing::info!(
                            "[capture] 锁屏/UAC 且 desktop-helper 不可达（便携模式挂起，此前折叠 {folded} 次）：{err}"
                        );
                    }
                    self.invalidation = Some(InvalidationReason::SessionLocked);
                    return Err(InvalidationReason::SessionLocked
                        .to_capture_error(format!("锁屏/安全桌面且辅助器不可达：{err}")));
                }
            }
        }

        // 3. 正常未锁屏桌面：若未发生 0 帧失败且原在 Direct 态，则先释放旧 duplication 原地重建；
        //    原地失败或已出现 0 帧失败时，必须先彻底 drop 旧源再整源重建，杜绝新旧 duplication 冲突与陈旧输出卡死。
        let existing_direct = match std::mem::replace(&mut self.source, CaptureSource::Suspended) {
            CaptureSource::Direct(src) => Some(src),
            CaptureSource::Helper(_) | CaptureSource::Suspended => None,
        };
        let rebuilt = match existing_direct {
            Some(mut src) if !force_fresh_source => match src.rebuild_in_place() {
                Ok(()) => Ok((src, "in_place")),
                Err(in_place_err) => {
                    if let Some(folded) = self.recovery.should_log("direct_in_place_fallback", now)
                    {
                        if folded > 0 {
                            tracing::info!(
                                "[capture] 原地重建 duplication 不可复用，释放旧源后整源重建（此前 5 秒已折叠 {folded} 次）：{in_place_err}"
                            );
                        } else {
                            tracing::info!(
                                "[capture] 原地重建 duplication 不可复用，释放旧源后整源重建：{in_place_err}"
                            );
                        }
                    }
                    drop(src);
                    DuplicationSource::new(self.cfg.display, &self.encode_device)
                        .map(|s| (s, "fresh_fallback"))
                }
            },
            other => {
                let path = if force_fresh_source {
                    "fresh_after_zero_frame"
                } else {
                    "fresh_from_other"
                };
                drop(other);
                DuplicationSource::new(self.cfg.display, &self.encode_device).map(|s| (s, path))
            }
        };
        match rebuilt {
            Ok((src, path)) => {
                let desc = src.desc();
                self.display.resolution =
                    Resolution::new(desc.ModeDesc.Width, desc.ModeDesc.Height);
                self.source = CaptureSource::Direct(src);
                self.invalidation = None;
                self.awaiting_first_frame = true;
                self.frames_since_rebuild = 0;
                self.last_rebuild_path = path;
                if resuming {
                    tracing::info!("[capture] 采集恢复：已切回 Direct duplication");
                }
                Ok(())
            }
            Err(err) => {
                // 竞态兜底（绕过 50 ms 微缓存实时复检）：若在 Direct 重建瞬间恰好锁屏/弹 UAC，立刻尝试接入 Helper
                if rc_win32core::is_secure_desktop_or_locked_fresh() {
                    if let Ok(helper) = HelperCaptureClient::connect(
                        self.cfg.display,
                        self.cfg.shows_cursor,
                        &self.encode_device,
                    ) {
                        self.display.resolution = Resolution::new(helper.width(), helper.height());
                        self.source = CaptureSource::Helper(helper);
                        self.invalidation = None;
                        self.awaiting_first_frame = true;
                        self.frames_since_rebuild = 0;
                        self.last_rebuild_path = "helper_race";
                        return Ok(());
                    }
                    self.invalidation = Some(InvalidationReason::SessionLocked);
                    return Err(InvalidationReason::SessionLocked
                        .to_capture_error("锁屏/安全桌面，采集挂起待恢复"));
                }
                let failures = self.recovery.on_rebuild_error();
                if let Some(folded) = self
                    .recovery
                    .should_log("direct_rebuild_err", Instant::now())
                {
                    if folded > 0 {
                        tracing::warn!(
                            "[capture] Direct duplication 重建失败（连续第 {failures} 次，此前折叠 {folded} 次，交由管线退避重试）：{err}"
                        );
                    } else {
                        tracing::warn!(
                            "[capture] Direct duplication 重建失败（连续第 {failures} 次，交由管线退避重试）：{err}"
                        );
                    }
                }
                self.invalidation = Some(InvalidationReason::AccessLost);
                // 必须返回可恢复 Capture 错误（绝不直接透传致命 InvalidConfig），让 HostPipeline 500 ms 退避重试
                Err(InvalidationReason::AccessLost
                    .to_capture_error(format!("Direct duplication 重建失败：{err}")))
            }
        }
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

#[path = "dxgi_self_check.rs"]
mod self_check;
pub use self_check::{
    conversion_gpu_ms, pointer_overlay_self_check, relay_self_check, still_snapshot_self_check,
};

/// 在指定共享设备上下文上整张拷贝 BGRA 纹理。
pub(crate) fn copy_resource_on(
    shared: &SharedDevice,
    src: &ID3D11Texture2D,
    dst: &ID3D11Texture2D,
) -> Result<()> {
    let src: ID3D11Resource = src
        .cast()
        .map_err(|e| Error::InvalidConfig(format!("源纹理转资源失败：{e}")))?;
    let dst: ID3D11Resource = dst
        .cast()
        .map_err(|e| Error::InvalidConfig(format!("目标纹理转资源失败：{e}")))?;
    unsafe { shared.context().CopyResource(&dst, &src) };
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

#[cfg(test)]
#[path = "dxgi_tests.rs"]
mod tests;
