//! D7 本地光标 D3D11 合成叠加层（按 shape id 缓存 BGRA 纹理，直通 alpha 混合到后台缓冲）。
//!
//! - 仅在 `cursor_compositing && cursor.visible && shape.is_some()` 时启用绘制；
//! - 常态 XAML 桌面会话走 `WM_SETCURSOR` 硬件光标且核心关闭 `cursor_compositing`，
//!   因此本模块着色器与纹理均按需惰性初始化，零常态额外开销；
//! - 离屏 / CLI / 显式启用光标合成的会话可在不污染视频管线（D7）的前提下直接合成光标。

#![allow(unsafe_code)]

use rc_render::{cursor::cursor_rect, CursorRect, CursorShape, CursorState};
use rc_types::{Error, Result};
use windows::Win32::Foundation::FALSE;
use windows::Win32::Graphics::Direct3D::{
    D3D11_SRV_DIMENSION_TEXTURE2D, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC,
    D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BLEND_SRC_ALPHA,
    D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_RENDER_TARGET_BLEND_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_SUBRESOURCE_DATA,
    D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

use crate::{compile_blob, mfw};

const VS_CURSOR_SRC: &str = r"
cbuffer CursorParams : register(b0) {
    float4 ndc_rect;
    float4 uv_rect;
};
struct VSOut {
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
};
VSOut main(uint vid : SV_VertexID) {
    float2 xy;
    float2 uv;
    if (vid == 0) {
        xy = float2(ndc_rect.x, ndc_rect.y);
        uv = float2(uv_rect.x, uv_rect.y);
    } else if (vid == 1 || vid == 3) {
        xy = float2(ndc_rect.z, ndc_rect.y);
        uv = float2(uv_rect.z, uv_rect.y);
    } else if (vid == 2 || vid == 5) {
        xy = float2(ndc_rect.x, ndc_rect.w);
        uv = float2(uv_rect.x, uv_rect.w);
    } else {
        xy = float2(ndc_rect.z, ndc_rect.w);
        uv = float2(uv_rect.z, uv_rect.w);
    }
    VSOut o;
    o.pos = float4(xy, 0.0, 1.0);
    o.uv = uv;
    return o;
}
";

const PS_CURSOR_SRC: &str = r"
Texture2D texCursor : register(t0);
SamplerState samp : register(s0);
struct PSIn {
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
};
float4 main(PSIn i) : SV_Target {
    return texCursor.SampleLevel(samp, i.uv, 0);
}
";

/// 供 `cbuffer CursorParams` 使用的 32 字节对齐常量结构。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CursorParams {
    pub(crate) ndc_rect: [f32; 4],
    pub(crate) uv_rect: [f32; 4],
}

/// 将物理像素空间裁剪后的 [`CursorRect`] 转换为 D3D11 NDC 与 UV 常量。
pub(crate) fn cursor_params_for_rect(rect: &CursorRect, viewport: (u32, u32)) -> CursorParams {
    let sw = viewport.0.max(1) as f32;
    let sh = viewport.1.max(1) as f32;
    let (x0, y0, x1, y1) = rect.px;
    let (u0, v0, u1, v1) = rect.uv;
    let ndc_x0 = (x0 / sw) * 2.0 - 1.0;
    let ndc_x1 = (x1 / sw) * 2.0 - 1.0;
    let ndc_y0 = 1.0 - (y0 / sh) * 2.0;
    let ndc_y1 = 1.0 - (y1 / sh) * 2.0;
    CursorParams {
        ndc_rect: [ndc_x0, ndc_y0, ndc_x1, ndc_y1],
        uv_rect: [u0, v0, u1, v1],
    }
}

struct CursorPipeline {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cb: ID3D11Buffer,
    alpha_blend: ID3D11BlendState,
}

struct CachedCursorShape {
    id: u64,
    size: (u32, u32),
    hotspot: (u32, u32),
    _texture: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
}

/// D3D11 光标形状缓存与叠加渲染器（惰性初始化管线）。
#[derive(Default)]
pub(crate) struct CursorOverlay {
    pipeline: Option<CursorPipeline>,
    cached: Option<CachedCursorShape>,
    upload_count: u64,
}

impl CursorOverlay {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn shape_id(&self) -> Option<u64> {
        self.cached.as_ref().map(|c| c.id)
    }

    pub(crate) fn upload_count(&self) -> u64 {
        self.upload_count
    }

    /// 上传或复用光标形状；调用方须先完成 `shape.validate()`（仅调用线程安全的 `ID3D11Device` 与 `D3DCompile`，无需持渲染锁）。
    pub(crate) fn set_shape(&mut self, device: &ID3D11Device, shape: &CursorShape) -> Result<bool> {
        let size = (shape.width(), shape.height());
        let hotspot = shape.hotspot();
        if self
            .cached
            .as_ref()
            .is_some_and(|c| c.id == shape.id() && c.size == size && c.hotspot == hotspot)
        {
            return Ok(false);
        }
        self.ensure_pipeline(device)?;

        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: shape.bgra().as_ptr().cast(),
            SysMemPitch: shape.width().saturating_mul(4),
            SysMemSlicePitch: 0,
        };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: shape.width(),
            Height: shape.height(),
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        unsafe { device.CreateTexture2D(&desc, Some(&init), Some(&mut texture)) }
            .map_err(|e| Error::InvalidConfig(format!("创建光标纹理失败：{e}")))?;
        let texture = texture.ok_or_else(|| Error::InvalidConfig("光标纹理未返回".into()))?;

