//! RabbitControl Windows D3D11 渲染器（NV12 → RGB，letterbox 呈现，外加静止无损补丁的叠加层）。
//!
//! 解码输出 NV12 纹理 → 双 SRV → BT.709 shader → letterbox 上屏。
//! 共享设备：全部资源创建在 [`rc_d3d11::SharedDevice`] 上。
//!
//! # 缩小必须预滤波
//!
//! 解码纹理只有一级 mip（`MipLevels: 1`），采样器是双线性：每个输出像素只取 2×2 纹素。
//! 1:1 与放大时每个纹素都会被采到，只是插值；**缩小时超过 2× 就会漏采**——一个输出像素
//! 本该覆盖的纹素有六成以上完全不参与，1～2 纹素宽的笔画随相位忽隐忽现，文字整体发糊。
//! 着色器按「输出像素跨多少纹素」铺一层抽头网格，把足迹里的纹素全部取到；1:1 与放大是
//! 单抽头，与逐纹素双线性等价。
//!
//! # 静止无损补丁（core v0.2.17）
//!
//! 被控端在画面静止约半秒后把文字、界面细节一小块一小块无损地补发过来（QOI），渲染器把
//! 它们叠在最后一张视频帧上：视频是有损的，静止后换成原图，看得更清楚。
//!
//! - 叠加层是**按需**建的一张视频尺寸的 BGRA 纹理（[`RendererWin::still`]），一块补丁写进
//!   它自己的矩形；
//! - 屏幕静止时不会有新的视频帧，所以每叠一块就用**保留的上一帧**重画一遍再呈现
//!   （[`RendererWin::redraw`]）。上一帧是解码器纹理环里的一张，这里多持一份引用；
//!   环里各张轮着用，多持一张不会挡住解码；
//! - 新的动态帧一到，叠加层整张丢掉：补丁是对着旧画面做的，core 那边也会清，渲染器先
//!   一步，免得新帧上贴着旧块。

#![deny(missing_docs)]
#![allow(unsafe_code)] // FFI 边界

mod cursor_overlay;
pub mod hud;
mod pacing;
pub mod panel;
mod panel_resize;
mod planar_srv;
pub mod stage_timing;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use hud::{HudOverlay, HudState};
use rc_appcore::perf_flags::{PerfFlags, PresentModePref};
use rc_capture::FrameTexture;
use rc_d3d11::SharedDevice;
use rc_decode::DecodedFrame;
use rc_render::{CursorShape, CursorState, RenderDiagCounters, Renderer, StillTilePatch};
use rc_types::{Error, PixelFormat, Rect, Result, Timestamp};
use windows::core::Interface;
use windows::Win32::Foundation::{CloseHandle, BOOL, FALSE, HANDLE, RECT, WAIT_TIMEOUT};
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCompile, D3DCOMPILE_OPTIMIZATION_LEVEL3};
use windows::Win32::Graphics::Direct3D::{
    ID3DBlob, D3D11_SRV_DIMENSION_TEXTURE2D, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11BlendState, ID3D11Device, ID3D11DeviceContext, ID3D11DeviceContext1, ID3D11PixelShader,
    ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader, D3D11_BLEND_DESC, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD,
    D3D11_BLEND_ZERO, D3D11_BOX, D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_NEVER,
    D3D11_CULL_NONE, D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, D3D11_FLOAT32_MAX,
    D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC, D3D11_RENDER_TARGET_VIEW_DESC,
    D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_SAMPLER_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC,
    D3D11_TEX2D_RTV, D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP,
    D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIFactory5, IDXGISwapChain1, IDXGISwapChain2, DXGI_FEATURE_PRESENT_ALLOW_TEARING,
    DXGI_PRESENT, DXGI_PRESENT_ALLOW_TEARING, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
};
use windows::Win32::System::Threading::WaitForSingleObjectEx;

/// 全屏三角形：三个顶点 (-1,-1)、(3,-1)、(-1,3)，盖住整个渲染目标（多出的部分在屏外）。
///
/// 别改回「4 个顶点的三角形带」。原来的写法按 `vid == 1` / `vid == 2` 挑坐标，第 4 个顶点
/// （vid = 3）算出来是左上角而不是右下角，于是带的第二个三角形和第一个是同一块——从
/// e167750 起会话窗口只画了画面的左上半边（右上到左下的对角线以上），右下一路是黑的。
/// 以前只量过帧率、没核对过像素，2026-12-01 在显卡上读回才发现。单个三角形没有「带」
/// 里相邻三角形绕向交替的坑，也不依赖剔除模式。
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

/// 视频 → RGB（BT.709 有限范围）、缩小预滤波与亮度细节增强的公共函数，两个像素着色器共用。
const PS_VIDEO: &str = r"
// 码流约定：BT.709 有限范围（与 macOS 被控端的 420v、Windows 采集端的
// VideoProcessor 输出一致）。不展开 16-235 的话画面会发灰。
float video_luma(Texture2D y_tex, SamplerState s, float2 uv) {
    // 只有一级，不让采样器按导数去选不存在的 mip
    return (y_tex.SampleLevel(s, uv, 0).r - 16.0 / 255.0) * (255.0 / 219.0);
}

// 抽头数上限（每个轴）：足迹再大也只铺 8×8，超过 8× 缩小时抽头间距才会大于 1 个纹素
#define MAX_TAPS 8

// 判定「不缩小」的容差：1:1 时每输出像素跨的纹素数是 1.0 上下的浮点噪声，照向上取整会铺出
// 2×2 抽头，把本来逐纹素对得上的画面再抹一遍。取 0.05 与锐化幅度的起效点一致。
#define FOOTPRINT_EPSILON 0.05

// 足迹内按抽头网格取样：1:1 与放大（任一轴跨的纹素数 <= 1）走单抽头，与逐纹素双线性等价；
// 缩小后每轴铺「跨的纹素数向上取整」个抽头，间距 <= 1 个纹素，足迹里的纹素全部参与。
// 抽头偏移以「输出像素足迹」为单位：足迹中心在 uv，两端各占半个足迹。
float2 footprint_tap(int ix, int iy, float2 taps, float2 per_px, float2 tex_size, float2 uv) {
    float2 o = (float2(float(ix), float(iy)) + 0.5) / taps - 0.5;
    return uv + o * per_px / tex_size;
}

bool footprint_is_single(float2 per_px) {
    return per_px.x <= 1.0 + FOOTPRINT_EPSILON && per_px.y <= 1.0 + FOOTPRINT_EPSILON;
}

bool is_mild_downscale(float2 per_px) {
    return per_px.x > 1.005 || per_px.y > 1.005;
}

float4 catmull_rom_weights(float t) {
    return float4(
        ((-0.5 * t + 1.0) * t - 0.5) * t,
        ((1.5 * t - 2.5) * t) * t + 1.0,
        ((-1.5 * t + 2.0) * t + 0.5) * t,
        (0.5 * t - 0.5) * t * t
    );
}

// 轻度微缩区间（1.005 < per_px <= 1.05）使用 4×4 Catmull-Rom 采样亮度，保留细笔画对比度。
float luma_catmull_rom(Texture2D y_tex, SamplerState s, float2 uv, float2 tex_size) {
    float2 pos = uv * tex_size - 0.5;
    float2 f = frac(pos);
    float2 base = (floor(pos) + 0.5) / tex_size;
    float2 inv = 1.0 / tex_size;
    float4 wx = catmull_rom_weights(f.x);
    float4 wy = catmull_rom_weights(f.y);
    float sum = 0.0;
    for (int iy = -1; iy <= 2; ++iy) {
        float row = 0.0;
        for (int ix = -1; ix <= 2; ++ix) {
            float2 sample_uv = base + float2(float(ix), float(iy)) * inv;
            row += video_luma(y_tex, s, sample_uv) * wx[ix + 1];
        }
        sum += row * wy[iy + 1];
    }
    return saturate(sum);
}

float3 yuv_to_rgb(float y, float2 c) {
    float3 rgb;
    rgb.r = y + 1.5748 * c.y;
    rgb.g = y - 0.1873 * c.x - 0.4681 * c.y;
    rgb.b = y + 1.8556 * c.x;
    return saturate(rgb);
}

float3 video_rgb(Texture2D y_tex, Texture2D uv_tex, SamplerState s, float2 uv) {
    float y = video_luma(y_tex, s, uv);
    // UV 平面内存顺序是 [U, V]：采样后 c.x 是 U（Cb）、c.y 是 V（Cr）。
    float2 c = (uv_tex.SampleLevel(s, uv, 0).rg - 0.5) * (255.0 / 224.0);
    return yuv_to_rgb(y, c);
}

// 亮度与色度各自在足迹内平均后再转 RGB：一次返回 rgb 与中心亮度，避免后续锐化重复采样纹理。
float4 rgb_luma_footprint(
    Texture2D y_tex, Texture2D uv_tex, SamplerState s,
    float2 uv, float2 per_px, float2 tex_size
) {
    if (footprint_is_single(per_px)) {
        float y = is_mild_downscale(per_px)
            ? luma_catmull_rom(y_tex, s, uv, tex_size)
            : video_luma(y_tex, s, uv);
        // UV 平面内存顺序是 [U, V]：采样后 c.x 是 U（Cb）、c.y 是 V（Cr）。
        float2 c = (uv_tex.SampleLevel(s, uv, 0).rg - 0.5) * (255.0 / 224.0);
        return float4(yuv_to_rgb(y, c), y);
    }
    float2 taps = clamp(ceil(per_px), 1.0, float(MAX_TAPS));
    float y = 0.0;
    float2 c = 0.0;
    for (int iy = 0; iy < int(taps.y); ++iy) {
        for (int ix = 0; ix < int(taps.x); ++ix) {
            float2 t = footprint_tap(ix, iy, taps, per_px, tex_size, uv);
            y += video_luma(y_tex, s, t);
            c += (uv_tex.SampleLevel(s, t, 0).rg - 0.5) * (255.0 / 224.0);
        }
    }
    float inv_n = 1.0 / (taps.x * taps.y);
    float yl = y * inv_n;
    return float4(yuv_to_rgb(yl, c * inv_n), yl);
}

float luma709(float3 rgb) {
    return dot(rgb, float3(0.2126, 0.7152, 0.0722));
}

// 对比度自适应锐化（CAS 风格）：只增强亮度细节并用局部极值钳位，抑制白边振铃与暗部块噪声。
float3 sharpen_cas_rgb(
    float3 rgb, float lc, float l0, float l1, float l2, float l3, float amount
) {
    float mn = min(lc, min(min(l0, l1), min(l2, l3)));
    float mx = max(lc, max(max(l0, l1), max(l2, l3)));
    float avg = 0.25 * (l0 + l1 + l2 + l3);
    float detail = lc - avg;
    // 不到两个量化级的细节视为编码噪声，不予放大
    detail = abs(detail) > 2.0 / 255.0 ? detail : 0.0;
    float range = max(mx - mn, 1e-4);
    float headroom = min(mn, 1.0 - mx);
    float cas = sqrt(saturate((headroom + 0.25 * range) / max(mx, 1e-4)));
    float target_l = clamp(lc + amount * cas * detail, mn, mx);
    return saturate(rgb + (target_l - lc));
}

// 兼容单抽头对照着色器的基础亮度锐化。
float3 sharpen_rgb(float3 rgb, float lc, float lb, float amount) {
    float detail = lc - lb;
    detail = abs(detail) > 2.0 / 255.0 ? detail : 0.0;
    return saturate(rgb + amount * detail);
}
";

/// 按缩放比算锐化幅度和采样半径。
const PS_SETUP: &str = r"
    uint tex_w, tex_h;
    texY.GetDimensions(tex_w, tex_h);
    float2 tex_size = float2(tex_w, tex_h);
    // 每个屏幕像素跨多少个视频纹素：>1 是缩小（双线性把文字抹糊），<1 是放大（锐化只出光晕）
    float2 per_px = tex_size * fwidth(uv);
    // 只有缩小时才锐化，1:1 与放大都原样输出（1:1 没有重采样损失，锐化只会放大编码噪声）
    float scale_down = max(per_px.x, per_px.y);
    float sharpen = 0.50 * saturate((scale_down - 1.005) / 0.03);
    float2 radius = clamp(per_px, 1.0, 2.0) / tex_size;
    float2 dx = float2(radius.x, 0.0);
    float2 dy = float2(0.0, radius.y);
";

/// 像素着色器的输入签名必须和顶点着色器的输出**一模一样**（`SV_POSITION` 在前、`TEXCOORD0`
/// 在后），不能图省事写成裸参数 `float4 main(float2 uv : TEXCOORD0)`。
///
/// 裸参数的输入签名里 TEXCOORD0 落在 o0 寄存器，而顶点着色器输出里 SV_POSITION 占着 o0、
/// TEXCOORD0 在 o1；这台机器（GTX 970）的驱动按寄存器对接，对不上就把 `uv` 当成 0——整幅
/// 画面采到的都是左上角那一个纹素。e167750 起两个像素着色器都是裸参数写法，会话窗口从来没
/// 显示过真实画面；2026-12-01 把 `uv` 原样输出到渲染目标上才看出来（`SV_POSITION` 一直是对的，
/// 所以只看「画没画出来」发现不了）。守着它的实机测试：`fullscreen_frame_covers_every_corner`。
const PS_NV12_SRC: &str = r"
Texture2D texY  : register(t0);
Texture2D texUV : register(t1);
SamplerState samp : register(s0);
struct PSIn { float4 pos : SV_POSITION; float2 uv : TEXCOORD0; };
VIDEO
float4 main(PSIn i) : SV_Target {
    float2 uv = i.uv;
    SETUP
    float4 base = rgb_luma_footprint(texY, texUV, samp, uv, per_px, tex_size);
    if (sharpen <= 0.0) {
        return float4(base.rgb, 1.0);
    }
    float l0 = video_luma(texY, samp, uv + dx);
    float l1 = video_luma(texY, samp, uv - dx);
    float l2 = video_luma(texY, samp, uv + dy);
    float l3 = video_luma(texY, samp, uv - dy);
    return float4(sharpen_cas_rgb(base.rgb, base.w, l0, l1, l2, l3, sharpen), 1.0);
}
";

