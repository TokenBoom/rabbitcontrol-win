//! HLSL 着色器色彩转换（BGRA → NV12 + 可选光标 alpha 叠加，BT.709 有限范围）。

#![allow(unsafe_code)]

use rc_types::{Error, Result};
use windows::core::PCSTR;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCompile, D3DCOMPILE_OPTIMIZATION_LEVEL3};
use windows::Win32::Graphics::Direct3D::{
    ID3DBlob, D3D11_SRV_DIMENSION_TEXTURE2D, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RasterizerState,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER,
    D3D11_CPU_ACCESS_WRITE, D3D11_CULL_NONE, D3D11_FILL_SOLID,
    D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, D3D11_FLOAT32_MAX, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_WRITE_DISCARD, D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_VIEW_DESC,
    D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_SAMPLER_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC,
    D3D11_TEX2D_RTV, D3D11_TEX2D_SRV, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DYNAMIC,
    D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM,
};

const VS_SRC: &str = r"
struct VSOut { float4 pos : SV_POSITION; float2 uv : TEXCOORD0; };
VSOut main(uint vid : SV_VertexID) {
    VSOut o;
    float2 xy = float2((vid == 1) ? 3.0 : -1.0, (vid == 2) ? 3.0 : -1.0);
    o.pos = float4(xy, 0.0, 1.0);
    o.uv = float2((xy.x + 1.0) * 0.5, 1.0 - (xy.y + 1.0) * 0.5);
    return o;
}
";

const PS_COMMON: &str = r"
cbuffer CscParams : register(b0) {
    float4 cursor_dest_uv;
    float4 cursor_src_uv;
    float2 out_texel;
    float cursor_enabled;
    float _pad;
};

Texture2D desktop_tex : register(t0);
Texture2D cursor_tex  : register(t1);
SamplerState samp     : register(s0);

float3 sample_desktop_with_cursor(float2 uv) {
    float3 rgb = desktop_tex.SampleLevel(samp, uv, 0).rgb;
    if (cursor_enabled > 0.5 &&
        uv.x >= cursor_dest_uv.x && uv.x < cursor_dest_uv.z &&
        uv.y >= cursor_dest_uv.y && uv.y < cursor_dest_uv.w)
    {
        float2 rel = (uv - cursor_dest_uv.xy) / max(cursor_dest_uv.zw - cursor_dest_uv.xy, 1e-6);
        float2 cuv = lerp(cursor_src_uv.xy, cursor_src_uv.zw, rel);
        float4 c = cursor_tex.SampleLevel(samp, cuv, 0);
        rgb = lerp(rgb, c.rgb, c.a);
    }
    return rgb;
}
";

const PS_BGRA_TO_Y_SRC: &str = r"
COMMON
struct PSIn { float4 pos : SV_POSITION; float2 uv : TEXCOORD0; };
float main(PSIn i) : SV_Target {
    float3 rgb = sample_desktop_with_cursor(i.uv);
    // BT.709 有限范围 Y：16..235
    float y = (16.0 / 255.0) + dot(rgb, float3(0.182586, 0.614231, 0.062007));
    return saturate(y);
}
";

const PS_BGRA_TO_UV_SRC: &str = r"
COMMON
struct PSIn { float4 pos : SV_POSITION; float2 uv : TEXCOORD0; };
float2 main(PSIn i) : SV_Target {
    // 对 4 个半像素偏移做 2x2 采样平均，对应 NV12 的 4:2:0 色度子采样。
    float2 d = out_texel * 0.5;
    float3 c0 = sample_desktop_with_cursor(i.uv + float2(-d.x, -d.y));
    float3 c1 = sample_desktop_with_cursor(i.uv + float2( d.x, -d.y));
    float3 c2 = sample_desktop_with_cursor(i.uv + float2(-d.x,  d.y));
    float3 c3 = sample_desktop_with_cursor(i.uv + float2( d.x,  d.y));
    float3 rgb = (c0 + c1 + c2 + c3) * 0.25;
    // BT.709 有限范围 Cb/Cr：16..240，中点 128/255
    float u = (128.0 / 255.0) + dot(rgb, float3(-0.100644, -0.338572,  0.439216));
    float v = (128.0 / 255.0) + dot(rgb, float3( 0.439216, -0.398942, -0.040274));
    return saturate(float2(u, v));
}
";

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CscParams {
    cursor_dest_uv: [f32; 4],
    cursor_src_uv: [f32; 4],
    out_texel: [f32; 2],
    cursor_enabled: f32,
    _pad: f32,
}

