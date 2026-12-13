//! AMD AMF 硬件解码能力探测：`probe_amf_decode` 与跨平台纯逻辑解析 [`eval_amf_caps`]。
//!
//! - 非 AMD 适配器（`vendor_id != 0x1002`）在加载 `amfrt64.dll` 前即早退返回 `Unsupported`，零 DLL 开销；
//! - Windows 侧复用 `SharedDevice` 的 `ID3D11Device`（`AMFContext::InitDX11` 自动绑定到同一 LUID 适配器），
//!   全程由 RAII 守卫管理句柄，所有 `?` / 错误路径零泄漏；
//! - 能力评估逻辑（[`eval_amf_caps`]）与平台无关，可在 macOS/Linux 上用合成快照全覆盖测试。

use rc_encode::Codec;

use crate::abi_dec::*;
use crate::error::AmfDecError;

/// AMD PCI Vendor ID（跨平台常量；Windows 侧编译期断言与 `rc_d3d11::VENDOR_AMD` 一致）。
pub const VENDOR_AMD_ID: u32 = 0x1002;

#[cfg(target_os = "windows")]
const _: () = assert!(VENDOR_AMD_ID == rc_d3d11::VENDOR_AMD);

/// 某编码在目标 AMD 适配器上的 AMF 硬件解码能力（NV12 / 8bit / 4:2:0，D3D11 纹理输出）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmfDecodeCaps {
    /// 是否支持硬件加速解码（NV12 + `AMF_MEMORY_DX11`）。
    pub supported: bool,
    /// 支持的加速类型（`AMF_ACCEL_HARDWARE` 或 `AMF_ACCEL_GPU`；不支持时为 `AMF_ACCEL_NOT_SUPPORTED`）。
    pub accel_type: AMF_ACCELERATION_TYPE,
    /// 最小宽度（像素）；不支持时为 0。
    pub min_width: u32,
    /// 最大宽度（像素）；不支持时为 0。
    pub max_width: u32,
    /// 最小高度（像素）；不支持时为 0。
    pub min_height: u32,
    /// 最大高度（像素）；不支持时为 0。
    pub max_height: u32,
    /// 垂直对齐（行，`AMFIOCaps::GetVertAlign`）；不支持时为 0。
    pub vert_align: u32,
    /// 硬件解码实例数（`NumOfHwDecoderInstances`，未暴露时为 0）。
    pub num_hw_instances: u32,
}

impl Default for AmfDecodeCaps {
    fn default() -> Self {
        Self {
            supported: false,
            accel_type: AMF_ACCEL_NOT_SUPPORTED,
            min_width: 0,
            max_width: 0,
            min_height: 0,
            max_height: 0,
            vert_align: 0,
            num_hw_instances: 0,
        }
    }
}

/// 从 `AMFCaps` + `AMFIOCaps` 采集的原始能力快照（跨平台纯数据，供 [`eval_amf_caps`] 判定）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawAmfOutputCaps {
    /// `AMFCaps::GetAccelerationType()` 返回值。
    pub accel_type: AMF_ACCELERATION_TYPE,
    /// `AMFIOCaps::GetWidthRange(&min, &max)` 返回值。
    pub width_range: (i32, i32),
    /// `AMFIOCaps::GetHeightRange(&min, &max)` 返回值。
    pub height_range: (i32, i32),
    /// `AMFIOCaps::GetVertAlign()` 返回值。
    pub vert_align: i32,
    /// `AMFIOCaps::GetFormatAt(i)` 枚举出的所有支持输出像素格式。
    pub formats: Vec<AMF_SURFACE_FORMAT>,
    /// `AMFIOCaps::GetMemoryTypeAt(i)` 枚举出的所有支持输出内存类型。
    pub memory_types: Vec<AMF_MEMORY_TYPE>,
    /// 可选 `AMF_VIDEO_DECODER_CAP_NUM_OF_HW_INSTANCES` 属性值。
    pub num_hw_instances: Option<i64>,
}