/// 不带足迹滤波的版本：缩小时每输出像素只取 2×2 纹素。只给实测用例做对照用，
/// 着色器文本与 [`PS_NV12_SRC`] 的差别仅在采样函数。
#[cfg(test)]
const PS_NV12_SINGLE_TAP_SRC: &str = r"
Texture2D texY  : register(t0);
Texture2D texUV : register(t1);
SamplerState samp : register(s0);
struct PSIn { float4 pos : SV_POSITION; float2 uv : TEXCOORD0; };
VIDEO
float4 main(PSIn i) : SV_Target {
    float2 uv = i.uv;
    SETUP
    float3 rgb = video_rgb(texY, texUV, samp, uv);
    float lc = video_luma(texY, samp, uv);
    float lb = 0.25 * (
        video_luma(texY, samp, uv + dx) + video_luma(texY, samp, uv - dx) +
        video_luma(texY, samp, uv + dy) + video_luma(texY, samp, uv - dy));
    return float4(sharpen_rgb(rgb, lc, lb, sharpen), 1.0);
}
";

/// 带叠加层的版本：第三个槽是静止补丁（预乘 alpha），alpha = 0 的地方取视频。
/// 锐化算在叠完补丁之后。
const PS_NV12_STILL_SRC: &str = r"
Texture2D texY  : register(t0);
Texture2D texUV : register(t1);
Texture2D texStill : register(t2);
SamplerState samp : register(s0);
struct PSIn { float4 pos : SV_POSITION; float2 uv : TEXCOORD0; };
VIDEO
// 叠完补丁那一处的亮度：补丁是全范围 RGB，按同一套权重折成亮度
float composite_luma(Texture2D y_tex, Texture2D still_tex, SamplerState s, float2 uv) {
    float lv = video_luma(y_tex, s, uv);
    float4 st = still_tex.SampleLevel(s, uv, 0);
    // 预乘 alpha：先把颜色还原，再按覆盖率混上去——缩放时块的四边和视频自然衔接，
    // 不会发黑
    if (st.a > 0.0) {
        lv = lerp(lv, luma709(saturate(st.rgb / st.a)), st.a);
    }
    return lv;
}

float4 main(PSIn i) : SV_Target {
    float2 uv = i.uv;
    SETUP
    float4 base = rgb_luma_footprint(texY, texUV, samp, uv, per_px, tex_size);
    float3 rgb = base.rgb;
    float lc = base.w;
    float4 still = texStill.SampleLevel(samp, uv, 0);
    if (still.a > 0.0) {
        rgb = lerp(rgb, saturate(still.rgb / still.a), still.a);
        lc = luma709(rgb);
    }
    if (sharpen <= 0.0) {
        return float4(rgb, 1.0);
    }
    float l0 = composite_luma(texY, texStill, samp, uv + dx);
    float l1 = composite_luma(texY, texStill, samp, uv - dx);
    float l2 = composite_luma(texY, texStill, samp, uv + dy);
    float l3 = composite_luma(texY, texStill, samp, uv - dy);
    return float4(sharpen_cas_rgb(rgb, lc, l0, l1, l2, l3, sharpen), 1.0);
}
";

/// 保留的上一帧：叠补丁时拿它重画。只留两个着色器视图——视图引用着解码器纹理环里的那张
/// 纹理，环里各张轮着用，多留一份引用不会挡住解码。
struct LastFrame {
    srvs: [ID3D11ShaderResourceView; 2],
}

/// 静止补丁的叠加层：视频尺寸的 BGRA 纹理（预乘 alpha），按需建并跨帧复用显存。
struct StillLayer {
    texture: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    /// 同一张纹理的渲染目标视图：按矩形作废或跨帧复用时清零用。
    rtv: ID3D11RenderTargetView,
    size: (u32, u32),
    /// 当前帧是否存在有效的静止补丁。
    active: bool,
    /// 复用前是否需要先清零整张叠加层。
    needs_clear: bool,
}

/// 渲染表面目标：用于窗口模式与沉浸全屏模式间热切换交换链。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceTarget {
    /// XAML 组合交换链原始 COM 指针。
    Panel(usize),
    /// 独立顶层 Win32 窗口句柄及物理像素尺寸。
    Hwnd {
        /// 原生 HWND 值。
        hwnd: usize,
        /// 物理像素宽。
        width: u32,
        /// 物理像素高。
        height: u32,
        /// 本次独立全屏目标代次（释放最后一个交换链引用后回执 UI 销毁 HWND）。
        target_gen: u64,
    },
}

/// 会话渲染控制句柄：由 UI 线程下发目标切换与 HUD 状态更新，渲染线程异步消费。
#[derive(Debug, Default)]
pub struct RenderControl {
    pending_target: Mutex<Option<SurfaceTarget>>,
    hud: Arc<HudState>,
}

impl RenderControl {
    /// 请求切换呈现表面；若覆盖了尚未被渲染端消费的旧请求则返回被取代项，便于补发取消确认。
    pub fn request_retarget(&self, target: SurfaceTarget) -> Option<SurfaceTarget> {
        self.pending_target
            .lock()
            .ok()
            .and_then(|mut slot| slot.replace(target))
    }

    /// 清除尚未消费的切换请求，返回被清除项以避免旧请求串入新会话或遗漏未接管确认。
    pub fn clear_pending_retarget(&self) -> Option<SurfaceTarget> {
        self.pending_target
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }

    /// 取走挂起的表面切换请求。
    fn take_pending_retarget(&self) -> Option<SurfaceTarget> {
        self.pending_target
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }

    /// 获取关联的自绘 HUD 状态句柄。
    pub fn hud(&self) -> &Arc<HudState> {
        &self.hud
    }
}

static ACTIVE_RENDER_CONTROL: OnceLock<Arc<RenderControl>> = OnceLock::new();

/// 获取进程级活跃会话渲染控制句柄，供界面层在不改动核心抽象的前提下下发切换与 HUD 更新。
pub fn active_render_control() -> Arc<RenderControl> {
    Arc::clone(ACTIVE_RENDER_CONTROL.get_or_init(|| Arc::new(RenderControl::default())))
}

struct SwapchainOutcome {
    swapchain: IDXGISwapChain1,
    flags: DXGI_SWAP_CHAIN_FLAG,
    tearing: bool,
    waitable: Option<HANDLE>,
}

/// 探测指定设备所在适配器与工厂是否支持无垂直同步撕裂呈现（按具体设备直查，绝不跨显卡全局缓存）。
pub fn supports_allow_tearing(device: &ID3D11Device) -> bool {
    let Ok(dxgi) = device.cast::<windows::Win32::Graphics::Dxgi::IDXGIDevice>() else {
        return false;
    };
    let Ok(adapter) = (unsafe { dxgi.GetAdapter() }) else {
        return false;
    };
    let Ok(factory) = (unsafe { adapter.GetParent::<IDXGIFactory5>() }) else {
        return false;
    };
    let mut allow: BOOL = FALSE;
    let ok = unsafe {
        factory.CheckFeatureSupport(
            DXGI_FEATURE_PRESENT_ALLOW_TEARING,
            (&mut allow as *mut BOOL).cast(),
            std::mem::size_of::<BOOL>() as u32,
        )
    }
    .is_ok();
    ok && allow.as_bool()
}

/// 缓存解码纹理环槽位的着色器视图上限（覆盖单倍及重建过渡槽位）。
const SRV_CACHE_CAP: usize = 8;

/// Windows D3D11 渲染器。
pub struct RendererWin {
    pub(crate) shared: Arc<SharedDevice>,
    pub(crate) swapchain: Option<IDXGISwapChain1>,
    pub(crate) swapchain_flags: DXGI_SWAP_CHAIN_FLAG,
    pub(crate) tearing_enabled: bool,
    pub(crate) waitable: Option<HANDLE>,
    pub(crate) device: ID3D11Device,
    pub(crate) context: ID3D11DeviceContext,
    /// 后台缓冲的渲染目标视图；`resize` 期间（ResizeBuffers 前后）短暂为 `None`。
    pub(crate) rtv: Option<ID3D11RenderTargetView>,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    /// 带静止补丁叠加层的像素着色器。
    ps_still: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    blend_state: Option<ID3D11BlendState>,
    raster_state: Option<ID3D11RasterizerState>,
    vsync: bool,
    /// `vsync = false` 下的轻量防突发节拍平滑器（`None` 关闭）。
    pacer: Option<pacing::AntiBurstPacer>,
    /// 会话时钟原点（诊断/对齐用）。
    session_start: Instant,
    /// D7 本地叠加光标位置与可见性缓存。
    cursor: CursorState,
    /// D7 本地光标合成开关（`false` 时跳过光标叠加，仅呈现视频与静止补丁）。
    cursor_compositing: bool,
    /// D7 本地光标纹理缓存与 D3D11 合成叠加器（惰性初始化）。
    cursor_overlay: cursor_overlay::CursorOverlay,
    pub(crate) video_size: (u32, u32),
    pub(crate) swap_size: (u32, u32),
    /// NV12 纹理裸指针到双平面着色器视图的缓存，避免每帧重复创建 COM 对象。
    pub(crate) srv_cache: Vec<(usize, [ID3D11ShaderResourceView; 2])>,
    /// 本实例已见到的解码器世代；变化时清 `srv_cache`（释放旧环纹理的强引用）。
    epoch: planar_srv::EpochTracker,
    /// 过期帧 warn 限频。
    stale_warn: planar_srv::WarnLimiter,
    #[allow(dead_code)] // 保活上一帧 SRV，防 GPU 引用悬垂
    pub(crate) prev_srvs: Option<[ID3D11ShaderResourceView; 2]>,
    /// 上一帧（有效帧进入即记下）：补丁块、静屏调整与重绑恢复时拿它重画。
    pub(crate) last_frame: Option<LastFrame>,
    /// 叠加层；新的动态帧到达后保留显存对象以便下次惰性清零复用。
    pub(crate) still: Option<StillLayer>,
    /// 1×1 的全透明纹理：没有叠加层时占着第三个槽。
    blank: ID3D11ShaderResourceView,
    /// 渲染层无锁诊断计数器（core v0.2.26：1 秒帧级对账调试日志）。
    diag: Arc<RenderDiagCounters>,
    /// 过期分平面帧（缺少 UV 私有数据而被丢弃）累计数。`RenderDiagCounters` 在 core 里、本卡不改 core，
    /// 故单独持有，经 [`RendererWin::stale_frames`] 读取。
    stale_frames: std::sync::atomic::AtomicU64,
    /// 阶段时间线追踪器（方案 §4 R-c：零堆分配定长环，每 300 帧限频输出 debug 日志）。
    stage_timing: stage_timing::StageTimingTracker,
    control: Arc<RenderControl>,
    hud_overlay: HudOverlay,
    /// 受管桌面面板的共享状态与唯一持有者运行时（仅 `from_registered_panel` 设置）。
    pub(crate) managed: Option<panel_resize::ManagedPanelRuntime>,
    /// 单抽头的像素着色器（不带足迹滤波），供实测用例与它对照。
    #[cfg(test)]
    ps_single_tap: ID3D11PixelShader,
    /// 绘制时强制走单抽头着色器；只有实测用例打开。
    #[cfg(test)]
    force_single_tap: bool,
}

impl Drop for RendererWin {
    fn drop(&mut self) {
        let wake_state = {
            let shared = Arc::clone(&self.shared);
            let _guard = shared.lock_render();
            if self.managed.is_some() {
                self.deactivate_and_release_managed_locked();
                self.managed.as_ref().map(|m| Arc::clone(&m.state))
            } else {
                unsafe { self.context.OMSetRenderTargets(None, None) };
                self.rtv = None;
                if let Some(handle) = self.waitable.take() {
                    let _ = unsafe { CloseHandle(handle) };
                }
                self.swapchain = None;
                None
            }
        };
        // 严格在释放 SharedDevice::lock_render() 后再唤醒 UI，绝不持锁发消息
        if let Some(state) = wake_state {
            state.flush_ui_wake();
        }
    }
}

unsafe impl Send for RendererWin {}

impl RendererWin {
    /// 创建渲染器。
    ///
    /// - `swapchain_raw`：UI 预分配的 `IDXGISwapChain1` COM 指针；
    ///   `None` 时自建 composition 交换链（诊断/测试路径）。
    pub fn new(swapchain_raw: Option<usize>) -> Result<Self> {
        Self::new_with_offscreen_size(swapchain_raw, (640, 360))
    }

    fn new_with_offscreen_size(
        swapchain_raw: Option<usize>,
        offscreen_size: (u32, u32),
    ) -> Result<Self> {
        let shared = SharedDevice::for_decode().map_err(Error::InvalidConfig)?;
        let device = shared.device();

        let (outcome, control) = match swapchain_raw {
            Some(ptr) => {
                let raw = ptr as *mut core::ffi::c_void;
                let swapchain = unsafe { IDXGISwapChain1::from_raw_borrowed(&raw) }
                    .ok_or_else(|| Error::InvalidConfig("交换链指针无效".into()))?
                    .clone();
                (
                    inspect_external_swapchain(swapchain),
                    active_render_control(),
                )
            }
            // 自建离屏诊断链使用独立私有 RenderControl，绝不抢占桌面会话的目标切换
            None => {
                let w = if offscreen_size.0 > 0 {
                    offscreen_size.0
                } else {
                    640
                };
                let h = if offscreen_size.1 > 0 {
                    offscreen_size.1
                } else {
                    360
                };
                (
                    create_composition_swapchain(&device, w, h)?,
                    Arc::new(RenderControl::default()),
                )
            }
        };

        Self::from_outcome(shared, outcome, control)
    }

    /// 为指定原生 Win32 窗口创建关联的 HWND 交换链与渲染器（单应用镜像使用私有控制句柄，绝不与桌面会话互串）。
    pub fn from_hwnd(hwnd: usize, width: u32, height: u32) -> Result<Self> {
        let shared = SharedDevice::for_decode().map_err(Error::InvalidConfig)?;
        Self::from_hwnd_on(hwnd, width, height, shared)
    }

    /// 在指定 `SharedDevice` 上为原生 Win32 窗口创建绑定到 `HWND` 的渲染器（供窗口流与解码器严格同卡使用）。
    pub fn from_hwnd_on(
        hwnd: usize,
        width: u32,
        height: u32,
        shared: Arc<SharedDevice>,
    ) -> Result<Self> {
        let device = shared.device();
        let hwnd = windows::Win32::Foundation::HWND(hwnd as *mut core::ffi::c_void);
        let outcome = create_hwnd_swapchain(&device, hwnd, width.max(1), height.max(1))?;
        Self::from_outcome(shared, outcome, Arc::new(RenderControl::default()))
    }

