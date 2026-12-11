//! 能力探测：`probe_nvdec(codec, luid)`。

use rc_encode::Codec;

use crate::codec::NvdecCaps;
use crate::error::NvdecError;

/// 探测 `luid` 所指适配器上 NVDEC 对 `codec`（NV12 / 8bit / 4:2:0）的支持情况。
///
/// - `luid` 与 `rc_d3d11::AdapterInfo::luid` 同口径（`(HighPart << 32) | LowPart`）；
/// - 先按 LUID 找到 DXGI 适配器，经 `cuD3D11GetDevice` 取对应 CUDA 设备；适配器无 CUDA 设备、
///   或（驱动提供 `cuDeviceGetLuid` 时）LUID 与传入值不一致 → [`NvdecError::Unsupported`]；
/// - 临时 CUDA 上下文创建/销毁成对（含全部错误路径，RAII）；所有 cuvid 调用前后 push/pop；
/// - codec 不被支持时返回 `Ok`（`supported == false`），仅驱动/适配器层面的失败返回 `Err`。
pub fn probe_nvdec(codec: Codec, luid: u64) -> Result<NvdecCaps, NvdecError> {
    #[cfg(target_os = "windows")]
    {
        win::probe(codec, luid)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (codec, luid);
        Err(NvdecError::Unsupported("NVDEC 仅支持 Windows".into()))
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod win {
    use windows::core::Interface;
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1};

    use super::{Codec, NvdecCaps, NvdecError};
    use crate::abi::{
        CUcontext, CUdevice, CudaFns, CUDA_ERROR_INVALID_VALUE, CUDA_ERROR_NOT_SUPPORTED,
        CUDA_SUCCESS,
    };
    use crate::codec::{caps_from_raw, caps_query, luid_from_bytes};
    use crate::error::{check, classify_device_error};
    use crate::loader;

    /// 临时 CUDA 上下文：Drop 时销毁（含错误路径）。
    struct TempCtx<'a> {
        fns: &'a CudaFns,
        ctx: CUcontext,
    }

    impl Drop for TempCtx<'_> {
        fn drop(&mut self) {
            // SAFETY: `ctx` 由本守卫的 `cuCtxCreate_v2` 创建且仅在此销毁一次；
            // 此时本守卫声明在 `Pushed` 之前，`Pushed` 已先 pop。
            let code = unsafe { (self.fns.cu_ctx_destroy)(self.ctx) };
            if code != CUDA_SUCCESS {
                tracing::warn!("NVDEC probe：cuCtxDestroy_v2 返回 {code}");
            }
        }
    }

    /// `cuCtxPushCurrent` 守卫：Drop 时 `cuCtxPopCurrent`。
    struct Pushed<'a> {
        fns: &'a CudaFns,
    }

    impl<'a> Pushed<'a> {
        fn new(fns: &'a CudaFns, ctx: CUcontext) -> Result<Self, NvdecError> {
            // SAFETY: `ctx` 是有效的、未销毁的上下文（由调用方的 `TempCtx` 持有）。
            check("cuCtxPushCurrent_v2", unsafe {
                (fns.cu_ctx_push_current)(ctx)
            })?;
            Ok(Self { fns })
        }
    }

    impl Drop for Pushed<'_> {
        fn drop(&mut self) {
            let mut popped: CUcontext = std::ptr::null_mut();
            // SAFETY: 与 `new` 中成功的 push 配对；`popped` 为有效输出槽。
            let code = unsafe { (self.fns.cu_ctx_pop_current)(&mut popped) };
            if code != CUDA_SUCCESS {
                tracing::warn!("NVDEC probe：cuCtxPopCurrent_v2 返回 {code}");
            }
        }
    }

    fn find_adapter(luid: u64) -> Result<IDXGIAdapter, NvdecError> {
        // SAFETY: 无参数的 DXGI 工厂创建。
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }
            .map_err(|e| NvdecError::Other(format!("CreateDXGIFactory1 失败：{e}")))?;
        let mut idx = 0u32;
        // SAFETY: `EnumAdapters1` 越界时返回 `DXGI_ERROR_NOT_FOUND` 终止循环。
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
            idx += 1;
            // SAFETY: 对有效适配器读取描述。
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            let this = ((desc.AdapterLuid.HighPart as u32 as u64) << 32)
                | (desc.AdapterLuid.LowPart as u64);
            if this == luid {
                return adapter
                    .cast::<IDXGIAdapter>()
                    .map_err(|e| NvdecError::Other(format!("适配器转 IDXGIAdapter 失败：{e}")));
            }
        }
        Err(NvdecError::Unsupported(format!(
            "未找到 LUID 为 0x{luid:016x} 的 DXGI 适配器"
        )))
    }

    pub(super) fn probe(codec: Codec, luid: u64) -> Result<NvdecCaps, NvdecError> {
        if luid == 0 {
            return Err(NvdecError::Unsupported("适配器 LUID 为 0".into()));
        }
        let lib = loader::ready()?;
        let (cuda, cuvid) = (&lib.cuda, &lib.cuvid);
        let adapter = find_adapter(luid)?;

        let mut dev: CUdevice = -1;
        // SAFETY: `adapter` 是存活的 `IDXGIAdapter`，其裸指针在调用期间有效；`dev` 为有效输出槽。
        let code = unsafe { (cuda.cu_d3d11_get_device)(&mut dev, adapter.as_raw()) };
        if code != CUDA_SUCCESS {
            return Err(classify_device_error("cuD3D11GetDevice", code));
        }

        // 驱动提供 cuDeviceGetLuid 时二次校验 CUDA 设备对应的 LUID 与传入值一致。
        // 该调用在部分环境（如非 WDDM 的 TCC/计算模式设备）返回 NOT_SUPPORTED / INVALID_VALUE：
        // 此时无法二次校验，依赖上面 `cuD3D11GetDevice` 已按适配器取设备，跳过而非报错。
        if let Some(get_luid) = cuda.cu_device_get_luid {
            let mut bytes = [0u8; 8];
            let mut node_mask = 0u32;
            // SAFETY: `bytes` 至少 8 字节（LUID 大小），`node_mask` 为有效输出槽。
            let code = unsafe { get_luid(bytes.as_mut_ptr(), &mut node_mask, dev) };
            match code {
                CUDA_SUCCESS => {
                    let cuda_luid = luid_from_bytes(bytes);
                    if cuda_luid != luid {
                        return Err(NvdecError::Unsupported(format!(
                            "CUDA 设备 LUID 0x{cuda_luid:016x} 与渲染适配器 LUID 0x{luid:016x} 不一致"
                        )));
                    }
                }
                CUDA_ERROR_NOT_SUPPORTED | CUDA_ERROR_INVALID_VALUE => {
                    tracing::debug!(
                        "NVDEC probe：cuDeviceGetLuid 返回 {}，跳过 LUID 二次校验",
                        crate::error::cuda_result_name(code)
                    );
                }
                other => return Err(check("cuDeviceGetLuid", other).unwrap_err()),
            }
        }

        let mut ctx: CUcontext = std::ptr::null_mut();
        // SAFETY: `ctx` 为有效输出槽；`dev` 来自 `cuD3D11GetDevice`。成功后该上下文被压入当前线程栈。
        check("cuCtxCreate_v2", unsafe {
            (cuda.cu_ctx_create)(&mut ctx, 0, dev)
        })?;
        // 声明顺序决定 Drop 顺序：先 `Pushed`（pop）后 `TempCtx`（destroy）。
        let temp = TempCtx { fns: cuda, ctx };
        // `cuCtxCreate_v2` 已把新上下文设为当前；先弹出，保持线程上下文栈中性，之后统一 push/pop。
        let mut popped: CUcontext = std::ptr::null_mut();
        // SAFETY: 弹出刚由 create 压入的上下文；`popped` 为有效输出槽。
        check("cuCtxPopCurrent_v2", unsafe {
            (cuda.cu_ctx_pop_current)(&mut popped)
        })?;

        let mut raw = caps_query(codec);
        {
            let _pushed = Pushed::new(cuda, temp.ctx)?;
            // SAFETY: 上下文已 push 为当前；`raw` 已按头文件要求填好 eCodecType/eChromaFormat/nBitDepthMinus8。
            check("cuvidGetDecoderCaps", unsafe {
                (cuvid.get_decoder_caps)(&mut raw)
            })?;
        }
        Ok(caps_from_raw(codec, &raw))
    }
}
