//! `desktop-helper` 唯一常驻无窗采集线程（`rc-helper-capture`）。
//!
//! 核心不变量：
//! - 全进程仅有一条 `rc-helper-capture` 线程持有 `!Send` 的 [`InputDesktopGuard`]、独立 D3D11 设备
//!   与 `IDXGIOutputDuplication`，彻底杜绝跨线程 `SetThreadDesktop` 冲突与双 duplication 争抢；
//! - 3 槽共享纹理严格配置 `MiscFlags = D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE`、
//!   `BindFlags = D3D11_BIND_SHADER_RESOURCE`（不带 `RENDER_TARGET`）、`DXGI_SHARED_RESOURCE_READ`；
//! - 所有跨进程 `DuplicateHandle` 复制的远端句柄立即交由 [`RemoteHandleGuard`] 管理，
//!   仅当 `SurfaceReady` 确认送达管道后才置 `delivered = true`，否则 `Drop` 时自动调用
//!   `DUPLICATE_CLOSE_SOURCE` 原子回收目标进程内孤儿句柄；
//! - 跨 GPU / FL10.0 / `force_shm` 时透明降级至纯匿名只读 `FILE_MAP_READ` 共享内存（按 `RowPitch` 逐行紧打包）；
//! - 每次写帧完成后必经 `rc_d3d11::wait_gpu_query` 确认落盘显存再回复客户端；无连接时 GPU 资源归零。

#![allow(unsafe_code)] // D3D11 / DXGI / FileMapping / DuplicateHandle FFI 边界

use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, DuplicateHandle, DUPLICATE_CLOSE_SOURCE, DUPLICATE_HANDLE_OPTIONS,
    DUPLICATE_SAME_ACCESS, HANDLE, INVALID_HANDLE_VALUE, RECT,
};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Query, ID3D11Resource, ID3D11Texture2D,
    D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter1, IDXGIOutputDuplication, IDXGIResource1, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_SHARED_RESOURCE_READ,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_READ, FILE_MAP_WRITE,
    MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};
use windows::Win32::System::Threading::GetCurrentProcess;

use rc_appcore::desktop_ipc::{
    CursorShapeWire, DesktopRequest, DesktopResponse, DirtyRectWire, SurfaceMode,
    MAX_CURSOR_DIMENSION, MAX_DESKTOP_DIMENSION,
};
use rc_d3d11::{create_event_query, open_isolated_device_by_luid, wait_gpu_query};
use rc_win32core::cursor::current_cursor;
use rc_win32core::desktop::{input_desktop_is_not_default, DesktopSwitch, InputDesktopGuard};

use super::prelogin_gate::PreloginGate;
use crate::security::{AuthenticatedClient, OwnedProcessHandle};

/// GPU 写帧完成同步超时（毫秒）。
const GPU_WRITE_SYNC_TIMEOUT: Duration = Duration::from_millis(200);
/// 每帧最多附带的脏矩形数量上限。
const MAX_DIRTY_RECTS: usize = 64;

/// 跨进程远端句柄 RAII 回滚守卫：未标记 `delivered` 前析构会自动在目标进程内原子关闭该句柄。
pub struct RemoteHandleGuard {
    target_proc: Arc<AuthenticatedClient>,
    remote_handle: HANDLE,
    delivered: bool,
}

// SAFETY: `target_proc` 为 `Arc<AuthenticatedClient>`（`Send + Sync`），`remote_handle` 仅由唯一守卫在 Drop 释放。
unsafe impl Send for RemoteHandleGuard {}

impl RemoteHandleGuard {
    /// 创建远端句柄回滚守卫。
    pub fn new(target_proc: Arc<AuthenticatedClient>, remote_handle: HANDLE) -> Self {
        Self {
            target_proc,
            remote_handle,
            delivered: false,
        }
    }

    /// 获取目标进程内的句柄整数值（供序列化至 `SurfaceReady`）。
    pub fn as_u64(&self) -> u64 {
        self.remote_handle.0 as usize as u64
    }

    /// 标记已安全移交至管道，Drop 时不再执行 `DUPLICATE_CLOSE_SOURCE` 回滚。
    pub fn mark_delivered(&mut self) {
        self.delivered = true;
    }
}

impl Drop for RemoteHandleGuard {
    fn drop(&mut self) {
        if !self.delivered && !self.remote_handle.is_invalid() {
            unsafe {
                let _ = DuplicateHandle(
                    self.target_proc.proc_handle.raw(),
                    self.remote_handle,
                    HANDLE::default(),
                    std::ptr::null_mut(),
                    0,
                    false,
                    DUPLICATE_CLOSE_SOURCE,
                );
            }
        }
    }
}