    pub(crate) fn new_skeleton(
        shared: Arc<SharedDevice>,
        control: Arc<RenderControl>,
    ) -> Result<Self> {
        let device = shared.device();
        let context = shared.context();
        let vs = compile_vs(&device)?;
        let ps = compile_ps(&device, PS_NV12_SRC)?;
        let ps_still = compile_ps(&device, PS_NV12_STILL_SRC)?;
        #[cfg(test)]
        let ps_single_tap = compile_ps(&device, PS_NV12_SINGLE_TAP_SRC)?;
        let sampler = create_sampler(&device)?;
        let blank = create_blank_srv(&device)?;
        let (blend_state, raster_state) = create_render_states(&device);
        let vsync = matches!(PerfFlags::from_env().present_mode, PresentModePref::Vsync);

        Ok(Self {
            shared,
            swapchain: None,
            swapchain_flags: DXGI_SWAP_CHAIN_FLAG(0),
            tearing_enabled: false,
            waitable: None,
            device,
            context,
            rtv: None,
            vs,
            ps,
            ps_still,
            sampler,
            blend_state,
            raster_state,
            vsync,
            pacer: None,
            session_start: Instant::now(),
            cursor: CursorState::default(),
            cursor_compositing: true,
            cursor_overlay: cursor_overlay::CursorOverlay::new(),
            video_size: (0, 0),
            swap_size: (0, 0),
            srv_cache: Vec::with_capacity(SRV_CACHE_CAP),
            epoch: planar_srv::EpochTracker::new(rc_d3d11::decoder_epoch()),
            stale_warn: planar_srv::WarnLimiter::new(std::time::Duration::from_secs(1)),
            prev_srvs: None,
            last_frame: None,
            still: None,
            blank,
            diag: Arc::new(RenderDiagCounters::default()),
            stale_frames: std::sync::atomic::AtomicU64::new(0),
            stage_timing: stage_timing::StageTimingTracker::new(),
            control,
            hud_overlay: HudOverlay::new(),
            managed: None,
            #[cfg(test)]
            ps_single_tap,
            #[cfg(test)]
            force_single_tap: false,
        })
    }

    fn from_outcome(
        shared: Arc<SharedDevice>,
        outcome: SwapchainOutcome,
        control: Arc<RenderControl>,
    ) -> Result<Self> {
        let mut r = Self::new_skeleton(shared, control)?;
        let swap_size = swapchain_size_of(&outcome.swapchain);
        let rtv = create_backbuffer_rtv(&r.device, &outcome.swapchain)?;
        r.swap_size = swap_size;
        r.rtv = Some(rtv);
        r.swapchain = Some(outcome.swapchain);
        r.swapchain_flags = outcome.flags;
        r.tearing_enabled = outcome.tearing;
        r.waitable = outcome.waitable;
        {
            let _guard = r.shared.lock_render();
            r.setup_states();
        }
        Ok(r)
    }

    /// 在 `SharedDevice::lock_render()` 保护下执行闭包，释锁后再于锁外触发待发 UI 唤醒。
    fn with_render_lock<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let out = {
            let shared = Arc::clone(&self.shared);
            let _render_guard = shared.lock_render();
            f(self)
        };
        if let Some(m) = self.managed.as_ref() {
            m.state.flush_ui_wake();
        }
        out
    }

    /// 热切换呈现目标（可在 `Panel` 与独立 `HWND` 间无缝切换且复用当前设备与最后一帧）。
    pub fn retarget(&mut self, target: SurfaceTarget) -> Result<()> {
        self.with_render_lock(|this| this.retarget_checked_locked(target))
    }

    fn apply_pending_retarget(&mut self) {
        let Some(target) = self.control.take_pending_retarget() else {
            return;
        };
        if let Err(err) = self.retarget_checked_locked(target) {
            tracing::warn!("[render] 热切换呈现目标失败：{err}");
        }
    }

    /// 让绘制走单抽头着色器（改动之前的纯双线性路径），供实测用例对照。
    #[cfg(test)]
    fn force_single_tap_for_test(&mut self) {
        self.force_single_tap = true;
    }

    pub(crate) fn setup_states(&self) {
        unsafe {
            if let Some(b) = self.blend_state.as_ref() {
                self.context
                    .OMSetBlendState(Some(b), Some(&[0.0; 4]), 0xFFFF_FFFF);
            }
            if let Some(r) = self.raster_state.as_ref() {
                self.context.RSSetState(r);
            }
        }
    }

    fn viewport(&self) -> D3D11_VIEWPORT {
        let (sw, sh) = self.swap_size;
        let (vw, vh) = if self.video_size.0 == 0 {
            (sw, sh)
        } else {
            self.video_size
        };
        if sw == 0 || sh == 0 || vw == 0 || vh == 0 {
            return D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: 0.0,
                Height: 0.0,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
        }
        let scale = (sw as f32 / vw as f32).min(sh as f32 / vh as f32);
        D3D11_VIEWPORT {
            TopLeftX: (sw as f32 - vw as f32 * scale) * 0.5,
            TopLeftY: (sh as f32 - vh as f32 * scale) * 0.5,
            Width: vw as f32 * scale,
            Height: vh as f32 * scale,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }
    }

    fn nv12_srvs(
        device: &ID3D11Device,
        tex: &ID3D11Texture2D,
    ) -> windows::core::Result<[ID3D11ShaderResourceView; 2]> {
        let mk = |format| D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut y = None;
        unsafe {
            device.CreateShaderResourceView(tex, Some(&mk(DXGI_FORMAT_R8_UNORM)), Some(&mut y))
        }?;
        let mut uv = None;
        unsafe {
            device.CreateShaderResourceView(tex, Some(&mk(DXGI_FORMAT_R8G8_UNORM)), Some(&mut uv))
        }?;
        Ok([
            y.ok_or_else(windows::core::Error::from_win32)?,
            uv.ok_or_else(windows::core::Error::from_win32)?,
        ])
    }

    /// 取（或建）帧纹理的 `[Y, UV]` 视图。`Ok(None)` = 缺 UV 私有数据的分平面帧（异常），调用方丢弃该帧。
    fn get_or_create_srvs(
        &mut self,
        raw: usize,
        texture: &ID3D11Texture2D,
        format: DXGI_FORMAT,
    ) -> Result<Option<[ID3D11ShaderResourceView; 2]>> {
        if let Some((_, srvs)) = self.srv_cache.iter().find(|(key, _)| *key == raw) {
            return Ok(Some(srvs.clone()));
        }
        let built = match planar_srv::classify(format, || rc_d3d11::planar_uv_of(texture)) {
            planar_srv::SrvPlan::Nv12 => Self::nv12_srvs(&self.device, texture),
            planar_srv::SrvPlan::Planar(uv) => planar_srv::planar_srvs(&self.device, texture, &uv),
            planar_srv::SrvPlan::Stale => {
                if self.stale_warn.allow(std::time::Instant::now()) {
                    tracing::warn!("[render] 分平面帧缺少 UV 私有数据（异常），丢弃该帧");
                }
                return Ok(None);
            }
            planar_srv::SrvPlan::Unsupported => {
                return Err(Error::InvalidFrame(format!(
                    "render-win 不支持的解码纹理格式 {format:?}"
                )));
            }
        };
        let srvs = built.map_err(|err| {
            tracing::warn!("[render] 创建 NV12 着色器视图失败：{err}");
            mfw(err)
        })?;
        if self.srv_cache.len() >= SRV_CACHE_CAP {
            self.srv_cache.remove(0);
        }
        self.srv_cache.push((raw, srvs.clone()));
        Ok(Some(srvs))
    }

    /// 因分平面 缺少 UV 私有数据而被丢弃的过期帧累计数（`Relaxed`）。
    pub fn stale_frames(&self) -> u64 {
        self.stale_frames.load(Ordering::Relaxed)
    }

    /// 读取渲染器阶段时间线统计快照（方案 §4 R-c：decode→submit 与 submit→present p50/p99）。
    pub fn stage_timing_snapshot(&self) -> stage_timing::StageTimingSnapshot {
        self.stage_timing.snapshot(self.stale_frames())
    }

    /// 应用构造配置（保留 `RC_PRESENT_MODE=vsync` 环境变量强制覆写）。
    pub(crate) fn apply_config(&mut self, cfg: &D3d11RendererConfig) {
        let env_force_vsync = matches!(PerfFlags::from_env().present_mode, PresentModePref::Vsync);
        self.vsync = cfg.vsync || env_force_vsync;
        self.cursor_compositing = cfg.cursor_compositing;
        if let Some(start) = cfg.session_start {
            self.session_start = start;
        }
    }

    /// 当前已启用的轻量防突发节拍目标帧率（`None` 表示关闭）。
    pub fn pacing_fps(&self) -> Option<u32> {
        self.pacer.as_ref().map(pacing::AntiBurstPacer::fps)
    }

    /// 会话时钟原点。
    pub fn session_start(&self) -> Instant {
        self.session_start
    }

    /// 当前缓存的 D7 光标状态。
    pub fn cursor_state(&self) -> CursorState {
        self.cursor
    }

    /// 当前是否开启 D7 光标本地合成。
    pub fn cursor_compositing_enabled(&self) -> bool {
        self.cursor_compositing
    }

    /// 当前已缓存的 D7 光标形状 id。
    pub fn cursor_shape_id(&self) -> Option<u64> {
        self.cursor_overlay.shape_id()
    }

    /// D7 光标形状 GPU 纹理上传次数（同 id 命中缓存不递增）。
    pub fn cursor_shape_uploads(&self) -> u64 {
        self.cursor_overlay.upload_count()
    }

    /// 当前绑定交换链的 COM 指针地址（受管面板待接替期间回退返回面板强引用指针；无交换链返回 `0`）。
    pub fn surface_ptr(&self) -> usize {
        if let Some(sc) = self.swapchain.as_ref() {
            return sc.as_raw() as usize;
        }
        self.managed
            .as_ref()
            .and_then(|m| m.panel_swapchain.as_ref())
            .map(|sc| sc.as_raw() as usize)
            .unwrap_or(0)
    }

    fn active_still(&self) -> Option<&StillLayer> {
        self.still.as_ref().filter(|layer| layer.active)
    }

    /// 画一笔：视频帧（三个纹理槽：Y、UV、叠加层或占位）按 letterbox 视口铺满整个渲染目标。
    /// `clear`：存在黑边区域时清成黑色；全屏铺满时跳过全屏清屏以省去冗余写入。
    fn draw(
        &self,
        rtv: &ID3D11RenderTargetView,
        srvs: &[ID3D11ShaderResourceView; 3],
        with_still: bool,
        clear: bool,
    ) {
        let viewport = self.viewport();
        let has_letterbox = viewport.TopLeftX > 0.5
            || viewport.TopLeftY > 0.5
            || viewport.Width + 0.5 < self.swap_size.0 as f32
            || viewport.Height + 0.5 < self.swap_size.1 as f32;
        // SAFETY: 渲染目标、着色器、采样器和三个视图都是活着的对象；视口按交换链尺寸算
        unsafe {
            self.context
                .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            if clear && has_letterbox {
                self.context
                    .ClearRenderTargetView(rtv, &[0.0f32, 0.0, 0.0, 1.0]);
            }
            self.context.RSSetViewports(Some(&[viewport]));
            // 单个全屏三角形（见 VS_SRC），不是 4 个顶点的三角形带
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.VSSetShader(&self.vs, None);
            #[cfg(test)]
            let ps = if self.force_single_tap {
                &self.ps_single_tap
            } else if with_still {
                &self.ps_still
            } else {
                &self.ps
            };
            #[cfg(not(test))]
            let ps = if with_still { &self.ps_still } else { &self.ps };
            self.context.PSSetShader(ps, None);
            self.context
                .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.context.PSSetShaderResources(
                0,
                Some(&[
                    Some(srvs[0].clone()),
                    Some(srvs[1].clone()),
                    Some(srvs[2].clone()),
                ]),
            );
            self.context.Draw(3, 0);
            // 画完就解绑：上下文不会替解码器的纹理环多攥着一份引用
            self.context
                .PSSetShaderResources(0, Some(&[None, None, None]));
        }
        // D7 本地光标叠加：仅当 cursor_compositing && visible && 已上传形状时绘制；返回前自动恢复默认混合状态。
        self.cursor_overlay.draw_onto_bound_rtv(
            &self.context,
            &self.sampler,
            self.blend_state.as_ref(),
            self.swap_size,
            self.cursor,
            self.cursor_compositing,
        );
        // 后台缓冲不再被占着（ResizeBuffers 要求它没有引用）
        unsafe {
            self.context.OMSetRenderTargets(None, None);
        }
    }

    /// 画一笔并呈现，精确区分已提交、等待句柄超时未画与失败（§5.2.4）。
    pub(crate) fn composite_inner(
        &mut self,
        srvs: &[ID3D11ShaderResourceView; 3],
        with_still: bool,
        clear: bool,
        nonblocking_wait: bool,
    ) -> panel_resize::CompositeOutcome {
        let (Some(rtv), Some(swapchain)) = (self.rtv.as_ref().cloned(), self.swapchain.clone())
        else {
            self.diag.no_drawable_drops.fetch_add(1, Ordering::Relaxed);
            return panel_resize::CompositeOutcome::Failed(windows::Win32::Foundation::E_FAIL.0);
        };
        if let Some(handle) = self.waitable {
            let timeout_ms = if nonblocking_wait { 1 } else { 8 };
            let wait = unsafe { WaitForSingleObjectEx(handle, timeout_ms, false) };
            if wait == WAIT_TIMEOUT {
                self.diag.no_drawable_drops.fetch_add(1, Ordering::Relaxed);
                return panel_resize::CompositeOutcome::WaitTimeout;
            }
        }
        self.draw(&rtv, srvs, with_still, clear);
        self.hud_overlay.draw_onto_backbuffer(
            &self.device,
            &swapchain,
            self.swap_size,
            &self.control.hud,
        );
        let allow_tearing = !self.vsync && self.tearing_enabled;
        let (interval, flags) = if allow_tearing {
            (0u32, DXGI_PRESENT_ALLOW_TEARING)
        } else {
            (if self.vsync { 1u32 } else { 0u32 }, DXGI_PRESENT(0))
        };
        // SAFETY: 交换链有效
        let present_result = unsafe { swapchain.Present(interval, flags) };
        if present_result.is_err() {
            self.diag.no_drawable_drops.fetch_add(1, Ordering::Relaxed);
            let err = windows::core::Error::from_hresult(present_result);
            tracing::warn!("[render] Present 失败：{err}");
            return panel_resize::CompositeOutcome::Failed(present_result.0);
        }
        self.diag
            .presented_drawables
            .fetch_add(1, Ordering::Relaxed);
        panel_resize::CompositeOutcome::Presented
    }

    /// 用保留的上一帧重画一遍（带上现在的叠加层）并呈现；`clear=true` 用于尺寸/矩阵变更后的新后台缓冲。
    pub(crate) fn redraw_with_clear(&mut self, clear: bool) -> panel_resize::CompositeOutcome {
        let Some(last) = self.last_frame.as_ref() else {
            return panel_resize::CompositeOutcome::Failed(windows::Win32::Foundation::E_FAIL.0);
        };
        let srvs = [
            last.srvs[0].clone(),
            last.srvs[1].clone(),
            self.active_still()
                .map(|layer| layer.srv.clone())
                .unwrap_or_else(|| self.blank.clone()),
        ];
        let with_still = self.active_still().is_some();
        self.composite_inner(&srvs, with_still, clear, false)
    }

    fn redraw(&mut self) -> Result<()> {
        if self.last_frame.is_none() {
            return Err(Error::InvalidFrame("还没有画面，没法叠补丁".into()));
        }
        // §5.2.2 / B4：禁止在无效 RTV、待重绑、故障恢复中或半更新矩阵/尺寸上提交静止补丁重画
        if self.rtv.is_none() {
            return Ok(());
        }
        if let Some(m) = self.managed.as_ref() {
            if m.target_kind == panel::RenderTargetKind::Panel {
                let geom_aligned = m.state.desired().is_none_or(|d| {
                    d.geometry.physical_size == self.swap_size
                        && m.state
                            .applied_matrix()
                            .is_some_and(|am| am.bits_eq(d.geometry.matrix))
                });
                if m.state.needs_rebind() || m.state.failure().is_some() || !geom_aligned {
                    return Ok(());
                }
            }
        }
        // 隔离共享设备上下文状态，防止单应用镜像等窗口覆盖混合/光栅状态（§5.2.2）
        self.setup_states();
        match self.redraw_with_clear(false) {
            panel_resize::CompositeOutcome::Presented
            | panel_resize::CompositeOutcome::WaitTimeout => Ok(()),
            panel_resize::CompositeOutcome::Failed(hr) => {
                if panel_resize::is_fatal_dxgi_hresult(hr) {
                    if let Some(m) = self.managed.as_mut() {
                        let fail = panel::SurfaceFailure {
                            stage: panel::RecoveryStage::DeviceLost,
                            hresult: hr,
                            fatal: true,
                        };
                        m.state.record_failure(fail);
                        m.log_failure_if_changed(fail);
                    }
                    self.last_frame = None;
                }
                Err(Error::InvalidFrame(format!(
                    "Present 失败：0x{:08X}",
                    hr as u32
                )))
            }
        }
    }

    /// 叠加层还没有、或者尺寸和视频对不上：按视频尺寸建一张。
    fn ensure_still_layer(&mut self) -> Result<()> {
        let size = self.video_size;
        if self.still.as_ref().is_some_and(|layer| layer.size == size) {
            return Ok(());
        }
        if size.0 == 0 || size.1 == 0 {
            return Err(Error::InvalidFrame("视频尺寸未知，建不了叠加层".into()));
        }
        self.still = Some(create_still_layer(&self.device, size.0, size.1)?);
        Ok(())
    }

    /// Present 失败（设备丢失之类）之后重建后台缓冲的视图。
    fn recover_after_present_failure(&mut self) {
        self.rtv = None;
        let Some(chain) = self.swapchain.as_ref() else {
            return;
        };
        match create_backbuffer_rtv(&self.device, chain) {
            Ok(rtv) => self.rtv = Some(rtv),
            Err(err) => tracing::warn!("[render] 重建后台缓冲视图失败：{err}"),
        }
    }
}