/// PCI Vendor ID 是否为 AMD（`0x1002`）。
pub const fn is_amd_vendor(vendor_id: u32) -> bool {
    vendor_id == VENDOR_AMD_ID
}

/// `AMF_ACCELERATION_TYPE` 是否属于硬件/GPU 加速（明确拒绝 `SOFTWARE` / `NOT_SUPPORTED` / 未知值）。
pub const fn is_hw_accel(accel_type: AMF_ACCELERATION_TYPE) -> bool {
    matches!(accel_type, AMF_ACCEL_HARDWARE | AMF_ACCEL_GPU)
}

/// `CreateComponent` / `GetCaps` 返回码是否表示该 GPU/运行时不支持该编码组件（软拒绝而非设备致命错误）。
pub const fn is_codec_unsupported_code(code: AMF_RESULT) -> bool {
    matches!(
        code,
        AMF_DECODER_NOT_PRESENT | AMF_CODEC_NOT_SUPPORTED | AMF_NOT_SUPPORTED | AMF_NOT_IMPLEMENTED
    )
}

/// 纯逻辑判定 AMF 解码器输出能力是否满足 D3D11 + NV12 硬件解码要求。
///
/// 判定条件（须全部满足，否则返回 `AmfDecodeCaps::default()`）：
/// 1. `is_hw_accel(raw.accel_type)`（仅接受 `AMF_ACCEL_HARDWARE` 或 `AMF_ACCEL_GPU`）；
/// 2. `raw.formats` 包含 `AMF_SURFACE_NV12`；
/// 3. `raw.memory_types` 包含 `AMF_MEMORY_DX11`；
/// 4. `width_range.1 > 0`、`height_range.1 > 0` 且 `max >= min`（负的 `min` 按 0 钳位）。
pub fn eval_amf_caps(raw: &RawAmfOutputCaps) -> AmfDecodeCaps {
    let (min_w, max_w) = raw.width_range;
    let (min_h, max_h) = raw.height_range;
    let valid_dims = max_w > 0 && max_h > 0 && max_w >= min_w && max_h >= min_h;
    if !is_hw_accel(raw.accel_type)
        || !raw.formats.contains(&AMF_SURFACE_NV12)
        || !raw.memory_types.contains(&AMF_MEMORY_DX11)
        || !valid_dims
    {
        return AmfDecodeCaps::default();
    }

    AmfDecodeCaps {
        supported: true,
        accel_type: raw.accel_type,
        min_width: min_w.max(0) as u32,
        max_width: max_w as u32,
        min_height: min_h.max(0) as u32,
        max_height: max_h as u32,
        vert_align: raw.vert_align.max(0) as u32,
        num_hw_instances: raw
            .num_hw_instances
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0),
    }
}

/// 探测 `shared` 所在 AMD 适配器上 AMF 对 `codec` 的硬件解码能力（NV12 + D3D11）。
///
/// - 非 AMD 适配器（`vendor_id != 0x1002`）直接返回 [`AmfDecError::Unsupported`]，不加载 DLL；
/// - 通过 `AMFContext::InitDX11(shared.device().as_raw(), AMF_DX11_0)` 直接绑定共享 D3D11 设备，
///   自动保证与渲染适配器处于同一 LUID；
/// - 适配器为 AMD 且运行时正常，但该 GPU 不支持指定 `codec`（或仅为软解）→ `Ok(AmfDecodeCaps { supported: false, .. })`。
#[cfg(target_os = "windows")]
pub fn probe_amf_decode(
    codec: Codec,
    shared: &rc_d3d11::SharedDevice,
) -> Result<AmfDecodeCaps, AmfDecError> {
    win::probe(codec, shared)
}