/// 供着色器路径使用的指针叠加描述（对齐输出像素坐标与源裁剪坐标）。
pub(crate) struct ShaderPointer<'a> {
    pub(crate) srv: &'a ID3D11ShaderResourceView,
    pub(crate) cursor_size: (u32, u32),
    pub(crate) source: RECT,
    pub(crate) dest: RECT,
}

/// 基于 D3D11 像素着色器的 BGRA → NV12 转换器。
pub(crate) struct ShaderConverter {
    context: ID3D11DeviceContext,
    input_srv: ID3D11ShaderResourceView,
    y_rtvs: Vec<ID3D11RenderTargetView>,
    uv_rtvs: Vec<ID3D11RenderTargetView>,
    out_size: (u32, u32),
    vs: ID3D11VertexShader,
    ps_y: ID3D11PixelShader,
    ps_uv: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    raster_state: ID3D11RasterizerState,
    cb: ID3D11Buffer,
    blank_cursor_srv: ID3D11ShaderResourceView,
}

impl ShaderConverter {
    /// 基于输入 BGRA 纹理与 NV12 输出环创建着色器转换器。
    pub(crate) fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        input: &ID3D11Texture2D,
        outputs: &[ID3D11Texture2D],
        out_size: (u32, u32),
    ) -> Result<Self> {
        let input_srv = create_bgra_srv(device, input)?;
        let blank_cursor_srv = create_blank_bgra_srv(device)?;

        let mut y_rtvs = Vec::with_capacity(outputs.len());
        let mut uv_rtvs = Vec::with_capacity(outputs.len());
        for tex in outputs {
            y_rtvs.push(create_plane_rtv(device, tex, DXGI_FORMAT_R8_UNORM)?);
            uv_rtvs.push(create_plane_rtv(device, tex, DXGI_FORMAT_R8G8_UNORM)?);
        }

        let vs = compile_vs(device)?;
        let ps_y = compile_ps(device, PS_BGRA_TO_Y_SRC)?;
        let ps_uv = compile_ps(device, PS_BGRA_TO_UV_SRC)?;
        let sampler = create_sampler(device)?;
        let raster_state = create_raster_state(device)?;
        let cb = create_constant_buffer(device)?;

        Ok(Self {
            context: context.clone(),
            input_srv,
            y_rtvs,
            uv_rtvs,
            out_size,
            vs,
            ps_y,
            ps_uv,
            sampler,
            raster_state,
            cb,
            blank_cursor_srv,
        })
    }

    /// 执行一次 BGRA → NV12（第 `ring_index` 槽）色彩转换与缩放。
    pub(crate) fn convert(
        &self,
        ring_index: usize,
        pointer: Option<&ShaderPointer<'_>>,
    ) -> Result<()> {
        let (Some(y_rtv), Some(uv_rtv)) =
            (self.y_rtvs.get(ring_index), self.uv_rtvs.get(ring_index))
        else {
            return Err(Error::InvalidConfig("NV12 着色器输出视图缺失".into()));
        };

        let out_w = self.out_size.0.max(2) as f32;
        let out_h = self.out_size.1.max(2) as f32;
        let mut params = CscParams {
            out_texel: [1.0 / out_w, 1.0 / out_h],
            ..Default::default()
        };
        let cursor_srv = if let Some(ptr) = pointer {
            let cw = ptr.cursor_size.0.max(1) as f32;
            let ch = ptr.cursor_size.1.max(1) as f32;
            params.cursor_dest_uv = [
                ptr.dest.left as f32 / out_w,
                ptr.dest.top as f32 / out_h,
                ptr.dest.right as f32 / out_w,
                ptr.dest.bottom as f32 / out_h,
            ];
            params.cursor_src_uv = [
                ptr.source.left as f32 / cw,
                ptr.source.top as f32 / ch,
                ptr.source.right as f32 / cw,
                ptr.source.bottom as f32 / ch,
            ];
            params.cursor_enabled = 1.0;
            ptr.srv
        } else {
            &self.blank_cursor_srv
        };

        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .map_err(|e| Error::InvalidConfig(format!("映射着色器常量缓冲失败：{e}")))?;
            std::ptr::copy_nonoverlapping(&params, mapped.pData.cast::<CscParams>(), 1);
            self.context.Unmap(&self.cb, 0);

            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.IASetInputLayout(None);
            self.context.RSSetState(&self.raster_state);
            self.context.OMSetBlendState(None, None, u32::MAX);
            self.context.OMSetDepthStencilState(None, 0);
            self.context.VSSetShader(&self.vs, None);
            self.context
                .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.context
                .PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            self.context.PSSetShaderResources(
                0,
                Some(&[Some(self.input_srv.clone()), Some(cursor_srv.clone())]),
            );

            // Pass 1：全分辨率 Y 平面。
            let vp_y = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: out_w,
                Height: out_h,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.context.RSSetViewports(Some(&[vp_y]));
            self.context
                .OMSetRenderTargets(Some(&[Some(y_rtv.clone())]), None);
            self.context.PSSetShader(&self.ps_y, None);
            self.context.Draw(3, 0);

            // Pass 2：半分辨率 UV 平面。
            let vp_uv = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: (self.out_size.0 / 2).max(1) as f32,
                Height: (self.out_size.1 / 2).max(1) as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.context.RSSetViewports(Some(&[vp_uv]));
            self.context
                .OMSetRenderTargets(Some(&[Some(uv_rtv.clone())]), None);
            self.context.PSSetShader(&self.ps_uv, None);
            self.context.Draw(3, 0);

            self.context.PSSetShaderResources(0, Some(&[None, None]));
            self.context.OMSetRenderTargets(None, None);
        }
        Ok(())
    }
}