        let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut srv = None;
        unsafe { device.CreateShaderResourceView(&texture, Some(&srv_desc), Some(&mut srv)) }
            .map_err(|e| Error::InvalidConfig(format!("创建光标 SRV 失败：{e}")))?;
        let srv = srv.ok_or_else(|| Error::InvalidConfig("光标 SRV 未返回".into()))?;

        self.cached = Some(CachedCursorShape {
            id: shape.id(),
            size,
            hotspot,
            _texture: texture,
            srv,
        });
        self.upload_count = self.upload_count.saturating_add(1);
        Ok(true)
    }

    /// 在当前已绑定的后台缓冲 RTV 上叠加绘制光标，并在返回前清理 SRV/CB 并恢复默认混合状态。
    pub(crate) fn draw_onto_bound_rtv(
        &self,
        context: &ID3D11DeviceContext,
        sampler: &ID3D11SamplerState,
        restore_blend: Option<&ID3D11BlendState>,
        swap_size: (u32, u32),
        cursor: CursorState,
        compositing: bool,
    ) {
        if !compositing || !cursor.visible || swap_size.0 == 0 || swap_size.1 == 0 {
            return;
        }
        let (Some(pipe), Some(cached)) = (self.pipeline.as_ref(), self.cached.as_ref()) else {
            return;
        };
        let Some(rect) = cursor_rect(cached.size, cached.hotspot, cursor.pos, swap_size) else {
            return;
        };
        let params = cursor_params_for_rect(&rect, swap_size);
        let full_vp = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: swap_size.0 as f32,
            Height: swap_size.1 as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        unsafe {
            context.UpdateSubresource(
                &pipe.cb,
                0,
                None,
                (&params as *const CursorParams).cast(),
                0,
                0,
            );
            context.RSSetViewports(Some(&[full_vp]));
            context.OMSetBlendState(Some(&pipe.alpha_blend), Some(&[0.0; 4]), 0xFFFF_FFFF);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&pipe.vs, None);
            context.VSSetConstantBuffers(0, Some(&[Some(pipe.cb.clone())]));
            context.PSSetShader(&pipe.ps, None);
            context.PSSetSamplers(0, Some(&[Some(sampler.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(cached.srv.clone())]));
            context.Draw(6, 0);
            context.PSSetShaderResources(0, Some(&[None]));
            context.VSSetConstantBuffers(0, Some(&[None]));
            // 即使 restore_blend 为 None 也显式调用以恢复 D3D11 默认关闭混合状态，防污染共享上下文
            context.OMSetBlendState(restore_blend, Some(&[0.0; 4]), 0xFFFF_FFFF);
        }
    }

    fn ensure_pipeline(&mut self, device: &ID3D11Device) -> Result<()> {
        if self.pipeline.is_some() {
            return Ok(());
        }
        let vs_blob = compile_blob(VS_CURSOR_SRC, "main", "vs_5_0").map_err(mfw)?;
        let mut vs = None;
        unsafe {
            device.CreateVertexShader(
                std::slice::from_raw_parts(
                    vs_blob.GetBufferPointer() as *const u8,
                    vs_blob.GetBufferSize(),
                ),
                None,
                Some(&mut vs),
            )
        }
        .map_err(mfw)?;
        let vs =
            vs.ok_or_else(|| Error::InvalidConfig("CreateVertexShader(cursor) 未返回".into()))?;

        let ps_blob = compile_blob(PS_CURSOR_SRC, "main", "ps_5_0").map_err(mfw)?;
        let mut ps = None;
        unsafe {
            device.CreatePixelShader(
                std::slice::from_raw_parts(
                    ps_blob.GetBufferPointer() as *const u8,
                    ps_blob.GetBufferSize(),
                ),
                None,
                Some(&mut ps),
            )
        }
        .map_err(mfw)?;
        let ps =
            ps.ok_or_else(|| Error::InvalidConfig("CreatePixelShader(cursor) 未返回".into()))?;

        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<CursorParams>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let mut cb = None;
        unsafe { device.CreateBuffer(&cb_desc, None, Some(&mut cb)) }.map_err(mfw)?;
        let cb = cb.ok_or_else(|| Error::InvalidConfig("CreateBuffer(cursor) 未返回".into()))?;

        let blend_desc = D3D11_BLEND_DESC {
            AlphaToCoverageEnable: FALSE,
            IndependentBlendEnable: FALSE,
            RenderTarget: [D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: windows::Win32::Foundation::TRUE,
                SrcBlend: D3D11_BLEND_SRC_ALPHA,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            }; 8],
        };
        let mut alpha_blend = None;
        unsafe { device.CreateBlendState(&blend_desc, Some(&mut alpha_blend)) }.map_err(mfw)?;
        let alpha_blend = alpha_blend
            .ok_or_else(|| Error::InvalidConfig("CreateBlendState(cursor) 未返回".into()))?;

        self.pipeline = Some(CursorPipeline {
            vs,
            ps,
            cb,
            alpha_blend,
        });
        Ok(())
    }
}

#[cfg(test)]
#[path = "cursor_overlay_tests.rs"]
mod tests;