/// 校验一块补丁：矩形非空、在画面内、像素格式和长度对得上。
fn validate_still_tile(patch: &StillTilePatch, frame: (u32, u32)) -> Result<()> {
    let rect = patch.rect;
    if rect.width == 0 || rect.height == 0 {
        return Err(Error::InvalidFrame(format!(
            "still tile rect must be non-empty, got {rect:?}"
        )));
    }
    if !matches!(patch.format, PixelFormat::Bgra8 | PixelFormat::Rgba8) {
        return Err(Error::InvalidFrame(format!(
            "still tile requires Rgba8/Bgra8, got {:?}",
            patch.format
        )));
    }
    let right = u64::from(rect.x) + u64::from(rect.width);
    let bottom = u64::from(rect.y) + u64::from(rect.height);
    if right > u64::from(frame.0) || bottom > u64::from(frame.1) {
        return Err(Error::InvalidFrame(format!(
            "still tile {:?} out of frame bounds {frame:?}",
            patch.rect
        )));
    }
    let expected = rect.width as usize * rect.height as usize * 4;
    if patch.pixels.len() != expected {
        return Err(Error::InvalidFrame(format!(
            "still tile pixel len {} != expected {expected}",
            patch.pixels.len()
        )));
    }
    Ok(())
}

/// 把一块补丁的像素写成叠加层要的样子：BGRA、不透明（预乘 alpha 之后就是它本身）。
fn tile_pixels_for_layer(patch: &StillTilePatch) -> Vec<u8> {
    let mut pixels = patch.pixels.clone();
    let swap_red_blue = patch.format == PixelFormat::Rgba8;
    for pixel in pixels.as_chunks_mut::<4>().0 {
        if swap_red_blue {
            pixel.swap(0, 2);
        }
        pixel[3] = 255;
    }
    pixels
}

fn mfw(e: windows::core::Error) -> Error {
    Error::InvalidConfig(format!("{e:?}"))
}

fn swapchain_size_of(chain: &IDXGISwapChain1) -> (u32, u32) {
    let desc = unsafe { chain.GetDesc() }.unwrap_or_default();
    (desc.BufferDesc.Width, desc.BufferDesc.Height)
}

fn create_backbuffer_rtv(
    device: &ID3D11Device,
    chain: &IDXGISwapChain1,
) -> Result<ID3D11RenderTargetView> {
    let back: ID3D11Texture2D = unsafe { chain.GetBuffer(0) }.map_err(mfw)?;
    let desc = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
        Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_RENDER_TARGET_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
        },
    };
    let mut rtv = None;
    unsafe { device.CreateRenderTargetView(&back, Some(&desc), Some(&mut rtv)) }.map_err(mfw)?;
    rtv.ok_or_else(|| Error::InvalidConfig("CreateRenderTargetView 未返回".into()))
}

fn create_render_states(
    device: &ID3D11Device,
) -> (Option<ID3D11BlendState>, Option<ID3D11RasterizerState>) {
    let blend = D3D11_BLEND_DESC {
        AlphaToCoverageEnable: FALSE,
        IndependentBlendEnable: FALSE,
        RenderTarget: [D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: FALSE,
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_ZERO,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_ZERO,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        }; 8],
    };
    let mut blend_state: Option<ID3D11BlendState> = None;
    let _ = unsafe { device.CreateBlendState(&blend, Some(&mut blend_state)) };
    let raster = D3D11_RASTERIZER_DESC {
        FillMode: D3D11_FILL_SOLID,
        CullMode: D3D11_CULL_NONE,
        FrontCounterClockwise: FALSE,
        DepthBias: 0,
        DepthBiasClamp: 0.0,
        SlopeScaledDepthBias: 0.0,
        DepthClipEnable: FALSE,
        ScissorEnable: FALSE,
        MultisampleEnable: FALSE,
        AntialiasedLineEnable: FALSE,
    };
    let mut raster_state: Option<ID3D11RasterizerState> = None;
    let _ = unsafe { device.CreateRasterizerState(&raster, Some(&mut raster_state)) };
    (blend_state, raster_state)
}

fn inspect_external_swapchain(swapchain: IDXGISwapChain1) -> SwapchainOutcome {
    let flags = match unsafe { swapchain.GetDesc1() } {
        Ok(desc) => DXGI_SWAP_CHAIN_FLAG(desc.Flags as i32),
        Err(_) => DXGI_SWAP_CHAIN_FLAG(0),
    };
    let tearing = (flags.0 & DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0) != 0;
    let waitable = if (flags.0 & DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0) != 0 {
        init_waitable_latency(&swapchain)
    } else {
        None
    };
    SwapchainOutcome {
        swapchain,
        flags,
        tearing,
        waitable,
    }
}

fn init_waitable_latency(swapchain: &IDXGISwapChain1) -> Option<HANDLE> {
    let sc2: IDXGISwapChain2 = swapchain.cast().ok()?;
    unsafe {
        let _ = sc2.SetMaximumFrameLatency(1);
        let h = sc2.GetFrameLatencyWaitableObject();
        (!h.is_invalid()).then_some(h)
    }
}

fn create_hwnd_swapchain(
    device: &ID3D11Device,
    hwnd: windows::Win32::Foundation::HWND,
    width: u32,
    height: u32,
) -> Result<SwapchainOutcome> {
    let dxgi: windows::Win32::Graphics::Dxgi::IDXGIDevice = device.cast().map_err(mfw)?;
    let adapter = unsafe { dxgi.GetAdapter() }.map_err(mfw)?;
    let factory: windows::Win32::Graphics::Dxgi::IDXGIFactory2 =
        unsafe { adapter.GetParent() }.map_err(mfw)?;
    let want_tearing = !matches!(PerfFlags::from_env().present_mode, PresentModePref::Vsync)
        && supports_allow_tearing(device);

    let mut candidate_flags = Vec::new();
    if want_tearing {
        candidate_flags.push((
            DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT | DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING,
            true,
        ));
    }
    candidate_flags.push((DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, false));
    if want_tearing {
        candidate_flags.push((DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, true));
    }
    candidate_flags.push((DXGI_SWAP_CHAIN_FLAG(0), false));

    let mut last_err = None;
    for (flags, tearing) in candidate_flags {
        for swap_effect in [
            DXGI_SWAP_EFFECT_FLIP_DISCARD,
            DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        ] {
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: FALSE,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: windows::Win32::Graphics::Dxgi::DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: swap_effect,
                AlphaMode: windows::Win32::Graphics::Dxgi::Common::DXGI_ALPHA_MODE_IGNORE,
                Flags: flags.0 as u32,
            };
            match unsafe { factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None) } {
                Ok(swapchain) => {
                    let waitable =
                        if (flags.0 & DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0) != 0 {
                            init_waitable_latency(&swapchain)
                        } else {
                            None
                        };
                    return Ok(SwapchainOutcome {
                        swapchain,
                        flags,
                        tearing,
                        waitable,
                    });
                }
                Err(err) => last_err = Some(err),
            }
        }
    }
    Err(mfw(last_err.unwrap_or_else(|| {
        windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "创建 HWND 交换链失败")
    })))
}

fn create_composition_swapchain(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<SwapchainOutcome> {
    let dxgi: windows::Win32::Graphics::Dxgi::IDXGIDevice = device.cast().map_err(mfw)?;
    let adapter = unsafe { dxgi.GetAdapter() }.map_err(mfw)?;
    let factory: windows::Win32::Graphics::Dxgi::IDXGIFactory2 =
        unsafe { adapter.GetParent() }.map_err(mfw)?;

    let mut last_err = None;
    for flags in [
        DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
        DXGI_SWAP_CHAIN_FLAG(0),
    ] {
        for swap_effect in [
            DXGI_SWAP_EFFECT_FLIP_DISCARD,
            DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        ] {
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: FALSE,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: windows::Win32::Graphics::Dxgi::DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                // `DXGI_SCALING_NONE` 在部分驱动上建不出 composition 交换链，与会话表面一致用 STRETCH
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: swap_effect,
                AlphaMode: windows::Win32::Graphics::Dxgi::Common::DXGI_ALPHA_MODE_IGNORE,
                Flags: flags.0 as u32,
            };
            match unsafe { factory.CreateSwapChainForComposition(device, &desc, None) } {
                Ok(swapchain) => {
                    let waitable =
                        if (flags.0 & DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0) != 0 {
                            init_waitable_latency(&swapchain)
                        } else {
                            None
                        };
                    return Ok(SwapchainOutcome {
                        swapchain,
                        flags,
                        tearing: false,
                        waitable,
                    });
                }
                Err(err) => last_err = Some(err),
            }
        }
    }
    Err(mfw(last_err.unwrap_or_else(|| {
        windows::core::Error::new(
            windows::Win32::Foundation::E_FAIL,
            "创建 composition 交换链失败",
        )
    })))
}

/// 建一张 `width × height` 的 BGRA 纹理（着色器资源；创建时内容全零）。
fn create_bgra_texture(device: &ID3D11Device, width: u32, height: u32) -> Result<ID3D11Texture2D> {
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
                Usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE_DEFAULT,
                BindFlags: windows::Win32::Graphics::Direct3D11::D3D11_BIND_SHADER_RESOURCE.0
                    as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            },
            None,
            Some(&mut texture),
        )
    }
    .map_err(|e| Error::InvalidConfig(format!("创建 BGRA 纹理失败：{e}")))?;
    texture.ok_or_else(|| Error::InvalidConfig("BGRA 纹理未返回".into()))
}

/// 建静止补丁的叠加层：既当着色器资源（画的时候采样），又当渲染目标（按矩形清零）。
fn create_still_layer(device: &ID3D11Device, width: u32, height: u32) -> Result<StillLayer> {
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
                Usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE_DEFAULT,
                BindFlags: (windows::Win32::Graphics::Direct3D11::D3D11_BIND_SHADER_RESOURCE
                    | windows::Win32::Graphics::Direct3D11::D3D11_BIND_RENDER_TARGET)
                    .0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            },
            None,
            Some(&mut texture),
        )
    }
    .map_err(|e| Error::InvalidConfig(format!("创建叠加层纹理失败：{e}")))?;
    let texture = texture.ok_or_else(|| Error::InvalidConfig("叠加层纹理未返回".into()))?;
    let srv = bgra_srv(device, &texture)?;
    let mut rtv = None;
    unsafe { device.CreateRenderTargetView(&texture, None, Some(&mut rtv)) }
        .map_err(|e| Error::InvalidConfig(format!("创建叠加层渲染目标失败：{e}")))?;
    let rtv = rtv.ok_or_else(|| Error::InvalidConfig("叠加层渲染目标未返回".into()))?;
    Ok(StillLayer {
        texture,
        srv,
        rtv,
        size: (width, height),
        active: false,
        needs_clear: false,
    })
}

fn bgra_srv(device: &ID3D11Device, texture: &ID3D11Texture2D) -> Result<ID3D11ShaderResourceView> {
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
        .map_err(|e| Error::InvalidConfig(format!("创建 BGRA 着色器视图失败：{e}")))?;
    srv.ok_or_else(|| Error::InvalidConfig("BGRA 着色器视图未返回".into()))
}