/// 私有本地内核句柄 RAII。
struct LocalHandle(HANDLE);

impl Drop for LocalHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// 匿名共享内存可写映射视图 RAII。
struct MappedShmView {
    _mapping: LocalHandle,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    size_bytes: usize,
}

impl Drop for MappedShmView {
    fn drop(&mut self) {
        if !self.view.Value.is_null() {
            unsafe {
                let _ = UnmapViewOfFile(self.view);
            }
        }
    }
}

/// `IDXGIOutputDuplication::ReleaseFrame` RAII 守卫（保证任何提前返回路径都释放帧）。
struct ReleaseFrameGuard<'a>(&'a IDXGIOutputDuplication);

impl Drop for ReleaseFrameGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.ReleaseFrame();
        }
    }
}

/// 采集线程的返回载体。
pub enum CaptureReply {
    /// 普通响应（不携带待回收的跨进程句柄）。
    Plain(DesktopResponse),
    /// 登录前客户端触发零泄露门禁，已销毁采集会话并要求连接线程立即关闭管道。
    Revoked(DesktopResponse),
    /// 携带已复制到客户端进程的句柄列表（由调用方按写管道结果决定 `mark_delivered` 或回滚）。
    WithRemoteHandles {
        /// `DesktopResponse::SurfaceReady` 响应体。
        response: DesktopResponse,
        /// 对应远端句柄守卫列表（3 个 NT 纹理句柄或 1 个 SHM 映射句柄）。
        guards: Vec<RemoteHandleGuard>,
    },
}

enum CaptureCmd {
    Request {
        session_token: u64,
        client: Arc<AuthenticatedClient>,
        request: DesktopRequest,
        reply: mpsc::SyncSender<CaptureReply>,
    },
    ReleaseSession {
        session_token: u64,
    },
    Shutdown,
}

/// 唯一采集工作线程的线程安全派发句柄。
pub struct HelperCaptureDispatcher {
    tx: mpsc::SyncSender<CaptureCmd>,
    worker: Option<JoinHandle<()>>,
}

impl HelperCaptureDispatcher {
    /// 启动唯一常驻无窗线程 `rc-helper-capture`。
    pub fn start(prelogin_gate: Arc<PreloginGate>) -> Result<Self, String> {
        let (tx, rx) = mpsc::sync_channel::<CaptureCmd>(16);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let worker = std::thread::Builder::new()
            .name("rc-helper-capture".to_string())
            .spawn(move || capture_worker_loop(rx, init_tx, prelogin_gate))
            .map_err(|e| format!("启动 rc-helper-capture 线程失败：{e}"))?;
        init_rx
            .recv()
            .map_err(|_| "rc-helper-capture 初始化意外中断".to_string())??;
        Ok(Self {
            tx,
            worker: Some(worker),
        })
    }

    /// 同步派发一条采集请求并等待唯一采集线程返回结果。
    pub fn execute(
        &self,
        session_token: u64,
        client: Arc<AuthenticatedClient>,
        request: DesktopRequest,
    ) -> CaptureReply {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .tx
            .send(CaptureCmd::Request {
                session_token,
                client,
                request,
                reply: reply_tx,
            })
            .is_err()
        {
            return CaptureReply::Plain(DesktopResponse::Error {
                message: "采集工作线程已退出".to_string(),
            });
        }
        reply_rx.recv().unwrap_or_else(|_| {
            CaptureReply::Plain(DesktopResponse::Error {
                message: "采集工作线程未返回响应".to_string(),
            })
        })
    }

    /// 仅当 `session_token` 仍为当前活跃会话时释放 GPU 与 duplication 资源。
    pub fn release_session(&self, session_token: u64) {
        let _ = self.tx.send(CaptureCmd::ReleaseSession { session_token });
    }
}

