//! `decode-selftest` 的 GPU 同步测速与渲染器 SRV 端到端校验。
//!
//! - [`GpuReadyWaiter`]：在 `--no-readback` 模式下，于 `decoder.decode()` 返回后执行
//!   `End(D3D11_QUERY_EVENT)` + `Flush()` 并无 `sleep` 轮询 `GetData(..., D3D11_ASYNC_GETDATA_DONOTFLUSH)`，
//!   对 MF 异步 `UpdateSubresource`、NVDEC CUDA 拷贝、oneVPL/AMF `CopySubresourceRegion`
//!   用同一把尺子测量 GPU 纹理真正可读的总耗时；
//! - [`verify_renderer_srvs`]：按与 `rc-render-win` 完全一致的路径在 `dev.device()` 上创建 `[y_srv, uv_srv]`，
//!   端到端验证 `NVDEC → SetPrivateDataInterface → 渲染器双 SRV` 及 NV12 双 SRV 契约。

use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D::D3D11_SRV_DIMENSION_TEXTURE2D;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Query, ID3D11ShaderResourceView, ID3D11Texture2D,
    D3D11_ASYNC_GETDATA_DONOTFLUSH, D3D11_SHADER_RESOURCE_VIEW_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM,
};

/// 单帧 GPU Event Query 等待超时上限（有界防死等，无阻塞休眠）。
const GPU_READY_TIMEOUT: Duration = Duration::from_millis(500);
/// 切换为 `yield_now()` 前的短自旋次数。
const SPIN_LIMIT: u32 = 64;

/// 复用单个 `D3D11_QUERY_EVENT` 等待 GPU 命令队列完成。
pub(super) struct GpuReadyWaiter {
    query: ID3D11Query,
}

impl GpuReadyWaiter {
    /// 在指定共享设备上创建复用的 `D3D11_QUERY_EVENT`。
    pub(super) fn new(dev: &rc_d3d11::SharedDevice) -> Result<Self, String> {
        let query = rc_d3d11::create_event_query(&dev.device())?;
        Ok(Self { query })
    }

    /// 冲刷当前上下文命令并等待 GPU 执行至事件点（仅短自旋与 `yield_now`，无阻塞休眠，带 500ms 有界超时）。
    pub(super) fn wait_ready(&self, dev: &rc_d3d11::SharedDevice) -> Result<(), String> {
        let context = dev.context();
        // SAFETY: `self.query` 为本设备有效的 `D3D11_QUERY_EVENT`；先 `End` 再 `Flush` 确保事件标记
        // 与先前解码/拷贝命令一并提交至 GPU 队列，避免 `DONOTFLUSH` 轮询饥饿。
        unsafe {
            context.End(&self.query);
            context.Flush();
        }
        let start = Instant::now();
        let mut spins = 0u32;
        loop {
            let mut done: u32 = 0;
            // SAFETY: `self.query` 有效；显式传 4 字节 `BOOL` 输出槽避开 `windows 0.58` `S_FALSE` 陷阱；
            // 使用 `D3D11_ASYNC_GETDATA_DONOTFLUSH` 避免轮询期间重复冲刷命令队列。
            let res = unsafe {
                context.GetData(
                    &self.query,
                    Some((&mut done as *mut u32).cast::<std::ffi::c_void>()),
                    std::mem::size_of::<u32>() as u32,
                    D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
                )
            };
            match res {
                Ok(()) if done != 0 => return Ok(()),
                Ok(()) => {}
                Err(err) => return Err(format!("等待 GPU Event Query 失败：{err}")),
            }
            if start.elapsed() >= GPU_READY_TIMEOUT {
                return Err(format!(
                    "等待 GPU Event Query 超时（{} ms）",
                    GPU_READY_TIMEOUT.as_millis()
                ));
            }
            if spins < SPIN_LIMIT {
                spins += 1;
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
    }
}

fn create_2d_srv(
    device: &ID3D11Device,
    tex: &ID3D11Texture2D,
    format: DXGI_FORMAT,
) -> windows::core::Result<ID3D11ShaderResourceView> {
    let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let mut srv = None;
    // SAFETY: `device` 与 `tex` 均为存活 COM 对象；`desc` 与 `srv` 在调用期间有效。
    unsafe { device.CreateShaderResourceView(tex, Some(&desc), Some(&mut srv)) }?;
    srv.ok_or_else(windows::core::Error::from_win32)
}

/// 按与 `rc-render-win` 一致的路径在 `dev.device()` 上验证创建 `[y_srv, uv_srv]`。
///
/// - `DXGI_FORMAT_NV12`：在同一纹理上创建 `R8_UNORM` 与 `R8G8_UNORM` 双 SRV；
/// - `DXGI_FORMAT_R8_UNORM`：调 `rc_d3d11::planar_uv_of(tex)` 取 UV 同伴，并分别创建
///   `R8_UNORM` 与 `R8G8_UNORM` 双 SRV；
/// - 其余格式或缺失 UV 同伴纹理：返回错误。
pub(super) fn verify_renderer_srvs(
    dev: &rc_d3d11::SharedDevice,
    texture: &ID3D11Texture2D,
) -> Result<(), String> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `texture` 为有效 `ID3D11Texture2D` COM 对象。
    unsafe { texture.GetDesc(&mut desc) };
    let device = dev.device();
    if desc.Format == DXGI_FORMAT_NV12 {
        let _y = create_2d_srv(&device, texture, DXGI_FORMAT_R8_UNORM)
            .map_err(|err| format!("渲染器 SRV 校验失败（NV12 Y-SRV）：{err}"))?;
        let _uv = create_2d_srv(&device, texture, DXGI_FORMAT_R8G8_UNORM)
            .map_err(|err| format!("渲染器 SRV 校验失败（NV12 UV-SRV）：{err}"))?;
        Ok(())
    } else if desc.Format == DXGI_FORMAT_R8_UNORM {
        let uv_tex = rc_d3d11::planar_uv_of(texture).ok_or_else(|| {
            "渲染器 SRV 校验失败：R8_UNORM 分平面纹理缺少 planar UV 私有数据（SetPrivateDataInterface）"
                .to_string()
        })?;
        let mut uv_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `uv_tex` 为 `planar_uv_of` 返回的有效 COM 对象。
        unsafe { uv_tex.GetDesc(&mut uv_desc) };
        if uv_desc.Format != DXGI_FORMAT_R8G8_UNORM {
            return Err(format!(
                "渲染器 SRV 校验失败：分平面 UV 纹理格式为 {:?}（期望 DXGI_FORMAT_R8G8_UNORM）",
                uv_desc.Format
            ));
        }
        let _y = create_2d_srv(&device, texture, DXGI_FORMAT_R8_UNORM)
            .map_err(|err| format!("渲染器 SRV 校验失败（分平面 Y-SRV）：{err}"))?;
        let _uv = create_2d_srv(&device, &uv_tex, DXGI_FORMAT_R8G8_UNORM)
            .map_err(|err| format!("渲染器 SRV 校验失败（分平面 UV-SRV）：{err}"))?;
        Ok(())
    } else {
        Err(format!(
            "渲染器 SRV 校验失败：不支持的解码纹理格式 {:?}（期望 NV12 或 R8_UNORM）",
            desc.Format
        ))
    }
}
