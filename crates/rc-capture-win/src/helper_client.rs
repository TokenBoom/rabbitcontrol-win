//! `DxgiBackend` 消费 Session N `desktop-helper` 的零拷贝采集客户端（FFI 边界模块）。
//!
//! 并发与零泄漏不变量：
//! - 收到 `SurfaceMode::NtHandles { handles: [h0, h1, h2] }` 后，逐个经
//!   `SharedDevice::open_shared_nt_texture` 打开并**无论成功失败均立即 `CloseHandle` 全部 3 个句柄**，
//!   杜绝 NT 句柄泄漏；若任一槽打开失败自动以 `force_shm = true` 降级纯匿名只读共享内存；
//! - 收到 `Frame` 时先在 `SharedDevice` 上 `CopyResource(slot_tex → bgra_copy)` +
//!   `End(read_done_queries[slot_idx]) + Flush()` + `rc_d3d11::wait_gpu_query(..., 200 ms)`，
//!   100% 确认本进程读完该槽位后才可能在下一拍发 `AcquireFrame`，与辅助器 3 槽轮转构成无竞态屏障；
//! - `CrossGpuShm` 严格调用 `validate_shm_dimensions` 校验 `1..=8192` + `checked_mul(w, h, 4) == size_bytes`，
//!   `MapViewOfFile(FILE_MAP_READ, 0, 0, size_bytes)` 后立即 `CloseHandle`，`Drop` 时 `UnmapViewOfFile`；
//! - `Drop` 时尽力向辅助器发 `CaptureStop`（200 ms 超时），让辅助器第一时间释放 GPU 纹理与 duplication。

#![allow(unsafe_code)] // D3D11 / CloseHandle / FileMapping FFI 边界

use std::ffi::c_void;
use std::time::Duration;

use rc_appcore::desktop_ipc::{
    decode_response, desktop_pipe_name, encode_request, validate_shm_dimensions, CursorShapeWire,
    DesktopRequest, DesktopResponse, DirtyRectWire, SurfaceMode,
};
use rc_appcore::named_pipe::{current_session_id, PersistentPipeClient};
use rc_d3d11::{create_event_query, wait_gpu_query, SharedDevice};
use rc_types::{Error, Rect, Result};
use rc_win32core::cursor::CursorImage;
use windows::core::Interface;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Query, ID3D11Resource, ID3D11Texture2D};
use windows::Win32::System::Memory::{
    MapViewOfFile, UnmapViewOfFile, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS,
};

use crate::dirty::Change;

/// 连接桌面辅助器管道超时（毫秒）。
const HELPER_CONNECT_TIMEOUT_MS: u32 = 400;
/// `CaptureStart` 握手超时（毫秒，含辅助器首次建 D3D11 设备 + `DuplicateOutput`）。
const HELPER_START_TIMEOUT_MS: u32 = 1_500;
/// `AcquireFrame` 额外 IPC 往返余量（毫秒，加在 `timeout_ms` 之上）。
const HELPER_FRAME_IPC_SLACK_MS: u32 = 400;
/// GPU 读完共享槽位同步超时（毫秒）。
const GPU_READ_SYNC_TIMEOUT: Duration = Duration::from_millis(200);

/// RAII 句柄关闭守卫（确保任何早退分支均立即 `CloseHandle`）。
struct CloseOnDrop(HANDLE);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// 匿名只读共享内存视图 RAII。
struct ReadOnlyShmView {
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    size_bytes: usize,
}

// SAFETY: ReadOnlyShmView 独占进程内只读文件映射视图所有权，仅在 Drop 时调用一次
// UnmapViewOfFile；Win32 虚拟地址映射归进程共享，跨线程转移独占所有权安全。
unsafe impl Send for ReadOnlyShmView {}

impl Drop for ReadOnlyShmView {
    fn drop(&mut self) {
        if !self.view.Value.is_null() {
            unsafe {
                let _ = UnmapViewOfFile(self.view);
            }
        }
    }
}

enum ClientSurface {
    NtRing {
        slots: [ID3D11Texture2D; 3],
        read_done_queries: [ID3D11Query; 3],
    },
    Shm(ReadOnlyShmView),
}

/// 辅助器单次 `AcquireFrame` 的返回结果。
pub(crate) enum HelperFrameOutcome {
    /// 成功拉取一帧（像素已安全拷贝入调用方提供的 `bgra_copy` 并完成 GPU 读同步）。
    Frame(HelperFrameData),
    /// 静止超时无新帧。
    Timeout { desktop_is_default: bool },
    /// 辅助器报告桌面切换或 duplication 丢失（调用方须触发 `AccessLost → rebuild()`）。
    AccessLost,
}