impl Drop for HelperCaptureDispatcher {
    fn drop(&mut self) {
        let _ = self.tx.send(CaptureCmd::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

enum CaptureTransport {
    NtRing {
        slots: [ID3D11Texture2D; 3],
        next_slot: usize,
        last_written_slot: u8,
    },
    Shm {
        staging: ID3D11Texture2D,
        shm: MappedShmView,
    },
}

struct ActiveCaptureSession {
    session_token: u64,
    generation: u64,
    shows_cursor: bool,
    _device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    write_done_query: ID3D11Query,
    width: u32,
    height: u32,
    transport: CaptureTransport,
    has_written_frame: bool,
    last_cursor_shape_id: Option<u64>,
    last_pointer_visible: bool,
    last_pointer_x: i32,
    last_pointer_y: i32,
}

fn capture_worker_loop(
    rx: mpsc::Receiver<CaptureCmd>,
    init_tx: mpsc::SyncSender<Result<(), String>>,
    prelogin_gate: Arc<PreloginGate>,
) {
    let mut desktop_guard = match InputDesktopGuard::new() {
        Ok(guard) => {
            let _ = init_tx.send(Ok(()));
            guard
        }
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    let mut active: Option<ActiveCaptureSession> = None;
    let mut generation_seq = 0u64;

    while let Ok(cmd) = rx.recv() {
        match cmd {
            CaptureCmd::Shutdown => {
                active = None;
                break;
            }
            CaptureCmd::ReleaseSession { session_token } => {
                if active
                    .as_ref()
                    .is_some_and(|s| s.session_token == session_token)
                {
                    active = None;
                }
            }
            CaptureCmd::Request {
                session_token,
                client,
                request,
                reply,
            } => {
                let outcome = match request {
                    DesktopRequest::CaptureStart {
                        display_id,
                        client_adapter_luid,
                        shows_cursor,
                        force_shm,
                    } => {
                        // 登录前客户端先完成零泄露门禁判定，防止登录后陈旧登录前请求误杀已登录用户的 active 会话
                        if client.is_prelogin_client
                            && (prelogin_gate.is_revoked_signaled()
                                || prelogin_gate.has_logged_in_user_fresh()
                                || !input_desktop_is_not_default())
                        {
                            let _ = reply.send(CaptureReply::Revoked(DesktopResponse::Error {
                                message: "登录前会话已吊销或已切入用户桌面".to_string(),
                            }));
                            continue;
                        }
                        // 先彻底释放旧会话，保证同一输出不会出现双 duplication 或显存叠加
                        active = None;
                        if client.is_prelogin_client {
                            if let Err(err) = desktop_guard.attach_input_desktop() {
                                let _ = reply.send(CaptureReply::Revoked(DesktopResponse::Error {
                                    message: format!("登录前附加输入桌面失败：{err}"),
                                }));
                                continue;
                            }
                            if let Err(reason) = prelogin_gate.check_allowed(&desktop_guard, true) {
                                let _ = reply.send(CaptureReply::Revoked(DesktopResponse::Error {
                                    message: reason.to_string(),
                                }));
                                continue;
                            }
                        }
                        generation_seq = generation_seq.saturating_add(1);
                        match start_capture_session(
                            &mut desktop_guard,
                            session_token,
                            generation_seq,
                            display_id,
                            client_adapter_luid,
                            shows_cursor,
                            force_shm,
                            Arc::clone(&client),
                            &prelogin_gate,
                        ) {
                            Ok((session, response, guards)) => {
                                active = Some(session);
                                CaptureReply::WithRemoteHandles { response, guards }
                            }
                            Err(StartCaptureError::Revoked(reason)) => {
                                CaptureReply::Revoked(DesktopResponse::Error { message: reason })
                            }
                            Err(StartCaptureError::Other(err)) => {
                                CaptureReply::Plain(DesktopResponse::Error { message: err })
                            }
                        }
                    }
                    DesktopRequest::AcquireFrame { timeout_ms } => acquire_next_frame(
                        &mut desktop_guard,
                        &mut active,
                        session_token,
                        timeout_ms,
                        client.is_prelogin_client,
                        &prelogin_gate,
                    ),
                    DesktopRequest::CaptureStop => {
                        if active
                            .as_ref()
                            .is_some_and(|s| s.session_token == session_token)
                        {
                            active = None;
                        }
                        CaptureReply::Plain(DesktopResponse::Ok)
                    }
                    _ => CaptureReply::Plain(DesktopResponse::Error {
                        message: "采集会话不接受非采集指令".to_string(),
                    }),
                };
                let _ = reply.send(outcome);
            }
        }
    }
    drop(active);
    drop(desktop_guard);
}

enum StartCaptureError {
    Revoked(String),
    Other(String),
}

impl From<String> for StartCaptureError {
    fn from(value: String) -> Self {
        Self::Other(value)
    }
}

fn open_output_duplication_for_desktop(
    display_id: u32,
    client_adapter_luid: u64,
    desktop_name: &str,
) -> Result<
    (
        u64,
        ID3D11Device,
        ID3D11DeviceContext,
        IDXGIOutputDuplication,
    ),
    String,
> {
    let output1 = rc_capture_win::displays::open_output(display_id)
        .map_err(|e| format!("打开显示器 {display_id} 输出失败：{e}"))?;
    let adapter: IDXGIAdapter1 =
        unsafe { output1.GetParent() }.map_err(|e| format!("获取输出所属适配器失败：{e}"))?;
    let adapter_desc =
        unsafe { adapter.GetDesc1() }.map_err(|e| format!("读取适配器描述失败：{e}"))?;
    let output_luid = ((adapter_desc.AdapterLuid.HighPart as u32 as u64) << 32)
        | (adapter_desc.AdapterLuid.LowPart as u64);

    let (effective_luid, device, context) = match open_isolated_device_by_luid(output_luid) {
        Ok((dev, ctx)) => (output_luid, dev, ctx),
        Err(primary_err) if client_adapter_luid != 0 && client_adapter_luid != output_luid => {
            tracing::debug!(
                display_id,
                output_luid,
                client_adapter_luid,
                "[desktop-helper] 按输出适配器创建独立 D3D11 失败（{primary_err}），尝试回退客户端适配器"
            );
            let (dev, ctx) = open_isolated_device_by_luid(client_adapter_luid)
                .map_err(|fb_err| format!("{primary_err}；回退客户端适配器亦失败：{fb_err}"))?;
            (client_adapter_luid, dev, ctx)
        }
        Err(err) => return Err(err),
    };
    let duplication = unsafe { output1.DuplicateOutput(&device) }
        .map_err(|e| format!("DuplicateOutput 失败（desktop={desktop_name}）：{e}"))?;
    Ok((effective_luid, device, context, duplication))
}

#[allow(clippy::too_many_arguments)]
fn start_capture_session(
    desktop_guard: &mut InputDesktopGuard,
    session_token: u64,
    generation: u64,
    display_id: u32,
    client_adapter_luid: u64,
    shows_cursor: bool,
    force_shm: bool,
    client: Arc<AuthenticatedClient>,
    prelogin_gate: &PreloginGate,
) -> Result<
    (
        ActiveCaptureSession,
        DesktopResponse,
        Vec<RemoteHandleGuard>,
    ),
    StartCaptureError,
> {
    let _ = desktop_guard.attach_input_desktop()?;
    if client.is_prelogin_client {
        if let Err(reason) = prelogin_gate.check_allowed(desktop_guard, true) {
            return Err(StartCaptureError::Revoked(reason.to_string()));
        }
    }

    let (output_luid, device, context, duplication) = match open_output_duplication_for_desktop(
        display_id,
        client_adapter_luid,
        desktop_guard.current_name(),
    ) {
        Ok(opened) => opened,
        Err(err) if display_id != 0 && input_desktop_is_not_default() => {
            // P0-4：安全桌面（Winlogon / UAC / 锁屏）下虚拟屏或副屏输出常不可采集，自动回退主屏 0 防黑屏卡死。
            tracing::warn!(
                display_id,
                desktop = desktop_guard.current_name(),
                "[desktop-helper] 安全桌面下无法采集显示器 {display_id}（{err}），自动回退至主屏 0"
            );
            open_output_duplication_for_desktop(
                0,
                client_adapter_luid,
                desktop_guard.current_name(),
            )?
        }
        Err(err) => return Err(StartCaptureError::Other(err)),
    };
    let dupl_desc = unsafe { duplication.GetDesc() };
    let width = dupl_desc.ModeDesc.Width;
    let height = dupl_desc.ModeDesc.Height;
    if width == 0 || height == 0 || width > MAX_DESKTOP_DIMENSION || height > MAX_DESKTOP_DIMENSION
    {
        return Err(StartCaptureError::Other(format!(
            "桌面分辨率异常：{width}x{height}"
        )));
    }
    let write_done_query = create_event_query(&device)?;

    let mut use_shm = force_shm || output_luid != client_adapter_luid;
    if !use_shm {
        match create_nt_ring_transport(&device, width, height, Arc::clone(&client)) {
            Ok((transport, handles, guards)) => {
                let session = ActiveCaptureSession {
                    session_token,
                    generation,
                    shows_cursor,
                    _device: device,
                    context,
                    duplication,
                    write_done_query,
                    width,
                    height,
                    transport,
                    has_written_frame: false,
                    last_cursor_shape_id: None,
                    last_pointer_visible: false,
                    last_pointer_x: 0,
                    last_pointer_y: 0,
                };
                let resp = DesktopResponse::SurfaceReady {
                    generation,
                    width,
                    height,
                    mode: SurfaceMode::NtHandles { handles },
                };
                return Ok((session, resp, guards));
            }
            Err(err) => {
                tracing::warn!(
                    "[desktop-helper] 3 槽 NT Shared Texture 创建失败，自动降级匿名共享内存：{err}"
                );
                use_shm = true;
            }
        }
    }

    debug_assert!(use_shm);
    let (transport, mapping_handle, size_bytes, guard) =
        create_shm_transport(&device, width, height, client)?;
    let session = ActiveCaptureSession {
        session_token,
        generation,
        shows_cursor,
        _device: device,
        context,
        duplication,
        write_done_query,
        width,
        height,
        transport,
        has_written_frame: false,
        last_cursor_shape_id: None,
        last_pointer_visible: false,
        last_pointer_x: 0,
        last_pointer_y: 0,
    };
    let resp = DesktopResponse::SurfaceReady {
        generation,
        width,
        height,
        mode: SurfaceMode::CrossGpuShm {
            mapping_handle,
            size_bytes,
        },
    };
    Ok((session, resp, vec![guard]))
}

/// 先完成全部 3 槽 `CreateTexture2D` + `CreateSharedHandle`，再一次性 `DuplicateHandle` 至目标进程。
fn create_nt_ring_transport(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    client: Arc<AuthenticatedClient>,
) -> Result<(CaptureTransport, [u64; 3], Vec<RemoteHandleGuard>), String> {
    let desc = D3D11_TEXTURE2D_DESC {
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
        // 严格仅 SHADER_RESOURCE（不带 RENDER_TARGET），确保只读共享句柄在各家 WDDM 驱动均可打开
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        // 必须同时指定 SHARED | SHARED_NTHANDLE
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE).0 as u32,
    };

    let mut textures: Vec<ID3D11Texture2D> = Vec::with_capacity(3);
    let mut local_handles: Vec<LocalHandle> = Vec::with_capacity(3);
    for slot in 0..3 {
        let mut tex = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }
            .map_err(|e| format!("创建第 {slot} 槽 NT 共享纹理失败：{e}"))?;
        let tex = tex.ok_or_else(|| "CreateTexture2D 未返回纹理".to_string())?;
        let res1: IDXGIResource1 = tex
            .cast()
            .map_err(|e| format!("查询 IDXGIResource1 失败：{e}"))?;
        let nt_handle =
            unsafe { res1.CreateSharedHandle(None, DXGI_SHARED_RESOURCE_READ.0, PCWSTR::null()) }
                .map_err(|e| format!("CreateSharedHandle({slot}) 失败：{e}"))?;
        textures.push(tex);
        local_handles.push(LocalHandle(nt_handle));
    }

    // 所有 3 槽均创建成功后，再逐个 DuplicateHandle 到 client_proc 并立即装入 RemoteHandleGuard
    let mut guards: Vec<RemoteHandleGuard> = Vec::with_capacity(3);
    let mut raw_u64s = [0u64; 3];
    for (idx, src) in local_handles.into_iter().enumerate() {
        let remote = duplicate_to_client(&client.proc_handle, src.0, 0, DUPLICATE_SAME_ACCESS)
            .map_err(|e| format!("复制第 {idx} 槽 NT 句柄至客户端失败：{e}"))?;
        // 源句柄 src 随循环结束立即 CloseHandle 释放，远端句柄由 guards 保护
        let guard = RemoteHandleGuard::new(Arc::clone(&client), remote);
        raw_u64s[idx] = guard.as_u64();
        guards.push(guard);
    }

    let slots: [ID3D11Texture2D; 3] = textures
        .try_into()
        .map_err(|_| "NT 纹理槽位数量异常".to_string())?;
    Ok((
        CaptureTransport::NtRing {
            slots,
            next_slot: 0,
            last_written_slot: 0,
        },
        raw_u64s,
        guards,
    ))
}

/// 创建纯匿名 `CreateFileMappingW` + `D3D11_USAGE_STAGING` 兜底传输，并仅赋予客户端 `FILE_MAP_READ`。
fn create_shm_transport(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    client: Arc<AuthenticatedClient>,
) -> Result<(CaptureTransport, u64, u32, RemoteHandleGuard), String> {
    let size_usize = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| format!("共享内存字节数溢出：{width}x{height}"))?;
    let size_bytes = u32::try_from(size_usize)
        .map_err(|_| format!("共享内存大小超过 u32 上限：{size_usize}"))?;

    let staging_desc = D3D11_TEXTURE2D_DESC {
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
    };
    let mut staging = None;
    unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
        .map_err(|e| format!("创建 Staging 纹理失败：{e}"))?;
    let staging = staging.ok_or_else(|| "CreateTexture2D(staging) 未返回纹理".to_string())?;

    let mapping_raw = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            None,
            PAGE_READWRITE,
            0,
            size_bytes,
            PCWSTR::null(),
        )
    }
    .map_err(|e| format!("CreateFileMappingW 失败：{e}"))?;
    let mapping = LocalHandle(mapping_raw);

    let view = unsafe { MapViewOfFile(mapping.0, FILE_MAP_WRITE, 0, 0, size_usize) };
    if view.Value.is_null() {
        return Err("MapViewOfFile(FILE_MAP_WRITE) 失败".to_string());
    }
    let shm_view = MappedShmView {
        _mapping: mapping,
        view,
        size_bytes: size_usize,
    };

    // 显式仅授予客户端 FILE_MAP_READ（禁止 DUPLICATE_SAME_ACCESS）
    let remote = duplicate_to_client(
        &client.proc_handle,
        shm_view._mapping.0,
        FILE_MAP_READ.0,
        DUPLICATE_HANDLE_OPTIONS(0),
    )
    .map_err(|e| format!("复制只读共享内存句柄至客户端失败：{e}"))?;
    let guard = RemoteHandleGuard::new(client, remote);
    let mapping_u64 = guard.as_u64();

    Ok((
        CaptureTransport::Shm {
            staging,
            shm: shm_view,
        },
        mapping_u64,
        size_bytes,
        guard,
    ))
}

