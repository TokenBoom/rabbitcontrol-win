//! 能力探测：`probe_vpl(codec, luid)` 与实现描述（`mfxImplDescription`）解析。
//!
//! 描述解析（[`caps_from_impl_desc`]）与适配器/实现判定为平台无关纯逻辑，可在 macOS 上用合成数据测试；
//! 真正创建 loader/会话的部分仅 Windows。

#![allow(unsafe_code)]

use rc_encode::Codec;

use crate::abi_dec::*;
use crate::error::VplDecError;

/// 某编码在目标适配器上的 oneVPL 硬解能力（NV12 / 8bit / 4:2:0，D3D11 纹理输出）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VplCaps {
    /// 是否支持。
    pub supported: bool,
    /// 最大宽度（像素）；不支持时为 0。
    pub max_width: u32,
    /// 最大高度（像素）；不支持时为 0。
    pub max_height: u32,
    /// 实现声明的最大 codec level（`MaxcodecLevel`）。
    pub max_level: u16,
    /// 实现声明的 profile 列表（`MFX_PROFILE_*`）。
    pub profiles: Vec<u32>,
}

/// `Codec` → oneVPL FourCC。
pub const fn codec_to_mfx(codec: Codec) -> u32 {
    match codec {
        Codec::H264 => MFX_CODEC_AVC,
        Codec::Hevc => MFX_CODEC_HEVC,
        Codec::Av1 => MFX_CODEC_AV1,
    }
}

/// `mfxExtendedDeviceId::DeviceLUID`（Windows `LUID` 小端：`LowPart` + `HighPart`）打包为与
/// `rc_d3d11::AdapterInfo::luid` 同口径的 `(HighPart << 32) | LowPart`。
pub const fn luid_from_bytes(bytes: [u8; 8]) -> u64 {
    u64::from_le_bytes(bytes)
}

/// 设备描述是否属于目标 LUID：必须 `LUIDValid != 0` 且 LUID 逐字节一致（`luid == 0` 恒不匹配）。
pub fn device_matches_luid(dev: &mfxExtendedDeviceId, luid: u64) -> bool {
    luid != 0 && dev.LUIDValid != 0 && luid_from_bytes(dev.DeviceLUID) == luid
}

/// 实现描述是否为硬件 + D3D11 加速（拒绝软件实现、其它加速模式及主版本号 < 1 的未知描述）。
pub fn impl_is_hw_d3d11(desc: &mfxImplDescriptionHead) -> bool {
    struct_version_major(desc.Version) >= 1
        && desc.Impl == MFX_IMPL_TYPE_HARDWARE
        && desc.AccelerationMode == MFX_ACCEL_MODE_VIA_D3D11
}

/// 在同一 LUID 下的多个 HW D3D11 实现候选中择优：
/// 每项为 `(impl_index, covers_preferred_codec)`；优先取首个覆盖目标 codec 的实现，
/// 若均未覆盖则回退取首个匹配项。
pub fn select_impl_index(candidates: &[(u32, bool)]) -> Option<u32> {
    candidates
        .iter()
        .find(|(_, covers)| *covers)
        .or_else(|| candidates.first())
        .map(|(idx, _)| *idx)
}

/// 从实现描述的 `Dec` 部分提取 `codec_id` 的能力。
///
/// 先校验 `desc.Version.Major >= 1` 与 `desc.Dec.Version.Major >= 1`；
/// 只统计 `MemHandleType == MFX_RESOURCE_DX11_TEXTURE` 且（`NumColorFormats == 0` 或包含 NV12）的
/// `MemDesc` 条目，取其 `Width.Max` / `Height.Max` 最大值；没有符合条件的条目视为不支持。
///
/// # Safety
/// `desc` 必须指向 oneVPL 返回的有效 `mfxImplDescription`（或布局一致的合成数据），
/// 其 `Dec.Codecs` / `Profiles` / `MemDesc` / `ColorFormats` 指针在计数范围内均有效，且调用期间不被释放。
pub unsafe fn caps_from_impl_desc(desc: *const mfxImplDescriptionHead, codec_id: u32) -> VplCaps {
    let mut caps = VplCaps::default();
    if desc.is_null() {
        return caps;
    }
    // SAFETY: 调用方保证 `desc` 有效。
    let head = unsafe { &*desc };
    if struct_version_major(head.Version) < 1 {
        return caps;
    }
    let dec = &head.Dec;
    if struct_version_major(dec.Version) < 1 || dec.Codecs.is_null() {
        return caps;
    }
    for ci in 0..dec.NumCodecs as usize {
        // SAFETY: `Codecs` 指向 `NumCodecs` 个连续条目（头文件契约）。
        let codec = unsafe { &*dec.Codecs.add(ci) };
        if codec.CodecID != codec_id || codec.Profiles.is_null() {
            continue;
        }
        caps.max_level = caps.max_level.max(codec.MaxcodecLevel);
        for pi in 0..codec.NumProfiles as usize {
            // SAFETY: `Profiles` 指向 `NumProfiles` 个连续条目。
            let prof = unsafe { &*codec.Profiles.add(pi) };
            if prof.MemDesc.is_null() {
                continue;
            }
            let mut profile_ok = false;
            for mi in 0..prof.NumMemTypes as usize {
                // SAFETY: `MemDesc` 指向 `NumMemTypes` 个连续条目。
                let mem = unsafe { &*prof.MemDesc.add(mi) };
                if mem.MemHandleType != MFX_RESOURCE_DX11_TEXTURE {
                    continue;
                }
                let nv12 = mem.NumColorFormats == 0
                    || (!mem.ColorFormats.is_null()
                        && (0..mem.NumColorFormats as usize)
                            // SAFETY: `ColorFormats` 指向 `NumColorFormats` 个 `u32`。
                            .any(|k| unsafe { *mem.ColorFormats.add(k) } == MFX_FOURCC_NV12));
                if !nv12 {
                    continue;
                }
                profile_ok = true;
                caps.max_width = caps.max_width.max(mem.Width.Max);
                caps.max_height = caps.max_height.max(mem.Height.Max);
            }
            if profile_ok && !caps.profiles.contains(&prof.Profile) {
                caps.profiles.push(prof.Profile);
            }
        }
    }
    caps.supported = caps.max_width > 0 && caps.max_height > 0;
    if !caps.supported {
        caps = VplCaps::default();
    }
    caps
}