/// 已拷贝入 `bgra_copy` 的辅助器帧元数据。
pub(crate) struct HelperFrameData {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) desktop_updated: bool,
    pub(crate) pointer_visible: bool,
    pub(crate) pointer_x: i32,
    pub(crate) pointer_y: i32,
    pub(crate) cursor_shape: Option<CursorImage>,
    pub(crate) desktop_is_default: bool,
    pub(crate) change: Change,
}

/// 连接 Session N `desktop-helper` 的持久化采集客户端。
pub(crate) struct HelperCaptureClient {
    pipe: PersistentPipeClient,
    generation: u64,
    width: u32,
    height: u32,
    surface: ClientSurface,
}

impl HelperCaptureClient {
    /// 连接当前会话的 `desktop-helper` 并建立 3 槽只读 NT 共享纹理（失败自动以 `force_shm = true` 兜底）。
    pub(crate) fn connect(display_id: u32, shows_cursor: bool) -> Result<Self> {
        let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
        let pipe_name = desktop_pipe_name(current_session_id());
        let pipe = PersistentPipeClient::connect(&pipe_name, HELPER_CONNECT_TIMEOUT_MS)
            .map_err(|e| recoverable(format!("连接桌面辅助器管道 {pipe_name} 失败：{e}")))?;

        let luid = shared.adapter_info().luid;
        match Self::start_on_pipe(&pipe, &shared, display_id, luid, shows_cursor, false) {
            Ok((generation, width, height, surface)) => Ok(Self {
                pipe,
                generation,
                width,
                height,
                surface,
            }),
            Err(StartFailure::OpenNtFailed(reason)) => {
                tracing::warn!(
                    "[capture] 客户端打开辅助器 NT 共享纹理失败，自动以 force_shm=true 降级重试：{reason}"
                );
                let (generation, width, height, surface) =
                    Self::start_on_pipe(&pipe, &shared, display_id, luid, shows_cursor, true)
                        .map_err(StartFailure::into_error)?;
                Ok(Self {
                    pipe,
                    generation,
                    width,
                    height,
                    surface,
                })
            }
            Err(other) => Err(other.into_error()),
        }
    }

    /// 当前共享表面物理宽度。
    pub(crate) fn width(&self) -> u32 {
        self.width
    }

    /// 当前共享表面物理高度。
    pub(crate) fn height(&self) -> u32 {
        self.height
    }

    /// 向辅助器拉取一帧并把像素安全同步至 `bgra_copy`。
    pub(crate) fn acquire_into_bgra(
        &mut self,
        timeout: Duration,
        bgra_copy: &ID3D11Texture2D,
        shared: &SharedDevice,
    ) -> Result<HelperFrameOutcome> {
        let req_timeout_ms = timeout.as_millis().clamp(1, 50) as u32;
        let req_bytes = encode_request(&DesktopRequest::AcquireFrame {
            timeout_ms: req_timeout_ms,
        })
        .map_err(recoverable)?;
        let raw_reply = self
            .pipe
            .round_trip(&req_bytes, req_timeout_ms + HELPER_FRAME_IPC_SLACK_MS)
            .map_err(|e| recoverable(format!("桌面辅助器 AcquireFrame IPC 失败：{e}")))?;
        let resp = decode_response(&raw_reply).map_err(recoverable)?;

        match resp {
            DesktopResponse::Timeout { desktop_is_default } => {
                Ok(HelperFrameOutcome::Timeout { desktop_is_default })
            }
            DesktopResponse::AccessLost => Ok(HelperFrameOutcome::AccessLost),
            DesktopResponse::Error { message } => {
                Err(recoverable(format!("桌面辅助器采帧错误：{message}")))
            }
            DesktopResponse::Frame {
                generation,
                slot_idx,
                width,
                height,
                desktop_updated,
                pointer_visible,
                pointer_x,
                pointer_y,
                cursor_shape,
                desktop_is_default,
                dirty_rects,
            } => {
                if generation != self.generation || width != self.width || height != self.height {
                    return Ok(HelperFrameOutcome::AccessLost);
                }
                if desktop_updated {
                    self.copy_slot_to_bgra(slot_idx, width, height, bgra_copy, shared)?;
                }
                let cursor_image = cursor_shape.and_then(cursor_wire_to_image);
                let change = dirty_wires_to_change(&dirty_rects, desktop_updated);
                Ok(HelperFrameOutcome::Frame(HelperFrameData {
                    width,
                    height,
                    desktop_updated,
                    pointer_visible,
                    pointer_x,
                    pointer_y,
                    cursor_shape: cursor_image,
                    desktop_is_default,
                    change,
                }))
            }
            other => Err(recoverable(format!(
                "桌面辅助器返回非预期帧响应：{other:?}"
            ))),
        }
    }