fn duplicate_to_client(
    client_proc: &OwnedProcessHandle,
    src_handle: HANDLE,
    desired_access: u32,
    options: DUPLICATE_HANDLE_OPTIONS,
) -> windows::core::Result<HANDLE> {
    let mut dup = HANDLE::default();
    unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            src_handle,
            client_proc.raw(),
            &mut dup,
            desired_access,
            false,
            options,
        )?;
    }
    Ok(dup)
}

fn acquire_next_frame(
    desktop_guard: &mut InputDesktopGuard,
    active_slot: &mut Option<ActiveCaptureSession>,
    session_token: u64,
    timeout_ms: u32,
    is_prelogin_client: bool,
    prelogin_gate: &PreloginGate,
) -> CaptureReply {
    if !active_slot
        .as_ref()
        .is_some_and(|s| s.session_token == session_token)
    {
        return CaptureReply::Plain(DesktopResponse::AccessLost);
    }

    // 每次采帧前确保线程附着在最新活动输入桌面；桌面切换时主动释放并通知客户端重建 + 强制 IDR
    let switched = match desktop_guard.attach_input_desktop() {
        Ok(DesktopSwitch::Unchanged { .. }) => false,
        Ok(DesktopSwitch::Switched { name }) => {
            tracing::info!("[desktop-helper] 检测到输入桌面切换至 {name}，通知客户端重建采集");
            *active_slot = None;
            if is_prelogin_client {
                if let Err(reason) = prelogin_gate.check_allowed(desktop_guard, true) {
                    return CaptureReply::Revoked(DesktopResponse::Error {
                        message: reason.to_string(),
                    });
                }
            }
            return CaptureReply::Plain(DesktopResponse::AccessLost);
        }
        Err(err) => {
            tracing::debug!("[desktop-helper] attach_input_desktop 失败：{err}");
            *active_slot = None;
            if is_prelogin_client {
                return CaptureReply::Revoked(DesktopResponse::Error {
                    message: format!("登录前输入桌面不可用：{err}"),
                });
            }
            return CaptureReply::Plain(DesktopResponse::AccessLost);
        }
    };
    if is_prelogin_client {
        if let Err(reason) = prelogin_gate.check_allowed(desktop_guard, switched) {
            *active_slot = None;
            return CaptureReply::Revoked(DesktopResponse::Error {
                message: reason.to_string(),
            });
        }
    }
    let desktop_is_default = desktop_guard.is_on_default_desktop();

    let Some(session) = active_slot.as_mut() else {
        return CaptureReply::Plain(DesktopResponse::AccessLost);
    };

    let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
    let mut resource = None;
    let clamped_timeout = timeout_ms.clamp(1, 100);
    match unsafe {
        session
            .duplication
            .AcquireNextFrame(clamped_timeout, &mut frame_info, &mut resource)
    } {
        Ok(()) => {}
        Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {
            return CaptureReply::Plain(DesktopResponse::Timeout { desktop_is_default });
        }
        Err(err) if err.code() == DXGI_ERROR_ACCESS_LOST => {
            *active_slot = None;
            return CaptureReply::Plain(DesktopResponse::AccessLost);
        }
        Err(err) => {
            tracing::warn!("[desktop-helper] AcquireNextFrame 失败：{err}");
            *active_slot = None;
            return CaptureReply::Plain(DesktopResponse::AccessLost);
        }
    }

    let release_guard = ReleaseFrameGuard(&session.duplication);
    // 二次实时复核：防止在 AcquireNextFrame 阻塞的几毫秒内刚完成登录切入 Default 桌面
    if is_prelogin_client
        && (prelogin_gate.is_revoked_signaled() || !input_desktop_is_not_default())
    {
        drop(release_guard);
        *active_slot = None;
        return CaptureReply::Revoked(DesktopResponse::Error {
            message: "登录前会话已吊销或已切入 Default 桌面，丢弃当前帧".to_string(),
        });
    }

    if frame_info.LastMouseUpdateTime != 0 {
        session.last_pointer_visible = frame_info.PointerPosition.Visible.as_bool();
        session.last_pointer_x = frame_info.PointerPosition.Position.x;
        session.last_pointer_y = frame_info.PointerPosition.Position.y;
    }

    let desktop_updated = frame_info.LastPresentTime != 0 || !session.has_written_frame;
    // 首帧（!has_written_frame）强制上报空列表（全屏）；存在 MoveRects 时保守回退全屏，避免少报滚动/锁屏上滑区域。
    let dirty_rects = if desktop_updated && session.has_written_frame {
        read_dirty_rects(
            &session.duplication,
            frame_info.TotalMetadataBufferSize,
            session.width,
            session.height,
        )
    } else {
        Vec::new()
    };

    let slot_idx: u8 = if desktop_updated {
        let Some(dxgi_res) = resource else {
            drop(release_guard);
            *active_slot = None;
            return CaptureReply::Plain(DesktopResponse::AccessLost);
        };
        let Ok(desktop_tex) = dxgi_res.cast::<ID3D11Texture2D>() else {
            drop(release_guard);
            *active_slot = None;
            return CaptureReply::Plain(DesktopResponse::AccessLost);
        };
        let mut tex_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { desktop_tex.GetDesc(&mut tex_desc) };
        if tex_desc.Width != session.width || tex_desc.Height != session.height {
            drop(release_guard);
            *active_slot = None;
            return CaptureReply::Plain(DesktopResponse::AccessLost);
        }
        let Ok(src_res) = desktop_tex.cast::<ID3D11Resource>() else {
            drop(release_guard);
            *active_slot = None;
            return CaptureReply::Plain(DesktopResponse::AccessLost);
        };

        let write_result: Result<u8, String> = match &mut session.transport {
            CaptureTransport::NtRing {
                slots,
                next_slot,
                last_written_slot,
            } => {
                let idx = *next_slot;
                match slots[idx].cast::<ID3D11Resource>() {
                    Ok(dst_res) => {
                        unsafe {
                            session.context.CopyResource(&dst_res, &src_res);
                        }
                        *last_written_slot = idx as u8;
                        *next_slot = (idx + 1) % slots.len();
                        Ok(idx as u8)
                    }
                    Err(e) => Err(format!("目标槽位转 ID3D11Resource 失败：{e}")),
                }
            }
            CaptureTransport::Shm { staging, shm } => match staging.cast::<ID3D11Resource>() {
                Ok(dst_res) => {
                    unsafe {
                        session.context.CopyResource(&dst_res, &src_res);
                    }
                    copy_staging_to_shm(
                        &session.context,
                        &dst_res,
                        session.width,
                        session.height,
                        shm,
                    )
                    .map(|()| 0u8)
                }
                Err(e) => Err(format!("Staging 纹理转 ID3D11Resource 失败：{e}")),
            },
        };

        // 先释放 duplication 帧，再对 GPU 写入执行 Event Query 同步
        drop(release_guard);

        let chosen_slot = match write_result {
            Ok(s) => s,
            Err(err) => {
                tracing::warn!("[desktop-helper] 写帧失败：{err}");
                *active_slot = None;
                return CaptureReply::Plain(DesktopResponse::AccessLost);
            }
        };

        if matches!(session.transport, CaptureTransport::NtRing { .. }) {
            unsafe {
                session.context.End(&session.write_done_query);
                session.context.Flush();
            }
            if let Err(err) = wait_gpu_query(
                &session.context,
                &session.write_done_query,
                GPU_WRITE_SYNC_TIMEOUT,
            ) {
                tracing::warn!("[desktop-helper] 写帧 GPU 同步失败：{err}");
                *active_slot = None;
                return CaptureReply::Plain(DesktopResponse::AccessLost);
            }
        }
        session.has_written_frame = true;
        chosen_slot
    } else {
        drop(release_guard);
        match &session.transport {
            CaptureTransport::NtRing {
                last_written_slot, ..
            } => *last_written_slot,
            CaptureTransport::Shm { .. } => 0,
        }
    };

    let should_poll_cursor = session.shows_cursor
        && (session.last_cursor_shape_id.is_none()
            || frame_info.LastMouseUpdateTime != 0
            || frame_info.PointerShapeBufferSize > 0);
    let cursor_shape = if should_poll_cursor {
        poll_cursor_shape_if_changed(&mut session.last_cursor_shape_id)
    } else {
        None
    };

    CaptureReply::Plain(DesktopResponse::Frame {
        generation: session.generation,
        slot_idx,
        width: session.width,
        height: session.height,
        desktop_updated,
        pointer_visible: session.last_pointer_visible,
        pointer_x: session.last_pointer_x,
        pointer_y: session.last_pointer_y,
        cursor_shape,
        desktop_is_default,
        dirty_rects,
    })
}