/// 1×1 的全透明纹理的视图：没有叠加层时占着第三个槽。
fn create_blank_srv(device: &ID3D11Device) -> Result<ID3D11ShaderResourceView> {
    bgra_srv(device, &create_bgra_texture(device, 1, 1)?)
}

fn compile_blob(src: &str, entry: &str, target: &str) -> windows::core::Result<ID3DBlob> {
    // 两个像素着色器共用「视频 → RGB」那一段和锐化参数那一段：编译前拼进去
    let src = src.replace("VIDEO", PS_VIDEO).replace("SETUP", PS_SETUP);
    let entry_z = format!("{entry}\0");
    let target_z = format!("{target}\0");
    let mut blob = None;
    let mut err = None;
    unsafe {
        D3DCompile(
            src.as_ptr() as *const core::ffi::c_void,
            src.len(),
            None,
            None,
            None,
            windows::core::PCSTR::from_raw(entry_z.as_ptr()),
            windows::core::PCSTR::from_raw(target_z.as_ptr()),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut blob,
            Some(&mut err),
        )
    }?;
    blob.ok_or_else(windows::core::Error::from_win32)
}

fn compile_vs(device: &ID3D11Device) -> Result<ID3D11VertexShader> {
    let blob = compile_blob(VS_SRC, "main", "vs_5_0").map_err(mfw)?;
    let mut vs = None;
    unsafe {
        device.CreateVertexShader(
            std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()),
            None,
            Some(&mut vs),
        )
    }
    .map_err(mfw)?;
    vs.ok_or_else(|| Error::InvalidConfig("CreateVertexShader 未返回".into()))
}

fn compile_ps(device: &ID3D11Device, src: &str) -> Result<ID3D11PixelShader> {
    let blob = compile_blob(src, "main", "ps_5_0").map_err(mfw)?;
    let mut ps = None;
    unsafe {
        device.CreatePixelShader(
            std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize()),
            None,
            Some(&mut ps),
        )
    }
    .map_err(mfw)?;
    ps.ok_or_else(|| Error::InvalidConfig("CreatePixelShader 未返回".into()))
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
    unsafe { device.CreateSamplerState(&desc, Some(&mut state)) }.map_err(mfw)?;
    state.ok_or_else(|| Error::InvalidConfig("CreateSamplerState 未返回".into()))
}

impl Renderer for RendererWin {
    fn present(&mut self, frame: DecodedFrame) -> Result<Timestamp> {
        let FrameTexture::D3D11(raw) = frame.texture else {
            return Err(Error::InvalidFrame(format!(
                "render-win 仅支持 D3D11 纹理，收到 {:?}",
                frame.texture
            )));
        };
        // 防突发节拍等待必须在 `SharedDevice::lock_render()` 之外执行，绝不持共享渲染锁休眠阻塞其他窗口渲染器。
        // 这里只读 `peek_wait`，锚点仅在 `CompositeOutcome::Presented` 后提交，避免跳过/过期/超时帧污染下一帧节拍。
        if !self.vsync {
            if let Some(pacer) = self.pacer.as_ref() {
                let now = Instant::now();
                let wait = pacer.peek_wait(now);
                if !wait.is_zero() {
                    pacing::pace_sleep_until(now + wait);
                }
            }
        }
        self.with_render_lock(|this| {
            let holder = this.ensure_managed_holder_active_locked()?;
            if holder == panel_resize::HolderStatus::Superseded {
                return Ok(Timestamp(rc_win32core::host_time_us() as u32));
            }
            // 只借用、不接管引用计数：纹理由解码器的纹理环持有。之前这里把指针 transmute 成
            // COM 对象再 Drop，等于每帧多 Release 一次，解码器的纹理被提前销毁。
            let texture = unsafe { ID3D11Texture2D::from_raw_borrowed(&raw) }
                .ok_or_else(|| Error::InvalidFrame("解码帧纹理指针为空".into()))?;

            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { texture.GetDesc(&mut desc) };
            let new_size = (desc.Width, desc.Height);
            // 先清缓存、再取视图：世代变化或尺寸变化时旧指针可能复用，必须保证拿到的是新缓存。
            // 注意：DECODER_EPOCH 为全进程世代，仅清 srv_cache，绝不借此作废 last_frame（R04）。
            let epoch_changed = this.epoch.changed(rc_d3d11::decoder_epoch());
            let size_changed = this.video_size != new_size;
            if planar_srv::needs_cache_clear(epoch_changed, size_changed) {
                this.srv_cache.clear();
            }
            // 先解析视图（可能 Stale / Unsupported），成功后才提交 video_size / still 状态
            let Some(srvs) = this.get_or_create_srvs(raw as usize, texture, desc.Format)? else {
                // 过期帧：不画、不动 video_size / still / last_frame，屏幕沿用上一帧
                this.stale_frames.fetch_add(1, Ordering::Relaxed);
                return Ok(Timestamp(rc_win32core::host_time_us() as u32));
            };
            if size_changed {
                this.still = None;
                this.video_size = new_size;
                if let Some(m) = this.managed.as_mut() {
                    m.stream_gen = m.stream_gen.wrapping_add(1).max(1);
                }
            } else if let Some(layer) = this.still.as_mut() {
                // 仅失活并标记惰性清零，复用已分配的叠加层显存
                if layer.active {
                    layer.active = false;
                    layer.needs_clear = true;
                }
            }
            // 只要帧有效就立即记入 last_frame：重绑在途或等待旧持有者释清期间到达的唯一帧也不会丢失（R04/R05）
            this.last_frame = Some(LastFrame { srvs: srvs.clone() });
            if holder != panel_resize::HolderStatus::Active {
                return Ok(Timestamp(rc_win32core::host_time_us() as u32));
            }

            this.apply_pending_retarget();
            let (synced_desired, synced_buf_epoch) = if this.managed.is_some() {
                match this.sync_managed_panel_locked(false)? {
                    panel_resize::PanelSyncStatus::Ready { desired, buf_epoch } => {
                        (desired, buf_epoch)
                    }
                    _ => return Ok(Timestamp(rc_win32core::host_time_us() as u32)),
                }
            } else {
                (None, 0)
            };
            // 每次绘制确保混合与光栅状态未被其他窗口渲染器覆盖
            this.setup_states();
            let blank = this.blank.clone();
            let submit_us = rc_win32core::host_time_us() as u32;
            match this.composite_inner(
                &[srvs[0].clone(), srvs[1].clone(), blank],
                false,
                true,
                !cfg!(test),
            ) {
                panel_resize::CompositeOutcome::Presented => {
                    let present_done_us = rc_win32core::host_time_us() as u32;
                    if this
                        .stage_timing
                        .record(frame.decode_done_ts.0, submit_us, present_done_us)
                    {
                        let snap = this.stage_timing.snapshot(this.stale_frames());
                        tracing::debug!(
                            "[render-timing] frames={} stale={} decode->submit p50/p99={}/{}µs submit->present p50/p99={}/{}µs",
                            snap.frames,
                            snap.stale_frames,
                            snap.decode_to_submit_p50_us,
                            snap.decode_to_submit_p99_us,
                            snap.submit_to_present_p50_us,
                            snap.submit_to_present_p99_us,
                        );
                    }
                    this.record_present_committed_locked(synced_desired, synced_buf_epoch);
                    if !this.vsync {
                        if let Some(pacer) = this.pacer.as_mut() {
                            pacer.commit(Instant::now());
                        }
                    }
                    Ok(Timestamp(present_done_us))
                }
                panel_resize::CompositeOutcome::WaitTimeout => {
                    // 等待句柄超时：绝不伪造已提交快照，也不清空有效 last_frame
                    Ok(Timestamp(rc_win32core::host_time_us() as u32))
                }
                panel_resize::CompositeOutcome::Failed(hr) => {
                    let fatal = panel_resize::is_fatal_dxgi_hresult(hr);
                    if let Some(m) = this.managed.as_mut() {
                        let fail = panel::SurfaceFailure {
                            stage: if fatal {
                                panel::RecoveryStage::DeviceLost
                            } else {
                                panel::RecoveryStage::Present
                            },
                            hresult: hr,
                            fatal,
                        };
                        m.state.record_failure(fail);
                        m.log_failure_if_changed(fail);
                    }
                    if fatal {
                        this.last_frame = None;
                    } else {
                        // 非致命失败重建 RTV 并保留 last_frame 以便恢复后立即重画（R04）
                        this.recover_after_present_failure();
                    }
                    Err(Error::InvalidFrame(format!(
                        "Present 失败：0x{:08X}",
                        hr as u32
                    )))
                }
            }
        })
    }

    fn resize(&mut self, size: (u32, u32)) -> Result<()> {
        if size.0 == 0 || size.1 == 0 {
            return Err(Error::InvalidConfig("resize 尺寸非法".into()));
        }
        self.with_render_lock(|this| {
            if this.ensure_managed_holder_active_locked()? != panel_resize::HolderStatus::Active {
                return Ok(());
            }
            this.apply_pending_retarget();
            if this
                .managed
                .as_ref()
                .is_some_and(|m| m.target_kind == panel::RenderTargetKind::Panel)
            {
                let _ = this.sync_managed_panel_locked(true)?;
                return Ok(());
            }
            this.resize_non_panel_locked(size)
        })
    }

    fn set_vsync(&mut self, on: bool) {
        self.vsync = on;
        if on {
            if let Some(pacer) = self.pacer.as_mut() {
                pacer.reset();
            }
        }
    }

    fn set_pacing_fps(&mut self, fps: Option<u32>) {
        self.pacer = fps.filter(|&f| f > 0).map(pacing::AntiBurstPacer::new);
    }

    fn set_cursor(&mut self, pos: (i32, i32), visible: bool) {
        self.cursor = CursorState { pos, visible };
    }

    fn set_cursor_shape(&mut self, shape: &CursorShape) -> Result<()> {
        shape.validate()?;
        // `ID3D11Device` 资源创建与 `D3DCompile` 均为线程安全且不触碰 `ID3D11DeviceContext`，
        // 无需持 `SharedDevice::lock_render()`，避免冷编译/纹理上传阻塞同卡其他窗口渲染。
        self.cursor_overlay.set_shape(&self.device, shape)?;
        Ok(())
    }

    fn set_cursor_compositing(&mut self, on: bool) {
        self.cursor_compositing = on;
    }

    fn apply_still_tile(&mut self, patch: &StillTilePatch) -> Result<()> {
        if self.last_frame.is_none() {
            return Err(Error::InvalidFrame("还没有画面，叠不了补丁".into()));
        }
        self.with_render_lock(|this| {
            if this.ensure_managed_holder_active_locked()? != panel_resize::HolderStatus::Active {
                return Ok(());
            }
            this.setup_states();
            let size = this.video_size;
            validate_still_tile(patch, size)?;
            this.ensure_still_layer()?;
            let Some(layer) = this.still.as_mut() else {
                return Err(Error::InvalidFrame("叠加层没建起来".into()));
            };
            if layer.needs_clear {
                // 复用旧纹理前清零透明通道，避免上一批静止补丁残留
                unsafe { this.context.ClearRenderTargetView(&layer.rtv, &[0.0; 4]) };
                layer.needs_clear = false;
            }
            let rect = patch.rect;
            let pixels = tile_pixels_for_layer(patch);
            let resource: windows::Win32::Graphics::Direct3D11::ID3D11Resource =
                layer.texture.clone().cast().map_err(mfw)?;
            // SAFETY: UpdateSubresource 按行读 `width × 4` 字节、共 `height` 行，正好是 pixels 的长度；
            // 框在矩形内（已经校验过）
            unsafe {
                this.context.UpdateSubresource(
                    &resource,
                    0,
                    Some(&D3D11_BOX {
                        left: rect.x,
                        top: rect.y,
                        front: 0,
                        right: rect.x + rect.width,
                        bottom: rect.y + rect.height,
                        back: 1,
                    }),
                    pixels.as_ptr().cast(),
                    rect.width * 4,
                    0,
                )
            };
            layer.active = true;
            // 屏幕静止时没有新帧：立刻用上一帧重画，补丁才看得见
            this.redraw()
        })
    }

    fn invalidate_still_tiles(&mut self, dirty_rects: &[Rect]) {
        self.with_render_lock(|this| {
            if this.ensure_managed_holder_active_locked().ok()
                != Some(panel_resize::HolderStatus::Active)
            {
                return;
            }
            let Some(layer) = this.still.as_mut().filter(|layer| layer.active) else {
                return;
            };
            if dirty_rects.is_empty() {
                return;
            }
            let rects: Vec<RECT> = dirty_rects
                .iter()
                .map(|rect| RECT {
                    left: rect.x as i32,
                    top: rect.y as i32,
                    right: (rect.x + rect.width) as i32,
                    bottom: (rect.y + rect.height) as i32,
                })
                .collect();
            let Ok(context) = this.context.cast::<ID3D11DeviceContext1>() else {
                return;
            };
            // SAFETY: 视图有效，颜色数组和矩形列表在调用期间存活。对着渲染目标视图清——
            // 对着色器资源视图清不掉（见 StillLayer::rtv）
            unsafe {
                context.ClearView(&layer.rtv, &[0.0; 4], Some(&rects));
            }
            let _ = this.redraw();
        });
    }

    fn clear_still_tiles(&mut self) {
        self.with_render_lock(|this| {
            if this.ensure_managed_holder_active_locked().ok()
                != Some(panel_resize::HolderStatus::Active)
            {
                return;
            }
            let cleared = match this.still.as_mut() {
                Some(layer) if layer.active => {
                    layer.active = false;
                    layer.needs_clear = true;
                    true
                }
                _ => false,
            };
            if cleared {
                // 画面上还贴着补丁（比如用户关了开关、而屏幕没动）：重画一遍把它们抹掉
                if let Err(err) = this.redraw() {
                    tracing::debug!("[render] 清掉叠加层后重画失败：{err}");
                }
            }
        });
    }

    fn diag_counters(&self) -> Option<Arc<RenderDiagCounters>> {
        Some(Arc::clone(&self.diag))
    }
}

/// platform-win 兼容配置。
#[derive(Debug, Clone)]
pub struct D3d11RendererConfig {
    /// 尺寸 (宽, 高)。
    pub size: (u32, u32),
    /// 垂直同步。
    pub vsync: bool,
    /// 会话起始时间（诊断/打点基准）。
    pub session_start: Option<std::time::Instant>,
    /// D7 本地光标合成开关。
    pub cursor_compositing: bool,
}