    fn copy_slot_to_bgra(
        &self,
        slot_idx: u8,
        width: u32,
        height: u32,
        bgra_copy: &ID3D11Texture2D,
        shared: &SharedDevice,
    ) -> Result<()> {
        let dst_res: ID3D11Resource = bgra_copy
            .cast()
            .map_err(|e| recoverable(format!("bgra_copy 转资源失败：{e}")))?;
        let ctx = shared.context();
        match &self.surface {
            ClientSurface::NtRing {
                slots,
                read_done_queries,
            } => {
                let idx = usize::from(slot_idx);
                if idx >= slots.len() {
                    return Err(recoverable(format!("辅助器返回非法槽位号 {slot_idx}")));
                }
                let src_res: ID3D11Resource = slots[idx]
                    .cast()
                    .map_err(|e| recoverable(format!("共享纹理槽转资源失败：{e}")))?;
                unsafe {
                    ctx.CopyResource(&dst_res, &src_res);
                    ctx.End(&read_done_queries[idx]);
                    ctx.Flush();
                }
                // 确认共享设备读完本槽后才允许发下一次 AcquireFrame，彻底消除跨进程写读竞态
                wait_gpu_query(&ctx, &read_done_queries[idx], GPU_READ_SYNC_TIMEOUT)
                    .map_err(|e| recoverable(format!("等待共享纹理读同步失败：{e}")))?;
                Ok(())
            }
            ClientSurface::Shm(shm) => {
                let row_bytes = (width as usize)
                    .checked_mul(4)
                    .ok_or_else(|| recoverable("共享内存行字节数溢出"))?;
                let total_bytes = row_bytes
                    .checked_mul(height as usize)
                    .ok_or_else(|| recoverable("共享内存总字节数溢出"))?;
                if total_bytes > shm.size_bytes {
                    return Err(recoverable("共享内存帧尺寸超出已映射容量"));
                }
                unsafe {
                    ctx.UpdateSubresource(&dst_res, 0, None, shm.view.Value, row_bytes as u32, 0);
                    ctx.Flush();
                }
                Ok(())
            }
        }
    }

    fn start_on_pipe(
        pipe: &PersistentPipeClient,
        shared: &SharedDevice,
        display_id: u32,
        client_adapter_luid: u64,
        shows_cursor: bool,
        force_shm: bool,
    ) -> std::result::Result<(u64, u32, u32, ClientSurface), StartFailure> {
        let req_bytes = encode_request(&DesktopRequest::CaptureStart {
            display_id,
            client_adapter_luid,
            shows_cursor,
            force_shm,
        })
        .map_err(StartFailure::Fatal)?;
        let raw_reply = pipe
            .round_trip(&req_bytes, HELPER_START_TIMEOUT_MS)
            .map_err(|e| StartFailure::Fatal(format!("CaptureStart IPC 失败：{e}")))?;
        let resp = decode_response(&raw_reply).map_err(StartFailure::Fatal)?;

        let DesktopResponse::SurfaceReady {
            generation,
            width,
            height,
            mode,
        } = resp
        else {
            return Err(StartFailure::Fatal(format!(
                "CaptureStart 未返回 SurfaceReady：{resp:?}"
            )));
        };

        match mode {
            SurfaceMode::NtHandles { handles } => {
                // 无论哪一槽失败，都必须把 3 个远端复制过来的句柄全部 CloseHandle，零泄漏！
                let guards = [
                    CloseOnDrop(raw_u64_to_handle(handles[0])),
                    CloseOnDrop(raw_u64_to_handle(handles[1])),
                    CloseOnDrop(raw_u64_to_handle(handles[2])),
                ];
                let mut opened = Vec::with_capacity(3);
                for (idx, g) in guards.iter().enumerate() {
                    let tex = shared
                        .open_shared_nt_texture(g.0)
                        .map_err(|e| StartFailure::OpenNtFailed(format!("槽位 {idx}：{e}")))?;
                    opened.push(tex);
                }
                // 全部 OpenSharedResource1 完成后立刻释放 3 个 NT 句柄（纹理本身由 COM 引用保活）
                drop(guards);

                let device = shared.device();
                let q0 = create_event_query(&device).map_err(StartFailure::Fatal)?;
                let q1 = create_event_query(&device).map_err(StartFailure::Fatal)?;
                let q2 = create_event_query(&device).map_err(StartFailure::Fatal)?;
                let slots: [ID3D11Texture2D; 3] = opened
                    .try_into()
                    .map_err(|_| StartFailure::Fatal("NT 共享槽位数量异常".to_string()))?;
                Ok((
                    generation,
                    width,
                    height,
                    ClientSurface::NtRing {
                        slots,
                        read_done_queries: [q0, q1, q2],
                    },
                ))
            }
            SurfaceMode::CrossGpuShm {
                mapping_handle,
                size_bytes,
            } => {
                // 先接管句柄保证任何校验失败也会 CloseHandle
                let mapping_guard = CloseOnDrop(raw_u64_to_handle(mapping_handle));
                let validated_bytes = validate_shm_dimensions(width, height, size_bytes)
                    .map_err(StartFailure::Fatal)?;
                if mapping_guard.0.is_invalid() {
                    return Err(StartFailure::Fatal(
                        "辅助器返回无效共享内存句柄".to_string(),
                    ));
                }
                let view =
                    unsafe { MapViewOfFile(mapping_guard.0, FILE_MAP_READ, 0, 0, validated_bytes) };
                // MapViewOfFile 完成后立刻关闭映射句柄（视图有效直至 UnmapViewOfFile）
                drop(mapping_guard);
                if view.Value.is_null() {
                    return Err(StartFailure::Fatal(
                        "MapViewOfFile(FILE_MAP_READ) 失败".to_string(),
                    ));
                }
                Ok((
                    generation,
                    width,
                    height,
                    ClientSurface::Shm(ReadOnlyShmView {
                        view,
                        size_bytes: validated_bytes,
                    }),
                ))
            }
        }
    }
}