/// 将 `D3D11_USAGE_STAGING` 纹理按 `RowPitch` 逐行紧打包拷贝到匿名共享内存。
fn copy_staging_to_shm(
    context: &ID3D11DeviceContext,
    staging: &ID3D11Resource,
    width: u32,
    height: u32,
    shm: &MappedShmView,
) -> Result<(), String> {
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| "行字节数溢出".to_string())?;
    let total_bytes = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| "帧字节数溢出".to_string())?;
    if total_bytes > shm.size_bytes {
        return Err("帧大小超过共享内存容量".to_string());
    }

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { context.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .map_err(|e| format!("Map staging 纹理失败：{e}"))?;

    let copy_res = (|| -> Result<(), String> {
        if mapped.pData.is_null() {
            return Err("Map 返回空指针".to_string());
        }
        let pitch = mapped.RowPitch as usize;
        if pitch < row_bytes {
            return Err(format!(
                "Staging RowPitch({pitch}) 小于 row_bytes({row_bytes})"
            ));
        }
        let src_base = mapped.pData.cast::<u8>();
        let dst_base = shm.view.Value.cast::<u8>();
        for row in 0..(height as usize) {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src_base.add(row * pitch),
                    dst_base.add(row * row_bytes),
                    row_bytes,
                );
            }
        }
        Ok(())
    })();

    unsafe {
        context.Unmap(staging, 0);
    }
    copy_res
}