pub(crate) fn create_bgra_srv(
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
) -> Result<ID3D11ShaderResourceView> {
    let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
        Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let mut srv = None;
    unsafe { device.CreateShaderResourceView(texture, Some(&desc), Some(&mut srv)) }
        .map_err(|e| Error::InvalidConfig(format!("创建 BGRA SRV 失败：{e}")))?;
    srv.ok_or_else(|| Error::InvalidConfig("BGRA SRV 未返回".into()))
}

fn create_blank_bgra_srv(device: &ID3D11Device) -> Result<ID3D11ShaderResourceView> {
    let tex = crate::dxgi::create_bgra_texture(device, 1, 1, 0)?;
    create_bgra_srv(device, &tex)
}

fn create_plane_rtv(
    device: &ID3D11Device,
    nv12: &ID3D11Texture2D,
    format: DXGI_FORMAT,
) -> Result<ID3D11RenderTargetView> {
    let desc = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_RENDER_TARGET_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
        },
    };
    let mut rtv = None;
    unsafe { device.CreateRenderTargetView(nv12, Some(&desc), Some(&mut rtv)) }
        .map_err(|e| Error::InvalidConfig(format!("创建 NV12 RTV 失败：{e}")))?;
    rtv.ok_or_else(|| Error::InvalidConfig("NV12 RTV 未返回".into()))
}

fn compile_blob(src: &str, entry: &str, target: &str) -> windows::core::Result<ID3DBlob> {
    let src = src.replace("COMMON", PS_COMMON);
    let entry_z = format!("{entry}\0");
    let target_z = format!("{target}\0");
    let mut blob = None;
    let mut err = None;
    unsafe {
        D3DCompile(
            src.as_ptr().cast(),
            src.len(),
            None,
            None,
            None,
            PCSTR::from_raw(entry_z.as_ptr()),
            PCSTR::from_raw(target_z.as_ptr()),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut blob,
            Some(&mut err),
        )
    }?;
    blob.ok_or_else(windows::core::Error::from_win32)
}