/// 非 Windows 目标占位实现：恒返回 [`AmfDecError::Unsupported`]。
#[cfg(not(target_os = "windows"))]
pub fn probe_amf_decode(codec: Codec) -> Result<AmfDecodeCaps, AmfDecError> {
    let _ = codec;
    Err(AmfDecError::Unsupported(
        "非 Windows 平台无 AMD AMF 解码".into(),
    ))
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod win {
    use windows::core::Interface;

    use super::{
        eval_amf_caps, is_amd_vendor, is_codec_unsupported_code, is_hw_accel, AmfDecodeCaps,
        RawAmfOutputCaps,
    };
    use crate::abi_dec::*;
    use crate::error::{check, AmfDecError};
    use crate::loader::{self, AmfPtr};
    use rc_encode::Codec;

    /// 枚举格式/内存类型数量上限（防御异常运行时返回极大计数）。
    const MAX_ENUM_ITEMS: i32 = 256;

    fn is_codec_unsupported(err: &AmfDecError) -> bool {
        matches!(
            err,
            AmfDecError::Amf { code, .. } if is_codec_unsupported_code(*code)
        )
    }

    pub(super) fn probe(
        codec: Codec,
        shared: &rc_d3d11::SharedDevice,
    ) -> Result<AmfDecodeCaps, AmfDecError> {
        let adapter = shared.adapter_info();
        if !is_amd_vendor(adapter.vendor_id) {
            return Err(AmfDecError::Unsupported(format!(
                "SharedDevice 适配器 '{}' (vendor=0x{:04x}) 非 AMD (0x1002)",
                adapter.description, adapter.vendor_id
            )));
        }

        let lib = loader::lib()?;
        // 逆序 Drop：out_caps → caps → comp(Terminate+Release) → ctx(Terminate+Release)。
        let ctx = lib.create_context()?;
        // SAFETY: `shared.device()` 为存活共享 `ID3D11Device`，`as_raw()` 在调用期间有效。
        unsafe { ctx.init_dx11(shared.device().as_raw()) }?;

        let comp = match lib.create_decoder_component(&ctx, codec) {
            Ok(c) => c,
            Err(e) if is_codec_unsupported(&e) => {
                tracing::debug!(?codec, "AMD GPU 不支持该编码的 AMF 硬件解码组件");
                return Ok(AmfDecodeCaps::default());
            }
            Err(e) => return Err(e),
        };
        let caps = match comp.get_caps() {
            Ok(c) => c,
            Err(e) if is_codec_unsupported(&e) => {
                tracing::debug!(?codec, "AMFComponent::GetCaps 报告不支持该解码器");
                return Ok(AmfDecodeCaps::default());
            }
            Err(e) => return Err(e),
        };

        // SAFETY: `caps.as_raw()` 为有效 `AMFCaps*`，槽 13 为 `GetAccelerationType`。
        let accel_type = unsafe {
            let f: FnCapsGetAccelerationType =
                vtbl_fn(caps.as_raw(), VTBL_CAPS_GET_ACCELERATION_TYPE);
            f(caps.as_raw())
        };
        if !is_hw_accel(accel_type) {
            tracing::debug!(?codec, accel_type, "AMF 解码加速类型非 HARDWARE/GPU");
            return Ok(AmfDecodeCaps::default());
        }

        let mut out_caps_raw: *mut AMFObject = std::ptr::null_mut();
        // SAFETY: `caps.as_raw()` 为有效 `AMFCaps*`，槽 15 为 `GetOutputCaps`。
        let st_out = unsafe {
            let f: FnCapsGetIoCaps = vtbl_fn(caps.as_raw(), VTBL_CAPS_GET_OUTPUT_CAPS);
            f(caps.as_raw(), &mut out_caps_raw)
        };
        check("AMFCaps::GetOutputCaps", st_out)?;
        // SAFETY: `GetOutputCaps` 返回 `AMF_OK` 时交付一个新增引用的 `AMFIOCaps*`。
        let out_caps = unsafe { AmfPtr::from_raw(out_caps_raw) }.ok_or(AmfDecError::Amf {
            call: "AMFCaps::GetOutputCaps",
            code: AMF_INVALID_POINTER,
        })?;

        Ok(eval_amf_caps(&read_output_caps(
            &caps, &out_caps, accel_type,
        )))
    }

    fn read_output_caps(
        caps: &AmfPtr,
        out_caps: &AmfPtr,
        accel_type: AMF_ACCELERATION_TYPE,
    ) -> RawAmfOutputCaps {
        let io = out_caps.as_raw();
        let (mut min_w, mut max_w, mut min_h, mut max_h) = (0i32, 0i32, 0i32, 0i32);

        // SAFETY: `io` 为有效 `AMFIOCaps*`，各槽位与 `components/ComponentCaps.h:84-108` 一致。
        let (vert_align, formats, memory_types) = unsafe {
            let get_w: FnIoCapsGetRange = vtbl_fn(io, VTBL_IOCAPS_GET_WIDTH_RANGE);
            let get_h: FnIoCapsGetRange = vtbl_fn(io, VTBL_IOCAPS_GET_HEIGHT_RANGE);
            get_w(io, &mut min_w, &mut max_w);
            get_h(io, &mut min_h, &mut max_h);
            let va = vtbl_fn::<FnIoCapsGetI32>(io, VTBL_IOCAPS_GET_VERT_ALIGN)(io);

            let nf = vtbl_fn::<FnIoCapsGetI32>(io, VTBL_IOCAPS_GET_NUM_OF_FORMATS)(io)
                .clamp(0, MAX_ENUM_ITEMS);
            let get_fmt: FnIoCapsGetFormatAt = vtbl_fn(io, VTBL_IOCAPS_GET_FORMAT_AT);
            let mut fmts = Vec::with_capacity(nf as usize);
            for i in 0..nf {
                let (mut fmt, mut native) = (AMF_SURFACE_UNKNOWN, 0u8);
                if get_fmt(io, i, &mut fmt, &mut native) == AMF_OK {
                    fmts.push(fmt);
                }
            }

            let nm = vtbl_fn::<FnIoCapsGetI32>(io, VTBL_IOCAPS_GET_NUM_OF_MEMORY_TYPES)(io)
                .clamp(0, MAX_ENUM_ITEMS);
            let get_mem: FnIoCapsGetMemoryTypeAt = vtbl_fn(io, VTBL_IOCAPS_GET_MEMORY_TYPE_AT);
            let mut mems = Vec::with_capacity(nm as usize);
            for i in 0..nm {
                let (mut mem, mut native) = (AMF_MEMORY_UNKNOWN, 0u8);
                if get_mem(io, i, &mut mem, &mut native) == AMF_OK {
                    mems.push(mem);
                }
            }
            (va, fmts, mems)
        };

        // 可选读取硬件解码实例数（`AMFCaps` 继承 `AMFPropertyStorage`，槽 4 为 `GetProperty`）。
        // SAFETY: `caps.as_raw()` 为有效 `AMFCaps*`；属性名静态 NUL 结尾；`var` 为有效输出槽。
        let num_hw_instances = unsafe {
            let get_prop: FnGetProperty = vtbl_fn(caps.as_raw(), VTBL_PROP_GET_PROPERTY);
            let mut var = AMFVariantStruct::default();
            (get_prop(
                caps.as_raw(),
                AMF_VIDEO_DECODER_CAP_NUM_OF_HW_INSTANCES_W.as_ptr(),
                &mut var,
            ) == AMF_OK)
                .then(|| var.as_i64())
                .flatten()
        };

        RawAmfOutputCaps {
            accel_type,
            width_range: (min_w, max_w),
            height_range: (min_h, max_h),
            vert_align,
            formats,
            memory_types,
            num_hw_instances,
        }
    }
}