/// platform-win 兼容渲染器别名。
pub struct D3d11Renderer {
    inner: RendererWin,
}

impl D3d11Renderer {
    /// 创建渲染器（自建离屏 composition 交换链；用于没有预分配表面的会话，例如无界面诊断）。
    ///
    /// 以前这里传的是空指针 `Some(0)`，渲染器必然报「交换链指针无效」，于是凡是没带表面的
    /// 会话都降级成假的解码 / 呈现栈。
    pub fn new(cfg: D3d11RendererConfig) -> Result<Self> {
        let mut inner = RendererWin::new_with_offscreen_size(None, cfg.size)?;
        inner.apply_config(&cfg);
        Ok(Self { inner })
    }

    /// 从已注册的受管桌面面板表面创建（`rc-platform-win` 专用；查表失败报错不回退）。
    pub fn from_registered_panel(raw: usize, cfg: D3d11RendererConfig) -> Result<Self> {
        let mut inner = RendererWin::from_registered_panel(raw)?;
        inner.apply_config(&cfg);
        Ok(Self { inner })
    }

    /// 从预分配表面创建（外部兼容入口，领养交换链）。
    pub fn from_raw_panel(raw: usize, cfg: D3d11RendererConfig) -> Result<Self> {
        let mut inner = RendererWin::new(Some(raw))?;
        inner.apply_config(&cfg);
        Ok(Self { inner })
    }

    /// 为原生 Win32 窗口创建绑定到 `HWND` 的渲染器。
    pub fn from_hwnd(hwnd: usize, cfg: D3d11RendererConfig) -> Result<Self> {
        let mut inner = RendererWin::from_hwnd(hwnd, cfg.size.0, cfg.size.1)?;
        inner.apply_config(&cfg);
        Ok(Self { inner })
    }

    /// 在指定 `SharedDevice` 上为原生 Win32 窗口创建绑定到 `HWND` 的渲染器。
    pub fn from_hwnd_on(
        hwnd: usize,
        cfg: D3d11RendererConfig,
        shared: Arc<SharedDevice>,
    ) -> Result<Self> {
        let mut inner = RendererWin::from_hwnd_on(hwnd, cfg.size.0, cfg.size.1, shared)?;
        inner.apply_config(&cfg);
        Ok(Self { inner })
    }

    /// 当前绑定交换链的 COM 指针地址（诊断用）。
    pub fn surface_ptr(&self) -> usize {
        self.inner.surface_ptr()
    }

    /// 当前已启用的轻量防突发节拍目标帧率（`None` 表示关闭）。
    pub fn pacing_fps(&self) -> Option<u32> {
        self.inner.pacing_fps()
    }

    /// 会话时钟原点。
    pub fn session_start(&self) -> Instant {
        self.inner.session_start()
    }

    /// 当前缓存的 D7 光标状态。
    pub fn cursor_state(&self) -> CursorState {
        self.inner.cursor_state()
    }

    /// 当前是否开启 D7 光标本地合成。
    pub fn cursor_compositing_enabled(&self) -> bool {
        self.inner.cursor_compositing_enabled()
    }

    /// 当前已缓存的 D7 光标形状 id。
    pub fn cursor_shape_id(&self) -> Option<u64> {
        self.inner.cursor_shape_id()
    }

    /// D7 光标形状 GPU 纹理上传次数。
    pub fn cursor_shape_uploads(&self) -> u64 {
        self.inner.cursor_shape_uploads()
    }

    /// 渲染器引用。
    pub fn renderer(&self) -> &RendererWin {
        &self.inner
    }

    /// 渲染器可变引用。
    pub fn renderer_mut(&mut self) -> &mut RendererWin {
        &mut self.inner
    }
}