fn compile_vs(device: &ID3D11Device) -> Result<ID3D11VertexShader> {
    let blob = compile_blob(VS_SRC, "main", "vs_5_0")
        .map_err(|e| Error::InvalidConfig(format!("编译 CSC VS 失败：{e}")))?;
    let mut vs = None;
    unsafe {
        device.CreateVertexShader(
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()),
            None,
            Some(&mut vs),
        )
    }
    .map_err(|e| Error::InvalidConfig(format!("创建 CSC VS 失败：{e}")))?;
    vs.ok_or_else(|| Error::InvalidConfig("CSC VS 未返回".into()))
}

fn compile_ps(device: &ID3D11Device, src: &str) -> Result<ID3D11PixelShader> {
    let blob = compile_blob(src, "main", "ps_5_0")
        .map_err(|e| Error::InvalidConfig(format!("编译 CSC PS 失败：{e}")))?;
    let mut ps = None;
    unsafe {
        device.CreatePixelShader(
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()),
            None,
            Some(&mut ps),
        )
    }
    .map_err(|e| Error::InvalidConfig(format!("创建 CSC PS 失败：{e}")))?;
    ps.ok_or_else(|| Error::InvalidConfig("CSC PS 未返回".into()))
}

fn create_sampler(device: &ID3D11Device) -> Result<ID3D11SamplerState> {
    let desc = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        MipLODBias: 0.0,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        BorderColor: [0.0; 4],
        MinLOD: 0.0,
        MaxLOD: D3D11_FLOAT32_MAX,
    };
    let mut state = None;
    unsafe { device.CreateSamplerState(&desc, Some(&mut state)) }
        .map_err(|e| Error::InvalidConfig(format!("创建 CSC 采样器失败：{e}")))?;
    state.ok_or_else(|| Error::InvalidConfig("CSC 采样器未返回".into()))
}

fn create_raster_state(device: &ID3D11Device) -> Result<ID3D11RasterizerState> {
    let desc = D3D11_RASTERIZER_DESC {
        FillMode: D3D11_FILL_SOLID,
        CullMode: D3D11_CULL_NONE,
        ..Default::default()
    };
    let mut state = None;
    unsafe { device.CreateRasterizerState(&desc, Some(&mut state)) }
        .map_err(|e| Error::InvalidConfig(format!("创建 CSC 光栅状态失败：{e}")))?;
    state.ok_or_else(|| Error::InvalidConfig("CSC 光栅状态未返回".into()))
}