impl Drop for HelperCaptureClient {
    fn drop(&mut self) {
        if let Ok(req) = encode_request(&DesktopRequest::CaptureStop) {
            let _ = self.pipe.round_trip(&req, 200);
        }
    }
}

enum StartFailure {
    OpenNtFailed(String),
    Fatal(String),
}

impl StartFailure {
    fn into_error(self) -> Error {
        match self {
            StartFailure::OpenNtFailed(m) | StartFailure::Fatal(m) => recoverable(m),
        }
    }
}

fn recoverable(msg: impl Into<String>) -> Error {
    Error::Capture {
        recoverable: true,
        msg: msg.into(),
    }
}

fn raw_u64_to_handle(raw: u64) -> HANDLE {
    HANDLE(raw as usize as *mut c_void)
}

fn cursor_wire_to_image(wire: CursorShapeWire) -> Option<CursorImage> {
    wire.validate().ok()?;
    Some(CursorImage {
        width: wire.width,
        height: wire.height,
        hotspot_x: wire.hotspot_x,
        hotspot_y: wire.hotspot_y,
        bgra: wire.bgra,
    })
}

pub(crate) fn dirty_wires_to_change(rects: &[DirtyRectWire], desktop_updated: bool) -> Change {
    if !desktop_updated {
        return Change::Known(Vec::new());
    }
    if rects.is_empty() {
        return Change::Unknown;
    }
    Change::Known(
        rects
            .iter()
            .map(|r| Rect {
                x: r.x,
                y: r.y,
                width: r.width,
                height: r.height,
            })
            .collect(),
    )
}

/// 内置 16×16 直通 BGRA 默认箭头光标（仅在锁屏/UAC 初期辅助器尚未读到系统光标形状且本地无缓存时兜底，
/// 确保「使用被控端鼠标」模式下指针绝不隐身）。
pub(crate) fn default_arrow_cursor_image() -> CursorImage {
    const W: usize = 16;
    const H: usize = 16;
    // 简洁白色填充 + 黑色描边标准斜箭头
    #[rustfmt::skip]
    const PATTERN: [&str; H] = [
        "B...............",
        "BB..............",
        "BWB.............",
        "BWWB............",
        "BWWWB...........",
        "BWWWWB..........",
        "BWWWWWB.........",
        "BWWWWWWB........",
        "BWWWWWWWB.......",
        "BWWWWWWWWB......",
        "BWWWWWBBBB......",
        "BWWBWWB.........",
        "BWB.BWWB........",
        "BB..BWWB........",
        ".....BWB........",
        "......BB........",
    ];
    let mut bgra = vec![0u8; W * H * 4];
    for (y, row) in PATTERN.iter().enumerate() {
        for (x, ch) in row.bytes().enumerate() {
            let offset = (y * W + x) * 4;
            match ch {
                b'B' => bgra[offset..offset + 4].copy_from_slice(&[0, 0, 0, 255]),
                b'W' => bgra[offset..offset + 4].copy_from_slice(&[255, 255, 255, 255]),
                _ => {}
            }
        }
    }
    CursorImage {
        width: W as u32,
        height: H as u32,
        hotspot_x: 0,
        hotspot_y: 0,
        bgra,
    }
}

#[cfg(test)]
#[path = "helper_client_tests.rs"]
mod tests;