impl Renderer for D3d11Renderer {
    fn present(&mut self, frame: DecodedFrame) -> Result<Timestamp> {
        self.inner.present(frame)
    }
    fn resize(&mut self, size: (u32, u32)) -> Result<()> {
        self.inner.resize(size)
    }
    fn set_vsync(&mut self, on: bool) {
        self.inner.set_vsync(on)
    }
    fn set_pacing_fps(&mut self, fps: Option<u32>) {
        self.inner.set_pacing_fps(fps)
    }
    fn set_cursor(&mut self, pos: (i32, i32), visible: bool) {
        self.inner.set_cursor(pos, visible)
    }
    fn set_cursor_shape(&mut self, shape: &CursorShape) -> Result<()> {
        self.inner.set_cursor_shape(shape)
    }
    fn set_cursor_compositing(&mut self, on: bool) {
        self.inner.set_cursor_compositing(on)
    }
    fn apply_still_tile(&mut self, patch: &StillTilePatch) -> Result<()> {
        self.inner.apply_still_tile(patch)
    }
    fn invalidate_still_tiles(&mut self, dirty_rects: &[Rect]) {
        self.inner.invalidate_still_tiles(dirty_rects)
    }
    fn clear_still_tiles(&mut self) {
        self.inner.clear_still_tiles()
    }
    fn diag_counters(&self) -> Option<Arc<RenderDiagCounters>> {
        self.inner.diag_counters()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use windows::Win32::Graphics::Direct3D11::{D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ};

    /// GPU 实机用例的互斥锁：这些用例共用 [`SharedDevice`] 的同一个 immediate context，
    /// 而 context 上的渲染目标 / 视口 / 着色器绑定是全局状态，并发跑会互相覆盖——读到的是
    /// 别的用例画的东西，污染严重时直接访问违例。设备带多线程保护只保证调用串行，不保证
    /// 状态隔离，所以实机用例必须自己排队。
    static GPU_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// 取 GPU 实机用例的独占权；另一个用例正在跑时会阻塞到它结束。
    fn lock_gpu() -> std::sync::MutexGuard<'static, ()> {
        // 前一个用例 panic 了也不能让后面的全部连锁失败
        GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn tile(rect: Rect, format: PixelFormat, fill: [u8; 4]) -> StillTilePatch {
        StillTilePatch {
            stream_epoch: 1,
            base_frame_seq: 1,
            rect,
            format,
            pixels: fill
                .iter()
                .copied()
                .cycle()
                .take((rect.width * rect.height * 4) as usize)
                .collect(),
        }
    }

    #[test]
    fn still_tiles_are_validated_before_they_touch_the_gpu() {
        let frame = (320u32, 180u32);
        assert!(validate_still_tile(
            &tile(Rect::new(0, 0, 32, 32), PixelFormat::Bgra8, [1; 4]),
            frame
        )
        .is_ok());
        // 空矩形
        assert!(validate_still_tile(
            &tile(Rect::new(0, 0, 0, 32), PixelFormat::Bgra8, [1; 4]),
            frame
        )
        .is_err());
        // 越界（右边、下边）
        assert!(validate_still_tile(
            &tile(Rect::new(300, 0, 32, 32), PixelFormat::Bgra8, [1; 4]),
            frame
        )
        .is_err());
        assert!(validate_still_tile(
            &tile(Rect::new(0, 160, 32, 32), PixelFormat::Bgra8, [1; 4]),
            frame
        )
        .is_err());
        // 贴着边正好：合法
        assert!(validate_still_tile(
            &tile(Rect::new(288, 148, 32, 32), PixelFormat::Bgra8, [1; 4]),
            frame
        )
        .is_ok());
        // 格式 / 长度
        assert!(validate_still_tile(
            &tile(Rect::new(0, 0, 32, 32), PixelFormat::Nv12, [1; 4]),
            frame
        )
        .is_err());
        let mut short = tile(Rect::new(0, 0, 32, 32), PixelFormat::Bgra8, [1; 4]);
        short.pixels.truncate(10);
        assert!(validate_still_tile(&short, frame).is_err());
    }

    #[test]
    fn tile_pixels_become_opaque_bgra() {
        // Bgra8：原样，alpha 换成不透明
        let bgra = tile(Rect::new(0, 0, 1, 1), PixelFormat::Bgra8, [1, 2, 3, 0]);
        assert_eq!(tile_pixels_for_layer(&bgra), vec![1, 2, 3, 255]);
        // Rgba8：红蓝对调
        let rgba = tile(Rect::new(0, 0, 1, 1), PixelFormat::Rgba8, [1, 2, 3, 0]);
        assert_eq!(tile_pixels_for_layer(&rgba), vec![3, 2, 1, 255]);
    }

    #[test]
    fn tiles_without_a_frame_or_outside_the_frame_are_rejected_without_a_swapchain_present() {
        let _gpu = lock_gpu();
        // 无 D3D11 的环境（CI 容器）建不出渲染器：这条断言要真机跑，跳过
        let Ok(mut renderer) = RendererWin::new(None) else {
            eprintln!("跳过：这台机器建不了 D3D11 渲染器");
            return;
        };
        // 还没有画面
        assert!(renderer
            .apply_still_tile(&tile(Rect::new(0, 0, 4, 4), PixelFormat::Bgra8, [255; 4]))
            .is_err());
    }

    /// 实机：补丁叠到保留的上一帧上，读回来的像素是对的。
    ///
    /// 翻转模型的交换链在锁屏会话里两个缓冲不按固定节奏轮换，从它身上读回不可靠；所以把
    /// 渲染器同一套绘制（`draw`）画到一张离屏渲染目标上读回——着色器、letterbox 视口、
    /// 叠加层的写入走的都是会话里的那条路。
    /// `cargo test -p rc-render-win still_tile_overlay -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn still_tile_overlay_lands_on_the_last_frame() {
        let _gpu = lock_gpu();
        let shared = SharedDevice::get().expect("D3D11");
        let mut renderer = RendererWin::new(None).expect("离屏交换链");
        // 320×180 的全黑 NV12 帧（Y = 16、UV = 128 → BT.709 有限范围的黑），交换链是 640×360，
        // 整整放大一倍：补丁块该落在输出像素 (80..160, 40..100) 这一块上
        let (width, height) = (320u32, 180u32);
        let texture = shared
            .create_nv12_texture(width, height)
            .expect("NV12 纹理");
        let mut plane = vec![16u8; (width * height) as usize];
        plane.resize((width * height * 3 / 2) as usize, 128);
        let resource: windows::Win32::Graphics::Direct3D11::ID3D11Resource =
            texture.clone().cast().expect("转资源");
        unsafe {
            shared
                .context()
                .UpdateSubresource(&resource, 0, None, plane.as_ptr().cast(), width, 0)
        };
        let frame = DecodedFrame {
            texture: FrameTexture::D3D11(Interface::as_raw(&texture)),
            decode_done_ts: Timestamp(0),
            width,
            height,
        };
        renderer.present(frame).expect("呈现黑帧");

        // 离屏渲染目标 + 读回暂存（640×360，和交换链一个尺寸）
        let device = shared.device();
        let usage_default = windows::Win32::Graphics::Direct3D11::D3D11_USAGE_DEFAULT;
        let usage_staging = windows::Win32::Graphics::Direct3D11::D3D11_USAGE_STAGING;
        let bind_rt = windows::Win32::Graphics::Direct3D11::D3D11_BIND_RENDER_TARGET;
        let cpu_read = windows::Win32::Graphics::Direct3D11::D3D11_CPU_ACCESS_READ;
        let mut target = None;
        unsafe {
            device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: 640,
                    Height: 360,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: usage_default,
                    BindFlags: bind_rt.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                },
                None,
                Some(&mut target),
            )
        }
        .expect("建离屏目标");
        let target = target.expect("离屏目标");
        let mut rtv = None;
        unsafe {
            device.CreateRenderTargetView(
                &target,
                Some(&D3D11_RENDER_TARGET_VIEW_DESC {
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                    Anonymous:
                        windows::Win32::Graphics::Direct3D11::D3D11_RENDER_TARGET_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
                        },
                }),
                Some(&mut rtv),
            )
        }
        .expect("建渲染目标视图");
        let rtv = rtv.expect("渲染目标视图");
        let mut staging = None;
        unsafe {
            device.CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: 640,
                    Height: 360,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: usage_staging,
                    BindFlags: 0,
                    CPUAccessFlags: cpu_read.0 as u32,
                    MiscFlags: 0,
                },
                None,
                Some(&mut staging),
            )
        }
        .expect("建读回纹理");
        let staging = staging.expect("读回纹理");
        let target_resource: windows::Win32::Graphics::Direct3D11::ID3D11Resource =
            target.clone().cast().expect("转资源");
        let staging_resource: windows::Win32::Graphics::Direct3D11::ID3D11Resource =
            staging.cast().expect("转资源");

        // 按渲染器此刻的状态画到离屏目标上，读回四个点：白块内 / 白块内靠边 / 远处 / 白块外紧邻
        type Samples = ([u8; 3], [u8; 3], [u8; 3], [u8; 3]);
        let snapshot = |renderer: &RendererWin, label: &str| -> Samples {
            let last = renderer.last_frame.as_ref().expect("有上一帧");
            let srvs = [
                last.srvs[0].clone(),
                last.srvs[1].clone(),
                renderer
                    .active_still()
                    .map(|layer| layer.srv.clone())
                    .unwrap_or_else(|| renderer.blank.clone()),
            ];
            renderer.draw(&rtv, &srvs, renderer.active_still().is_some(), true);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            let map_read = windows::Win32::Graphics::Direct3D11::D3D11_MAP_READ;
            unsafe {
                shared
                    .context()
                    .CopyResource(&staging_resource, &target_resource);
                shared
                    .context()
                    .Map(&staging_resource, 0, map_read, 0, Some(&mut mapped))
                    .expect("映射");
            }
            let pitch = mapped.RowPitch as usize;
            let sample = |x: usize, y: usize| -> [u8; 3] {
                let at = y * pitch + x * 4;
                // SAFETY: 映射期间可读，坐标在 640×360 内
                unsafe {
                    std::slice::from_raw_parts((mapped.pData as *const u8).add(at), 3)
                        .try_into()
                        .unwrap()
                }
            };
            let samples = (
                sample(120, 70),
                sample(158, 98),
                sample(300, 300),
                sample(164, 104),
            );
            unsafe {
                shared.context().Unmap(&staging_resource, 0);
            }
            eprintln!(
                "{label}：白块内 {:?} / 白块内靠边 {:?} / 远处 {:?} / 白块外紧邻 {:?}",
                samples.0, samples.1, samples.2, samples.3
            );
            samples
        };

        let all_black = |pixels: &[&[u8; 3]], what: &str| {
            for pixel in pixels {
                assert!(pixel.iter().all(|v| *v <= 5), "{what}：{pixel:?}");
            }
        };
        let (a, b, c, d) = snapshot(&renderer, "叠补丁之前");
        all_black(&[&a, &b, &c, &d], "没有补丁时整幅是黑的");

        let patch = tile(Rect::new(40, 20, 40, 30), PixelFormat::Bgra8, [255; 4]);
        renderer.apply_still_tile(&patch).expect("叠补丁");
        let (inside, inside_edge, outside, just_outside) = snapshot(&renderer, "叠白块之后");
        for channel in inside.iter().chain(inside_edge.iter()) {
            assert!(
                *channel >= 250,
                "白块内该是白的：{inside:?} {inside_edge:?}"
            );
        }
        all_black(&[&outside, &just_outside], "白块外");

        // 第二块（Rgba8 的红）：落在另一处，不碰第一块。输出坐标盖 (400..464, 200..264)
        let red = tile(
            Rect::new(200, 100, 32, 32),
            PixelFormat::Rgba8,
            [255, 0, 0, 255],
        );
        renderer.apply_still_tile(&red).expect("叠红块");
        let after_red = snapshot(&renderer, "叠红块之后");
        assert!(
            after_red.0.iter().all(|v| *v >= 250),
            "白块还在：{:?}",
            after_red.0
        );
        // 远处那个采样点 (300,300) 在红块 (400..464, 200..264) 之外：单独读红块中心
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            shared
                .context()
                .Map(&staging_resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("映射");
            let pitch = mapped.RowPitch as usize;
            // SAFETY: 映射期间可读，坐标在 640×360 内
            let at = 232 * pitch + 432 * 4;
            let red_center: [u8; 3] =
                std::slice::from_raw_parts((mapped.pData as *const u8).add(at), 3)
                    .try_into()
                    .unwrap();
            shared.context().Unmap(&staging_resource, 0);
            eprintln!("红块中心 {red_center:?}（期望 [0, 0, 255]：BGRA 里的纯红）");
            assert_eq!(red_center, [0, 0, 255]);
        }
        assert!(
            after_red.2.iter().all(|v| *v <= 5),
            "块外还是黑的：{:?}",
            after_red.2
        );

        // 按矩形作废红块那一带：红没了、白块还在
        renderer.invalidate_still_tiles(&[Rect::new(200, 100, 32, 32)]);
        let after_invalidate = snapshot(&renderer, "作废红块之后");
        assert!(
            after_invalidate.0.iter().all(|v| *v >= 250),
            "白块不受影响：{:?}",
            after_invalidate.0
        );
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            shared
                .context()
                .Map(&staging_resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .expect("映射");
            let pitch = mapped.RowPitch as usize;
            // SAFETY: 映射期间可读，坐标在 640×360 内
            let at = 232 * pitch + 432 * 4;
            let red_center: [u8; 3] =
                std::slice::from_raw_parts((mapped.pData as *const u8).add(at), 3)
                    .try_into()
                    .unwrap();
            shared.context().Unmap(&staging_resource, 0);
            eprintln!("作废之后红块中心 {red_center:?}（期望黑）");
            assert!(red_center.iter().all(|v| *v <= 5));
        }

        // 全部清掉：回到纯黑
        renderer.clear_still_tiles();
        let (a, b, c, d) = snapshot(&renderer, "全部清掉之后");
        all_black(&[&a, &b, &c, &d], "清掉之后整幅是黑的");
    }

    #[test]
    fn bt709_chroma_channels_map_u_to_blue_and_v_to_red() {
        // 着色器源码里的通道接线：R 只能取 V（c.y），B 只能取 U（c.x）。接反了就是 issue #19
        // 的红蓝互换——纯色度输入下红、蓝会跟着另一个分量走。
        assert!(
            PS_VIDEO.contains("rgb.r = y + 1.5748 * c.y;"),
            "红通道必须由 V（Cr）驱动：{PS_VIDEO}"
        );
        assert!(
            PS_VIDEO.contains("rgb.b = y + 1.8556 * c.x;"),
            "蓝通道必须由 U（Cb）驱动：{PS_VIDEO}"
        );
        assert!(
            PS_VIDEO.contains("rgb.g = y - 0.1873 * c.x - 0.4681 * c.y;"),
            "绿通道两个色度分量都要参与：{PS_VIDEO}"
        );
        // 写反的那两种写法一个都不该出现
        assert!(!PS_VIDEO.contains("rgb.r = y + 1.5748 * c.x;"));
        assert!(!PS_VIDEO.contains("rgb.b = y + 1.8556 * c.y;"));

        // 同一份系数下，纯色度输入里红随 V 单调、蓝随 U 单调：V 高 → 偏红；U 高 → 偏蓝
        let expand = |v: f64| (v - 0.5) * (255.0 / 224.0);
        let luma = (0.5 - 16.0 / 255.0) * (255.0 / 219.0);
        let red_of = |v: f64| luma + 1.5748 * expand(v);
        let blue_of = |u: f64| luma + 1.8556 * expand(u);
        assert!(red_of(0.9) > red_of(0.1), "V 越高越红");
        assert!(blue_of(0.9) > blue_of(0.1), "U 越高越蓝");
    }

    /// 实机：纯红 / 纯蓝 NV12 帧经着色器后读回是红 / 蓝，而不是互换。
    ///
    /// 现有离屏读回用例都拿 `UV = 128` 的灰阶帧，色度通道错了也看不出来（issue #19）。
    /// 这里按 BT.709 有限范围把纯红、纯蓝反算成 YUV 写进 NV12 纹理，走会话里同一条 `draw` 读回。
    /// `cargo test -p rc-render-win nv12_chroma -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn nv12_chroma_is_not_swapped_red_stays_red_and_blue_stays_blue() {
        use windows::Win32::Graphics::Direct3D11::{
            ID3D11Resource, D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ,
            D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
            D3D11_USAGE_STAGING,
        };

        let _gpu = lock_gpu();
        let shared = SharedDevice::get().expect("D3D11");
        let mut renderer = RendererWin::new(None).expect("离屏交换链");
        let (width, height) = (320u32, 180u32);
        let device = shared.device();

        // 离屏渲染目标 + 读回暂存（640×360，和交换链一个尺寸）
        let describe = |usage, bind: u32, cpu: u32| D3D11_TEXTURE2D_DESC {
            Width: 640,
            Height: 360,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: usage,
            BindFlags: bind,
            CPUAccessFlags: cpu,
            MiscFlags: 0,
        };
        let mut target = None;
        unsafe {
            device.CreateTexture2D(
                &describe(D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET.0 as u32, 0),
                None,
                Some(&mut target),
            )
        }
        .expect("建离屏目标");
        let target = target.expect("离屏目标");
        let mut rtv = None;
        unsafe { device.CreateRenderTargetView(&target, None, Some(&mut rtv)) }
            .expect("建渲染目标视图");
        let rtv = rtv.expect("渲染目标视图");
        let mut staging = None;
        unsafe {
            device.CreateTexture2D(
                &describe(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32),
                None,
                Some(&mut staging),
            )
        }
        .expect("建读回纹理");
        let staging = staging.expect("读回纹理");
        let target_resource: ID3D11Resource = target.clone().cast().expect("转资源");
        let staging_resource: ID3D11Resource = staging.cast().expect("转资源");

        // BT.709 有限范围的 RGB → YUV：纯红 (255,0,0)、纯蓝 (0,0,255)
        let to_yuv = |r: f64, g: f64, b: f64| -> (u8, u8, u8) {
            // 入参是 0..=255 的 8 位色值，先归一化到 0..=1 再进 BT.709 矩阵
            let (r, g, b) = (r / 255.0, g / 255.0, b / 255.0);
            let kr = 0.2126;
            let kb = 0.0722;
            let kg = 1.0 - kr - kb;
            let yl = kr * r + kg * g + kb * b;
            let cb = (b - yl) / (2.0 * (1.0 - kb));
            let cr = (r - yl) / (2.0 * (1.0 - kr));
            let to_byte = |v: f64, lo: f64, span: f64| -> u8 {
                (lo + v.clamp(0.0, 1.0) * span).round().clamp(0.0, 255.0) as u8
            };
            (
                to_byte(yl, 16.0, 219.0),
                to_byte(cb, 128.0, 224.0),
                to_byte(cr, 128.0, 224.0),
            )
        };

        // 呈现一帧（整幅同一个 YUV），画到离屏目标上读回正中一点
        let present_and_read_center =
            |renderer: &mut RendererWin, (y, u, v): (u8, u8, u8)| -> [u8; 3] {
                let texture = shared
                    .create_nv12_texture(width, height)
                    .expect("NV12 纹理");
                let luma_len = (width * height) as usize;
                let mut plane = vec![y; luma_len];
                // UV 平面：每像素一个 U、一个 V，交错排列
                plane.resize(luma_len * 3 / 2, 0);
                for pair in plane[luma_len..].as_chunks_mut::<2>().0 {
                    pair[0] = u;
                    pair[1] = v;
                }
                let resource: ID3D11Resource = texture.clone().cast().expect("转资源");
                unsafe {
                    shared.context().UpdateSubresource(
                        &resource,
                        0,
                        None,
                        plane.as_ptr().cast(),
                        width,
                        0,
                    )
                };
                let frame = DecodedFrame {
                    texture: FrameTexture::D3D11(Interface::as_raw(&texture)),
                    decode_done_ts: Timestamp(0),
                    width,
                    height,
                };
                renderer.present(frame).expect("呈现");
                let last = renderer.last_frame.as_ref().expect("有上一帧");
                renderer.draw(
                    &rtv,
                    &[
                        last.srvs[0].clone(),
                        last.srvs[1].clone(),
                        renderer.blank.clone(),
                    ],
                    false,
                    true,
                );
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                unsafe {
                    shared
                        .context()
                        .CopyResource(&staging_resource, &target_resource);
                    shared
                        .context()
                        .Map(&staging_resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .expect("映射");
                }
                let pitch = mapped.RowPitch as usize;
                let at = 180 * pitch + 320 * 4;
                // SAFETY: 映射期间可读，坐标在 640×360 内
                let pixel: [u8; 3] = unsafe {
                    std::slice::from_raw_parts((mapped.pData as *const u8).add(at), 3)
                        .try_into()
                        .unwrap()
                };
                unsafe { shared.context().Unmap(&staging_resource, 0) };
                pixel
            };

        // 读回的是 BGRA：纯红是 [0, 0, 255]，纯蓝是 [255, 0, 0]
        let red_src = to_yuv(255.0, 0.0, 0.0);
        let red = present_and_read_center(&mut renderer, red_src);
        eprintln!("纯红源 YUV={red_src:?} → 读回 BGRA {red:?}（期望 [0, 0, 255]）");
        assert!(
            red[2] > 200 && red[0] < 60 && red[1] < 60,
            "纯红帧读回该是红色（R 主导）：{red:?}"
        );

        let blue_src = to_yuv(0.0, 0.0, 255.0);
        let blue = present_and_read_center(&mut renderer, blue_src);
        eprintln!("纯蓝源 YUV={blue_src:?} → 读回 BGRA {blue:?}（期望 [255, 0, 0]）");
        assert!(
            blue[0] > 200 && blue[1] < 60 && blue[2] < 60,
            "纯蓝帧读回该是蓝色（B 主导）：{blue:?}"
        );

        // 绿色不单独断言：BT.709 有限范围装不下纯绿（Cb/Cr 量化后被削到中性），用它验通道
        // 接线只会测到灰阶。红、蓝两条已经把「R 取 V、B 取 U」钉死了。
    }

    /// 实机：一帧视频铺满整个渲染目标，四个角都是这一帧的像素，方向也没翻。
    ///
    /// 守着 e167750 起「只画了左上半边」的那个坑（见 `VS_SRC`）：没画到的地方读回来是清屏的
    /// 黑，所以拿**全白**的帧来对——四个角、四条边的中点和正中都得是白的；再拿左上四分之一
    /// 白的帧核对方向（上下颠倒的话白块会跑到左下，左右颠倒会跑到右上）。画到离屏渲染目标上
    /// 读回，走的是会话里同一条 `draw`。
    /// `cargo test -p rc-render-win fullscreen_frame_covers -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn fullscreen_frame_covers_every_corner_the_right_way_up() {
        use windows::Win32::Graphics::Direct3D11::{
            ID3D11Resource, D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ,
            D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
            D3D11_USAGE_STAGING,
        };
        type Point = (usize, usize);

        let _gpu = lock_gpu();
        let shared = SharedDevice::get().expect("D3D11");
        let mut renderer = RendererWin::new(None).expect("离屏交换链");
        let (width, height) = (320u32, 180u32);
        let device = shared.device();
        // 离屏渲染目标 + 读回暂存（640×360，和交换链一个尺寸；帧整整放大一倍）
        let describe = |usage, bind: u32, cpu: u32| D3D11_TEXTURE2D_DESC {
            Width: 640,
            Height: 360,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: usage,
            BindFlags: bind,
            CPUAccessFlags: cpu,
            MiscFlags: 0,
        };
        let render_desc = describe(D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET.0 as u32, 0);
        let staging_desc = describe(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32);
        let mut target = None;
        unsafe { device.CreateTexture2D(&render_desc, None, Some(&mut target)) }
            .expect("建离屏目标");
        let target = target.expect("离屏目标");
        let mut rtv = None;
        unsafe { device.CreateRenderTargetView(&target, None, Some(&mut rtv)) }
            .expect("建渲染目标视图");
        let rtv = rtv.expect("渲染目标视图");
        let mut staging = None;
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
            .expect("建读回纹理");
        let staging = staging.expect("读回纹理");
        let target_resource: ID3D11Resource = target.clone().cast().expect("转资源");
        let staging_resource: ID3D11Resource = staging.cast().expect("转资源");

        // 呈现一帧（Y 平面由 y_of 给出，UV = 128），按渲染器此刻的画法画到离屏目标上，读回各点
        let present_and_read = |renderer: &mut RendererWin,
                                y_of: &dyn Fn(u32, u32) -> u8,
                                points: &[Point]|
         -> Vec<[u8; 3]> {
            let texture = shared
                .create_nv12_texture(width, height)
                .expect("NV12 纹理");
            let mut plane = Vec::with_capacity((width * height * 3 / 2) as usize);
            for row in 0..height {
                for col in 0..width {
                    plane.push(y_of(col, row));
                }
            }
            plane.resize((width * height * 3 / 2) as usize, 128);
            let resource: ID3D11Resource = texture.clone().cast().expect("转资源");
            unsafe {
                shared.context().UpdateSubresource(
                    &resource,
                    0,
                    None,
                    plane.as_ptr().cast(),
                    width,
                    0,
                )
            };
            let frame = DecodedFrame {
                texture: FrameTexture::D3D11(Interface::as_raw(&texture)),
                decode_done_ts: Timestamp(0),
                width,
                height,
            };
            renderer.present(frame).expect("呈现");
            let last = renderer.last_frame.as_ref().expect("有上一帧");
            renderer.draw(
                &rtv,
                &[
                    last.srvs[0].clone(),
                    last.srvs[1].clone(),
                    renderer.blank.clone(),
                ],
                false,
                true,
            );
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                shared
                    .context()
                    .CopyResource(&staging_resource, &target_resource);
                shared
                    .context()
                    .Map(&staging_resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .expect("映射");
            }
            let pitch = mapped.RowPitch as usize;
            let read = |x: usize, y: usize| -> [u8; 3] {
                let at = y * pitch + x * 4;
                // SAFETY: 映射期间可读，坐标在 640×360 内
                unsafe {
                    std::slice::from_raw_parts((mapped.pData as *const u8).add(at), 3)
                        .try_into()
                        .unwrap()
                }
            };
            let pixels: Vec<[u8; 3]> = points.iter().map(|&(x, y)| read(x, y)).collect();
            unsafe { shared.context().Unmap(&staging_resource, 0) };
            pixels
        };

        // 全白的帧：四个角、四条边的中点、正中都得是白的
        const EVERYWHERE: [Point; 9] = [
            (10, 10),
            (320, 10),
            (630, 10),
            (10, 180),
            (320, 180),
            (630, 180),
            (10, 350),
            (320, 350),
            (630, 350),
        ];
        let white = present_and_read(&mut renderer, &|_, _| 235, &EVERYWHERE);
        eprintln!("全白帧，九个点依次 {white:?}");
        for (point, pixel) in EVERYWHERE.iter().zip(&white) {
            assert!(
                pixel.iter().all(|v| *v >= 250),
                "全白帧在 {point:?} 读到 {pixel:?}：这一处没画到，或颜色不对"
            );
        }

        // 左上四分之一白的帧：白块留在左上（没上下 / 左右颠倒），其余是黑的
        let quadrant = |col: u32, row: u32| {
            if col < width / 2 && row < height / 2 {
                235
            } else {
                16
            }
        };
        const SPOTS: [Point; 6] = [
            (10, 10),
            (200, 100),
            (630, 10),
            (10, 350),
            (630, 350),
            (500, 300),
        ];
        let pixels = present_and_read(&mut renderer, &quadrant, &SPOTS);
        eprintln!("左上四分之一白的帧，六个点依次 {pixels:?}");
        for (pixel, what) in pixels[..2].iter().zip(["左上角", "白块里的另一点"]) {
            assert!(pixel.iter().all(|v| *v >= 250), "{what}该是白的：{pixel:?}");
        }
        for (pixel, what) in
            pixels[2..]
                .iter()
                .zip(["右上角", "左下角", "右下角", "右下半边里的点"])
        {
            assert!(pixel.iter().all(|v| *v <= 5), "{what}该是黑的：{pixel:?}");
        }
    }

    /// 实机：缩小时白条两端比双线性更陡；1:1 与放大时像素不动。
    /// 只量读回亮度。
    #[test]
    #[ignore]
    fn downscale_sharpens_luma_edges_and_native_or_upscale_leaves_pixels_alone() {
        use windows::Win32::Graphics::Direct3D11::{
            ID3D11Resource, D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ,
            D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
            D3D11_USAGE_STAGING,
        };

        let _gpu = lock_gpu();
        let shared = SharedDevice::get().expect("D3D11");
        let mut renderer = RendererWin::new(None).expect("离屏交换链");
        let (width, height) = (320u32, 180u32);
        let device = shared.device();

        // 读回用：离屏目标 + 暂存，尺寸随每一次的输出尺寸变
        let describe = |usage, bind: u32, cpu: u32, (w, h): (u32, u32)| D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: usage,
            BindFlags: bind,
            CPUAccessFlags: cpu,
            MiscFlags: 0,
        };
        let rebuild =
            |size: (u32, u32)| -> (ID3D11Texture2D, ID3D11Texture2D, ID3D11RenderTargetView) {
                let mut target = None;
                let mut staging = None;
                unsafe {
                    device
                        .CreateTexture2D(
                            &describe(
                                D3D11_USAGE_DEFAULT,
                                D3D11_BIND_RENDER_TARGET.0 as u32,
                                0,
                                size,
                            ),
                            None,
                            Some(&mut target),
                        )
                        .expect("建离屏目标");
                    device
                        .CreateTexture2D(
                            &describe(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32, size),
                            None,
                            Some(&mut staging),
                        )
                        .expect("建暂存");
                }
                let target = target.expect("离屏目标");
                let staging = staging.expect("暂存");
                let mut rtv = None;
                unsafe { device.CreateRenderTargetView(&target, None, Some(&mut rtv)) }
                    .expect("建渲染目标视图");
                (target, staging, rtv.expect("渲染目标视图"))
            };

        // 上传一帧、按给定输出尺寸画一笔，读回一条水平线上的亮度
        let mut scanline = |y_of: &dyn Fn(u32) -> u8, size: (u32, u32), row: usize| -> Vec<u8> {
            let texture = shared
                .create_nv12_texture(width, height)
                .expect("NV12 纹理");
            let mut plane = Vec::with_capacity((width * height * 3 / 2) as usize);
            for _ in 0..height {
                for col in 0..width {
                    plane.push(y_of(col));
                }
            }
            plane.resize((width * height * 3 / 2) as usize, 128);
            let resource: ID3D11Resource = texture.clone().cast().expect("转资源");
            unsafe {
                shared.context().UpdateSubresource(
                    &resource,
                    0,
                    None,
                    plane.as_ptr().cast(),
                    width,
                    0,
                )
            };
            let frame = DecodedFrame {
                texture: FrameTexture::D3D11(Interface::as_raw(&texture)),
                decode_done_ts: Timestamp(0),
                width,
                height,
            };
            renderer.present(frame).expect("呈现");
            let (target, staging, rtv) = rebuild(size);
            // letterbox 视口按交换链尺寸算：离屏交换链是 640×360，这里要的是目标尺寸本身
            renderer.swap_size = size;
            let last = renderer.last_frame.as_ref().expect("有上一帧");
            renderer.draw(
                &rtv,
                &[
                    last.srvs[0].clone(),
                    last.srvs[1].clone(),
                    renderer.blank.clone(),
                ],
                false,
                true,
            );
            let target_resource: ID3D11Resource = target.cast().expect("转资源");
            let staging_resource: ID3D11Resource = staging.cast().expect("转资源");
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                shared
                    .context()
                    .CopyResource(&staging_resource, &target_resource);
                shared
                    .context()
                    .Map(&staging_resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .expect("映射");
            }
            let pitch = mapped.RowPitch as usize;
            let mut line = Vec::with_capacity(size.0 as usize);
            for x in 0..size.0 as usize {
                let at = row * pitch + x * 4;
                // SAFETY: 映射期间可读，坐标在输出尺寸内
                let px: [u8; 3] = unsafe {
                    std::slice::from_raw_parts((mapped.pData as *const u8).add(at), 3)
                        .try_into()
                        .unwrap()
                };
                line.push(px[1]);
            }
            unsafe { shared.context().Unmap(&staging_resource, 0) };
            line
        };

        let bars = |col: u32| if (col % 8) < 2 { 235 } else { 16 };

        // 1:1：白条 2 像素、黑条 6 像素，锐化开了会把边缘抬出纯色范围之外或吃掉纯色
        let native = scanline(&bars, (320, 180), 90);
        assert_eq!(
            native.iter().filter(|v| **v >= 250).count(),
            80,
            "1:1 白条不该被锐化"
        );
        assert_eq!(
            native.iter().filter(|v| **v <= 5).count(),
            240,
            "1:1 黑条不该被锐化"
        );

        // 放大一倍的过渡像素大约 191；锐化开了会把它抬过 210
        let up = scanline(&bars, (640, 360), 180);
        assert!(
            (170..=210).contains(&up[3]),
            "放大时不该锐化，过渡像素 {} 不在 170..=210",
            up[3]
        );
        assert!(up[6] <= 5, "放大时黑条中心该是纯黑：{}", up[6]);

        // 缩小到 0.67×（每个输出像素跨 1.5 个纹素）：双线性已经取得到全部条纹，足迹滤波只是
        // 把边缘抹平一点——这一档不该有净收益，量出来只是如实记录
        let down = scanline(&bars, (213, 120), 60);
        eprintln!("缩小 0.67× 边缘两格：{} / {}", down[5], down[1]);
        assert!(
            down[5] >= 180 && down[1] <= 80,
            "缩小 0.67× 的边缘应落在双线性与足迹滤波之间：{} / {}",
            down[5],
            down[1]
        );
    }

    /// 实机：缩小超过 2× 时，1 纹素宽的竖线在双线性下会漏采（某些相位整条消失），
    /// 足迹滤波必须把它采到。
    ///
    /// 画面是「每隔 16 列一条 1 纹素宽的白线」，缩到 1/2.5×（128×72）：每个输出像素本该覆盖
    /// 2.5×2.5 个纹素，双线性只取 2×2 —— 白线落在两个取样点之间时整条不出现。
    /// `cargo test -p rc-render-win footprint_catches_thin -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn footprint_catches_thin_lines_that_bilinear_drops() {
        use windows::Win32::Graphics::Direct3D11::{
            ID3D11Resource, D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ,
            D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
            D3D11_USAGE_STAGING,
        };

        let _gpu = lock_gpu();
        let shared = SharedDevice::get().expect("D3D11");
        let mut renderer = RendererWin::new(None).expect("离屏交换链");
        let (width, height) = (320u32, 180u32);
        let device = shared.device();

        let describe = |usage, bind: u32, cpu: u32, (w, h): (u32, u32)| D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: usage,
            BindFlags: bind,
            CPUAccessFlags: cpu,
            MiscFlags: 0,
        };
        let (out_w, out_h) = (128u32, 72u32);
        let mut target = None;
        let mut staging = None;
        unsafe {
            device
                .CreateTexture2D(
                    &describe(
                        D3D11_USAGE_DEFAULT,
                        D3D11_BIND_RENDER_TARGET.0 as u32,
                        0,
                        (out_w, out_h),
                    ),
                    None,
                    Some(&mut target),
                )
                .expect("建离屏目标");
            device
                .CreateTexture2D(
                    &describe(
                        D3D11_USAGE_STAGING,
                        0,
                        D3D11_CPU_ACCESS_READ.0 as u32,
                        (out_w, out_h),
                    ),
                    None,
                    Some(&mut staging),
                )
                .expect("建暂存");
        }
        let target = target.expect("离屏目标");
        let staging = staging.expect("暂存");
        let mut rtv = None;
        unsafe { device.CreateRenderTargetView(&target, None, Some(&mut rtv)) }
            .expect("建渲染目标视图");
        let rtv = rtv.expect("渲染目标视图");

        // 每隔 16 列一条 1 纹素宽的白线（Y = 235），其余 Y = 16
        let texture = shared
            .create_nv12_texture(width, height)
            .expect("NV12 纹理");
        let mut plane = Vec::with_capacity((width * height * 3 / 2) as usize);
        for _ in 0..height {
            for col in 0..width {
                plane.push(if col % 16 == 7 { 235u8 } else { 16u8 });
            }
        }
        plane.resize((width * height * 3 / 2) as usize, 128);
        let resource: ID3D11Resource = texture.clone().cast().expect("转资源");
        unsafe {
            shared
                .context()
                .UpdateSubresource(&resource, 0, None, plane.as_ptr().cast(), width, 0)
        };
        let frame = DecodedFrame {
            texture: FrameTexture::D3D11(Interface::as_raw(&texture)),
            decode_done_ts: Timestamp(0),
            width,
            height,
        };
        renderer.present(frame).expect("呈现");

        // 同一帧画两遍：一遍走足迹滤波，一遍把它压回单抽头（即改动之前的双线性）
        let scanline = |renderer: &mut RendererWin| -> Vec<u8> {
            renderer.swap_size = (out_w, out_h);
            let last = renderer.last_frame.as_ref().expect("有上一帧");
            renderer.draw(
                &rtv,
                &[
                    last.srvs[0].clone(),
                    last.srvs[1].clone(),
                    renderer.blank.clone(),
                ],
                false,
                true,
            );
            let target_resource: ID3D11Resource = target.clone().cast().expect("转资源");
            let staging_resource: ID3D11Resource = staging.clone().cast().expect("转资源");
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                shared
                    .context()
                    .CopyResource(&staging_resource, &target_resource);
                shared
                    .context()
                    .Map(&staging_resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .expect("映射");
            }
            let pitch = mapped.RowPitch as usize;
            let mut line = Vec::with_capacity(out_w as usize);
            for x in 0..out_w as usize {
                let at = 36 * pitch + x * 4;
                // SAFETY: 映射期间可读，坐标在 128×72 内
                let px: [u8; 3] = unsafe {
                    std::slice::from_raw_parts((mapped.pData as *const u8).add(at), 3)
                        .try_into()
                        .unwrap()
                };
                line.push(px[1]);
            }
            unsafe { shared.context().Unmap(&staging_resource, 0) };
            line
        };

        let footprint = scanline(&mut renderer);
        eprintln!("足迹滤波：{footprint:?}");
        eprintln!(
            "足迹滤波亮峰（>= 30）个数 {}，峰值 {}",
            footprint.iter().filter(|v| **v >= 30).count(),
            footprint.iter().copied().max().unwrap_or(0)
        );
        assert!(
            footprint.iter().filter(|v| **v >= 30).count() >= 20,
            "足迹滤波漏采：20 条 1 纹素白线只剩 {} 条可见",
            footprint.iter().filter(|v| **v >= 30).count()
        );

        // 压回单抽头：走的就是改动之前那条双线性路径
        let mut single = RendererWin::new(None).expect("离屏交换链");
        single
            .present(DecodedFrame {
                texture: FrameTexture::D3D11(Interface::as_raw(&texture)),
                decode_done_ts: Timestamp(0),
                width,
                height,
            })
            .expect("呈现");
        single.force_single_tap_for_test();
        let bilinear = scanline(&mut single);
        eprintln!("纯双线性：{bilinear:?}");
        eprintln!(
            "纯双线性亮峰（>= 30）个数 {}，峰值 {}",
            bilinear.iter().filter(|v| **v >= 30).count(),
            bilinear.iter().copied().max().unwrap_or(0)
        );
        assert!(
            bilinear.iter().filter(|v| **v >= 30).count() < 20,
            "单抽头也采全了 20 条：漏采假设不成立，这条测试没有意义"
        );
    }
}