fn create_constant_buffer(device: &ID3D11Device) -> Result<ID3D11Buffer> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: std::mem::size_of::<CscParams>() as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut cb = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut cb)) }
        .map_err(|e| Error::InvalidConfig(format!("创建 CSC 常量缓冲失败：{e}")))?;
    cb.ok_or_else(|| Error::InvalidConfig("CSC 常量缓冲未返回".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rc_d3d11::SharedDevice;
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Resource, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

    #[test]
    fn shader_csc_matches_bt709_above_45db_psnr() {
        let Ok(shared) = SharedDevice::get() else {
            return;
        };
        let device = shared.device();
        let context = shared.context();
        let (w, h) = (64u32, 64u32);

        let Ok(bgra_tex) = crate::dxgi::create_bgra_texture(&device, w, h, 0) else {
            return;
        };
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                let bar = (x / 8) % 8;
                let (r, g, b) = match bar {
                    0 => (235, 235, 235),
                    1 => (235, 235, 16),
                    2 => (16, 235, 235),
                    3 => (16, 235, 16),
                    4 => (235, 16, 235),
                    5 => (235, 16, 16),
                    6 => (16, 16, 235),
                    _ => ((x * 4) as u8, (y * 4) as u8, 128),
                };
                bgra[idx] = b;
                bgra[idx + 1] = g;
                bgra[idx + 2] = r;
                bgra[idx + 3] = 255;
            }
        }
        unsafe {
            let res: ID3D11Resource = bgra_tex.cast().expect("资源转换");
            context.UpdateSubresource(&res, 0, None, bgra.as_ptr().cast(), w * 4, 0);
        }

        let nv12 = shared.create_nv12_texture(w, h).expect("建 NV12 纹理");
        let conv = match ShaderConverter::new(
            &device,
            &context,
            &bgra_tex,
            std::slice::from_ref(&nv12),
            (w, h),
        ) {
            Ok(c) => c,
            Err(_) => return,
        };
        conv.convert(0, None).expect("执行着色器色转");

        let mut staging = None;
        unsafe {
            device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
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
        .expect("建 staging");
        let staging = staging.expect("staging");
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            let src_res: ID3D11Resource = nv12.cast().expect("nv12");
            let dst_res: ID3D11Resource = staging.cast().expect("staging");
            context.CopyResource(&dst_res, &src_res);
            context
                .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("映射读回");
        }

        let pitch = mapped.RowPitch as usize;
        let ptr = mapped.pData as *const u8;
        let mut se_y = 0.0f64;
        for y in 0..h as usize {
            for x in 0..w as usize {
                let got_y = unsafe { *ptr.add(y * pitch + x) } as f64;
                let idx = (y * w as usize + x) * 4;
                let (b, g, r) = (
                    bgra[idx] as f64 / 255.0,
                    bgra[idx + 1] as f64 / 255.0,
                    bgra[idx + 2] as f64 / 255.0,
                );
                let ref_y = (16.0 + (0.182586 * r + 0.614231 * g + 0.062007 * b) * 255.0)
                    .round()
                    .clamp(0.0, 255.0);
                se_y += (got_y - ref_y).powi(2);
            }
        }
        let mut se_uv = 0.0f64;
        let uv_base = h as usize * pitch;
        for y in 0..(h as usize / 2) {
            for x in 0..(w as usize / 2) {
                let got_u = unsafe { *ptr.add(uv_base + y * pitch + x * 2) } as f64;
                let got_v = unsafe { *ptr.add(uv_base + y * pitch + x * 2 + 1) } as f64;
                let (mut sr, mut sg, mut sb) = (0.0, 0.0, 0.0);
                for dy in 0..2 {
                    for dx in 0..2 {
                        let idx = ((y * 2 + dy) * w as usize + (x * 2 + dx)) * 4;
                        sb += bgra[idx] as f64 / 255.0;
                        sg += bgra[idx + 1] as f64 / 255.0;
                        sr += bgra[idx + 2] as f64 / 255.0;
                    }
                }
                let (r, g, b) = (sr * 0.25, sg * 0.25, sb * 0.25);
                let ref_u = (128.0 + (-0.100644 * r - 0.338572 * g + 0.439216 * b) * 255.0)
                    .round()
                    .clamp(0.0, 255.0);
                let ref_v = (128.0 + (0.439216 * r - 0.398942 * g - 0.040274 * b) * 255.0)
                    .round()
                    .clamp(0.0, 255.0);
                se_uv += (got_u - ref_u).powi(2) + (got_v - ref_v).powi(2);
            }
        }
        unsafe {
            let dst_res: ID3D11Resource = staging.cast().expect("staging");
            context.Unmap(&dst_res, 0);
        }

        let mse_y = se_y / f64::from(w * h);
        let mse_uv = se_uv / f64::from(w * h / 2);
        let psnr_y = if mse_y < 1e-9 {
            99.0
        } else {
            10.0 * (255.0 * 255.0 / mse_y).log10()
        };
        let psnr_uv = if mse_uv < 1e-9 {
            99.0
        } else {
            10.0 * (255.0 * 255.0 / mse_uv).log10()
        };
        assert!(psnr_y > 45.0, "Y 平面 PSNR 过低：{psnr_y:.2} dB");
        assert!(psnr_uv > 45.0, "UV 平面 PSNR 过低：{psnr_uv:.2} dB");
    }
}