/// 读取当前帧脏矩形（仅在无 MoveRects 且未超上限时上报细粒度脏区，否则保守回退全屏 `Vec::new()`）。
fn read_dirty_rects(
    duplication: &IDXGIOutputDuplication,
    total_metadata_bytes: u32,
    width: u32,
    height: u32,
) -> Vec<DirtyRectWire> {
    if total_metadata_bytes == 0 {
        return Vec::new();
    }
    let mut rects = [RECT::default(); MAX_DIRTY_RECTS];
    let mut required = 0u32;
    let buf_bytes = (rects.len() * std::mem::size_of::<RECT>()) as u32;
    let ok =
        unsafe { duplication.GetFrameDirtyRects(buf_bytes, rects.as_mut_ptr(), &mut required) };
    if ok.is_err() || required == 0 || total_metadata_bytes > required {
        // 缓冲区不足或存在未涵盖的 MoveRects（TotalMetadataBufferSize > dirty_bytes）：保守回退全屏
        return Vec::new();
    }
    let count = (required as usize) / std::mem::size_of::<RECT>();
    if count > rects.len() {
        return Vec::new();
    }
    rects[..count]
        .iter()
        .filter_map(|r| clamp_dirty_rect(*r, width, height))
        .collect()
}

pub(crate) fn clamp_dirty_rect(rect: RECT, width: u32, height: u32) -> Option<DirtyRectWire> {
    let x0 = rect.left.clamp(0, width as i32) as u32;
    let y0 = rect.top.clamp(0, height as i32) as u32;
    let x1 = rect.right.clamp(0, width as i32) as u32;
    let y1 = rect.bottom.clamp(0, height as i32) as u32;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(DirtyRectWire {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
    })
}

/// 在已附着活动输入桌面（含 `Winlogon`）的采集线程读取光标形状，仅当 `shape_id` 变化时回传。
fn poll_cursor_shape_if_changed(last_shape_id: &mut Option<u64>) -> Option<CursorShapeWire> {
    let sys = current_cursor()?;
    if !sys.visible {
        return None;
    }
    let img = sys.image?;
    if img.width == 0
        || img.height == 0
        || img.width > MAX_CURSOR_DIMENSION
        || img.height > MAX_CURSOR_DIMENSION
    {
        return None;
    }
    let shape_id = img.shape_id();
    if *last_shape_id == Some(shape_id) {
        return None;
    }
    *last_shape_id = Some(shape_id);
    Some(CursorShapeWire {
        shape_id,
        width: img.width,
        height: img.height,
        hotspot_x: img.hotspot_x,
        hotspot_y: img.hotspot_y,
        bgra: img.bgra,
    })
}

#[cfg(test)]
#[path = "capture_tests.rs"]
mod tests;
