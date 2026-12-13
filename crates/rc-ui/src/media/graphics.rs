use std::ptr;
use std::sync::Arc;

use rc_client_core::platform::PreallocatedRenderSurface;
use rc_render_win::panel::{
    register_panel_surface, unregister_panel_surface, InverseScaleMatrix, PanelGeometry,
    PanelSurfaceState,
};
use windows::{
    core::{Interface as Interface37, Result},
    Win32::{
        Foundation::E_UNEXPECTED,
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
                D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_11_0,
            },
            Direct3D11::*,
            Dxgi::{Common::*, *},
        },
        System::WinRT::Xaml::ISwapChainPanelNative,
    },
    UI::Xaml::Controls::SwapChainPanel,
};

pub struct Surface {
    panel: ISwapChainPanelNative,
    chain: IDXGISwapChain1,
    context: ID3D11DeviceContext,
    target: ID3D11RenderTargetView,
}

impl Surface {
    pub fn new(panel: &SwapChainPanel, width: u32, height: u32) -> Result<Self> {
        let (device, context) = create_device(D3D_DRIVER_TYPE_HARDWARE)
            .or_else(|_| create_device(D3D_DRIVER_TYPE_WARP))?;
        let panel: ISwapChainPanelNative = panel.cast()?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width,
            Height: height,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
            ..Default::default()
        };
        unsafe {
            let dxgi: IDXGIDevice = device.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let chain = factory.CreateSwapChainForComposition(&device, &desc, None)?;
            let buffer: ID3D11Texture2D = chain.GetBuffer(0)?;
            let target = device.CreateRenderTargetView(&buffer, ptr::null())?;
            panel.SetSwapChain(&chain)?;
            Ok(Self {
                panel,
                chain,
                context,
                target,
            })
        }
    }

    pub fn present_idle(&self) -> Result<()> {
        let color = [0.095, 0.16, 0.20, 1.0];
        unsafe {
            self.context
                .ClearRenderTargetView(&self.target, color.as_ptr());
            self.chain.Present(1, 0)
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            let _ = self.panel.SetSwapChain(None);
        }
    }
}

fn create_device(driver: D3D_DRIVER_TYPE) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            None,
            driver,
            None,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            &[D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_0],
            D3D11_SDK_VERSION,
            &mut device,
            ptr::null_mut(),
            &mut context,
        )?;
    }
    Ok((device.ok_or(E_UNEXPECTED)?, context.ok_or(E_UNEXPECTED)?))
}

/// 跨 0.58 → 0.37 世界将同一条 composition 交换链绑定到 `SwapChainPanel`（仅限 UI 线程）。
///
/// SAFETY 前提：`chain` 必须是存活的 `IDXGISwapChain1` COM 对象，且仅在 STA UI 线程调用。
fn bind_chain_to_panel(
    panel: &SwapChainPanel,
    chain: &windows58::Win32::Graphics::Dxgi::IDXGISwapChain1,
) -> std::result::Result<(), String> {
    use std::mem::ManuallyDrop;
    use windows::Win32::Graphics::Dxgi::IDXGISwapChain as SwapChain37;
    use windows::Win32::System::WinRT::Xaml::ISwapChainPanelNative as PanelNative37;

    let native: PanelNative37 = panel.cast().map_err(|e| e.to_string())?;
    let raw = windows58::core::Interface::as_raw(chain) as usize;
    // SAFETY: 0.58 与 0.37 的 IDXGISwapChain COM ABI 同构；ManuallyDrop 零所有权借用不改变引用计数。
    unsafe {
        let borrowed = std::mem::transmute::<usize, ManuallyDrop<SwapChain37>>(raw);
        native.SetSwapChain(&*borrowed).map_err(|e| e.to_string())
    }
}

/// UI 线程显式解绑面板上的交换链（仅限销毁或停用仍归本会话持有的面板时在 UI 线程调用）。
pub fn unbind_panel_swapchain(panel: &SwapChainPanel) {
    use windows::Win32::System::WinRT::Xaml::ISwapChainPanelNative as PanelNative37;
    if let Ok(native) = panel.cast::<PanelNative37>() {
        unsafe {
            let _ = native.SetSwapChain(None);
        }
    }
}

/// 给 composition 交换链设置逆缩放矩阵（`IDXGISwapChain2::SetMatrixTransform`）。
fn apply_initial_matrix(
    chain: &windows58::Win32::Graphics::Dxgi::IDXGISwapChain1,
    matrix: InverseScaleMatrix,
) -> std::result::Result<(), String> {
    let sc2: windows58::Win32::Graphics::Dxgi::IDXGISwapChain2 =
        windows58::core::Interface::cast(chain).map_err(|e| e.to_string())?;
    let dxgi = matrix.to_dxgi();
    // SAFETY: `sc2` 是有效的 composition 交换链，`dxgi` 是栈上有限正缩放矩阵。
    unsafe { sc2.SetMatrixTransform(&dxgi) }.map_err(|e| e.to_string())
}