/// 探测 `luid` 所指适配器上 oneVPL 对 `codec` 的硬件解码能力。
///
/// - `luid` 与 `rc_d3d11::AdapterInfo::luid` 同口径（`(HighPart << 32) | LowPart`）；
/// - 非 Windows 恒返回 [`VplDecError::Unsupported`]；
/// - 适配器不存在 / LUID 不一致 / 无硬件 D3D11 实现 → `Err(Unsupported)`，**不会**回落到软件实现；
/// - 适配器存在但不支持该编码 → `Ok(VplCaps { supported: false, .. })`。
pub fn probe_vpl(codec: Codec, luid: u64) -> Result<VplCaps, VplDecError> {
    #[cfg(target_os = "windows")]
    {
        probe_windows(codec, luid)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (codec, luid);
        Err(VplDecError::Unsupported(
            "非 Windows 平台无 oneVPL 解码".into(),
        ))
    }
}

#[cfg(target_os = "windows")]
fn probe_windows(codec: Codec, luid: u64) -> Result<VplCaps, VplDecError> {
    use crate::error::check;
    use crate::loader::{lib, open_d3d11_session_for_codec, ImplDescGuard};

    let codec_id = codec_to_mfx(codec);
    // 会话（含 loader）在本函数内创建并由 RAII 守卫在所有路径（含 `?` 提前返回）释放。
    // 按目标 codec 择优，与解码器构造路径选中的实现完全一致。
    let sess = open_d3d11_session_for_codec(luid, codec)?;
    let l = lib()?;

    let desc = ImplDescGuard::acquire(&sess, MFX_IMPLCAPS_IMPLDESCSTRUCTURE)?;
    // SAFETY: `desc` 持有的是 oneVPL 为该实现返回的 `mfxImplDescription`，在守卫存活期间有效。
    let mut caps = unsafe { caps_from_impl_desc(desc.as_ptr().cast(), codec_id) };
    drop(desc);
    if !caps.supported {
        return Ok(caps);
    }

    // 用真实 `MFXVideoDECODE_Query` 二次确认：描述声明支持但 Query 拒绝，视为不支持。
    // 注意：oneVPL 运行时在 `MFXVideoDECODE_Query(session, in, out)` 内部按 `out->mfx.CodecId`
    // 分发编解码器（`libmfxsw_decode.cpp: switch (out->mfx.CodecId)`），若 `out` 保持零初始化
    // 会恒返回 `MFX_ERR_UNSUPPORTED`，因此 `output` 必须以 `input` 初始化。
    let mut input = mfxVideoParamDec::probe_params(codec_id, 1920, 1088);
    input.mfx.FrameInfo.CropH = 1080;
    let mut output = input;
    // SAFETY: `sess.session()` 为有效会话；`input` / `output` 为局部有效的解码视图参数。
    let st = unsafe { (l.decode_query)(sess.session(), &mut input, &mut output) };
    match check("MFXVideoDECODE_Query", st) {
        Ok(s) if s == MFX_WRN_PARTIAL_ACCELERATION => {
            tracing::debug!(
                ?codec,
                "oneVPL 解码 Query 返回 PARTIAL_ACCELERATION，按不支持处理"
            );
            caps = VplCaps::default();
        }
        Ok(_) => {}
        Err(e) => {
            tracing::debug!(?codec, "oneVPL 解码 Query 拒绝：{e}");
            caps = VplCaps::default();
        }
    }
    Ok(caps)
}