/// UI 线程持有的受管面板表面句柄：保活有所有权的交换链 COM 引用与共享表面状态。
///
/// 绝不在后台线程析构时操作 XAML；UI 重绑与解绑全部由本句柄在 UI 线程显式执行。
pub struct UiPanelSurfaceHandle {
    chain: windows58::Win32::Graphics::Dxgi::IDXGISwapChain1,
    state: Arc<PanelSurfaceState>,
}

impl UiPanelSurfaceHandle {
    /// 对应的共享表面状态。
    pub fn state(&self) -> &Arc<PanelSurfaceState> {
        &self.state
    }

    /// 交换链裸指针身份键值（供 `SurfaceTarget::Panel` 标识，不经此解引用）。
    pub fn chain_raw(&self) -> usize {
        self.state.chain_raw()
    }

    /// UI 线程在 `ResizeBuffers` 完成后对同一条交换链再次执行 `ISwapChainPanelNative::SetSwapChain`。
    pub fn rebind_to_panel(&self, panel: &SwapChainPanel) -> std::result::Result<(), String> {
        bind_chain_to_panel(panel, &self.chain)
    }
}

/// 会话渲染表面守卫：保活 0.58 世界交换链 COM 引用直至会话结束，并按代次注销弱引用表条目。
///
/// 绝不在 `Drop` 中接触任何 XAML 对象（守卫可能在会话后台线程析构）。
struct SessionSurfaceGuard {
    _chain: windows58::Win32::Graphics::Dxgi::IDXGISwapChain1,
    chain_raw: usize,
    surface_gen: u64,
    _state: Arc<PanelSurfaceState>,
}

impl Drop for SessionSurfaceGuard {
    fn drop(&mut self) {
        unregister_panel_surface(self.chain_raw, self.surface_gen);
    }
}

// DXGI 对象与 Arc<PanelSurfaceState> 均自由线程安全；守卫随会话值一次性移交会话线程。
unsafe impl Send for SessionSurfaceGuard {}
unsafe impl Sync for SessionSurfaceGuard {}

/// 会话渲染表面：**共享设备**上的 composition 交换链（零拷贝前提），创建后立即写入逆缩放矩阵、
/// 绑定 `SwapChainPanel` 并登记逐链 [`PanelSurfaceState`]，分别返回给会话线程的预分配表面与 UI 句柄。
///
/// - `initial_geometry` 为 `Some` 时按真实物理像素创建并立即应用逆缩放矩阵（含 100% 单位矩阵）；
/// - `initial_geometry` 为 `None`（面板尚未布局）时按 `1280×720` 占位创建，布局完成后由尺寸通路重采样。
pub fn session_render_surface(
    panel: &SwapChainPanel,
    initial_geometry: Option<PanelGeometry>,
) -> std::result::Result<(PreallocatedRenderSurface, UiPanelSurfaceHandle), String> {
    let (width, height) = initial_geometry
        .map(|g| g.physical_size)
        .unwrap_or((1280, 720));
    let (width, height) = (width.max(1), height.max(1));

    let shared = rc_d3d11::SharedDevice::get()?;
    let device = shared.device();
    let mut desc = windows58::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: windows58::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: windows58::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: windows58::Win32::Graphics::Dxgi::DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: windows58::Win32::Graphics::Dxgi::DXGI_SCALING_STRETCH,
        SwapEffect: windows58::Win32::Graphics::Dxgi::DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: windows58::Win32::Graphics::Dxgi::Common::DXGI_ALPHA_MODE_PREMULTIPLIED,
        ..Default::default()
    };
    let chain = unsafe {
        let dxgi: windows58::Win32::Graphics::Dxgi::IDXGIDevice =
            windows58::core::Interface::cast(&device).map_err(|e| e.to_string())?;
        let factory: windows58::Win32::Graphics::Dxgi::IDXGIFactory2 = dxgi
            .GetAdapter()
            .and_then(|a| a.GetParent())
            .map_err(|e| e.to_string())?;
        // 优先使用 FLIP_DISCARD 减少合成器缓冲保留，不兼容时回退 FLIP_SEQUENTIAL
        factory
            .CreateSwapChainForComposition(&device, &desc, None)
            .or_else(|_| {
                desc.SwapEffect =
                    windows58::Win32::Graphics::Dxgi::DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL;
                factory.CreateSwapChainForComposition(&device, &desc, None)
            })
            .map_err(|e| e.to_string())?
    };

    let applied_matrix = if let Some(geom) = initial_geometry {
        apply_initial_matrix(&chain, geom.matrix)?;
        Some(geom.matrix)
    } else {
        None
    };

    bind_chain_to_panel(panel, &chain)?;

    let raw = windows58::core::Interface::as_raw(&chain) as usize;
    let state = PanelSurfaceState::new(raw, (width, height), applied_matrix);
    register_panel_surface(&state);
    let surface_gen = state.surface_gen();

    let ui_handle = UiPanelSurfaceHandle {
        chain: chain.clone(),
        state: Arc::clone(&state),
    };
    let preallocated = PreallocatedRenderSurface::new(
        raw,
        SessionSurfaceGuard {
            _chain: chain,
            chain_raw: raw,
            surface_gen,
            _state: state,
        },
    );
    Ok((preallocated, ui_handle))
}
