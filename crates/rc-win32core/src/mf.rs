//! Media Foundation 轻量设施：MF 运行时守卫、视频 MFT 枚举、已激活 MFT 的生命周期。
//!
//! 仅覆盖探测 / 建立所需的最小面（`MFStartup` / `MFTEnumEx` / `IMFActivate`）；
//! 编码器 / 解码器会话内部的驱动由 `rc-encode-mf` / `rc-decode-mf` 自持。
//!
//! # 硬件会话的生命周期（实测，GTX 970 + NVIDIA 编码 MFT）
//!
//! `IMFTransform` 释放了，不等于显卡上的编码会话关了：`nvidia-smi` 盯着看，每建一次
//! 编码器再释放，会话数 +1 且不降，涨到 8 个之后再建就报 `MF_E_UNSUPPORTED_D3D_TYPE`。
//! 要调 `IMFActivate::ShutdownObject` 才真正收回。所以激活过的 MFT 一律用
//! [`ActivatedMft`] 持有，丢弃时自动关。
//!
//! 安全性：`unsafe` 仅限 windows-rs 投影调用点；`MFTEnumEx` 返回的数组元素逐个按值移出
//! （所有权转移，不留下未释放的引用），数组内存与 `GetAllocatedString` 分配的字符串缓冲
//! 都以 `CoTaskMemFree` 释放。

#![allow(unsafe_code)]

use windows::core::{GUID, PWSTR};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFTransform, MFCreateAttributes, MFShutdown, MFStartup, MFTEnum2,
    MFTEnumEx, MFT_ENUM_HARDWARE_URL_Attribute, MFT_FRIENDLY_NAME_Attribute, MFSTARTUP_LITE,
    MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MF_VERSION,
};
use windows::Win32::System::Com::CoTaskMemFree;

/// 全量枚举标志（同步 + 异步 + 硬件 MFT，按 T-rating 优先排序，硬件在前）。
///
/// `MFT_ENUM_FLAG` 的 `BitOr` 非 const，故以函数提供。
pub fn enum_all_sorted() -> MFT_ENUM_FLAG {
    MFT_ENUM_FLAG_SYNCMFT
        | MFT_ENUM_FLAG_ASYNCMFT
        | MFT_ENUM_FLAG_HARDWARE
        | MFT_ENUM_FLAG_SORTANDFILTER
}

/// MFT 的枚举 / 激活 / 配置在全进程内串行；返回的守卫持有到哪儿，串行就到哪儿。
///
/// 后端能力的后台探测和会话自己的编码器 / 解码器可能撞在一起。探测在自己的整个生命
/// 周期内持有（建 → 自测 → 量 → 销毁），会话的编码器 / 解码器在建立期间持有，
/// 两边不会重叠。不可重入：拿着它的代码不要再调会自己取锁的入口。
pub fn lock_transform_setup() -> std::sync::MutexGuard<'static, ()> {
    static SETUP: std::sync::Mutex<()> = std::sync::Mutex::new(());
    SETUP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Media Foundation 运行时守卫：构造时 `MFStartup`，Drop 时 `MFShutdown`。
pub struct MfGuard;

impl MfGuard {
    /// 初始化 Media Foundation（`MFSTARTUP_LITE`，不访问网络注册表）。
    pub fn startup() -> std::result::Result<Self, String> {
        let hr = unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) };
        if hr.is_err() {
            return Err(format!("MFStartup 失败：{hr:?}"));
        }
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

/// 单个视频 MFT 的探测信息。
#[derive(Debug, Clone)]
pub struct MftInfo {
    /// 友好名称（如 "NVIDIA H.264/HEVC Encoder MFT"）。
    pub friendly_name: String,
    /// 是否硬件（驱动内）MFT。
    pub hardware: bool,
}

/// 枚举指定类别的视频 MFT。
///
/// `category` 传 `MFT_CATEGORY_VIDEO_ENCODER` / `MFT_CATEGORY_VIDEO_DECODER`。
pub fn enumerate_video_mfts(
    category: GUID,
    flags: MFT_ENUM_FLAG,
) -> std::result::Result<Vec<MftInfo>, String> {
    Ok(enumerate_transforms(category, None, None, flags)?
        .into_iter()
        .map(|(info, _activate)| info)
        .collect())
}

/// 按「输入 / 输出子类型」枚举视频 MFT，带回激活对象（用的时候再 [`ActivatedMft::activate`]）。
///
/// `input_subtype` / `output_subtype` 任一为 `None` 表示不限。结果按系统排序（T-rating
/// 优先，硬件在前）。编解码器选型用这个：一次枚举就能拿到候选，不必先看名字再重新枚举。
pub fn enumerate_transforms(
    category: GUID,
    input_subtype: Option<GUID>,
    output_subtype: Option<GUID>,
    flags: MFT_ENUM_FLAG,
) -> std::result::Result<Vec<(MftInfo, IMFActivate)>, String> {
    use windows::Win32::Media::MediaFoundation::{MFMediaType_Video, MFT_REGISTER_TYPE_INFO};
    let register = |subtype| {
        Some(MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: subtype,
        })
    };
    let input = input_subtype.and_then(register);
    let output = output_subtype.and_then(register);
    let mut act_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    let hr = unsafe {
        MFTEnumEx(
            category,
            flags,
            input.as_ref().map(|info| info as *const _),
            output.as_ref().map(|info| info as *const _),
            &mut act_ptr,
            &mut count,
        )
    };
    if let Err(e) = hr {
        return Err(format!("MFTEnumEx 失败：{e:?}"));
    }
    if act_ptr.is_null() || count == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(count as usize);
    for index in 0..count as usize {
        // 数组槽位是 COM 指针：按值移出（所有权转移），之后数组内存整体 CoTaskMemFree、
        // 不再对元素做任何事。之前这里 Clone 一份却不释放数组里原有的那份，激活对象全漏了。
        let slot = unsafe { act_ptr.add(index) };
        let Some(activate) = (unsafe { std::ptr::read(slot) }) else {
            continue;
        };
        out.push((activate_info(&activate), activate));
    }
    unsafe { CoTaskMemFree(Some(act_ptr.cast())) };
    Ok(out)
}

/// 按目标 GPU `AdapterLuid`（小端打包 `(HighPart << 32) | LowPart`）枚举硬件视频 MFT（`MFTEnum2`）。
///
/// 仅适用于绑定特定硬件适配器的 IHV 硬件编码 MFT（如 NVIDIA / Intel / AMD 硬件编码器）；
/// 微软自带通用解码器（`Microsoft H264 Video Decoder MFT`、`HEVCVideoExtension` 等）不绑定单卡 LUID，
/// 不得使用本接口过滤，应继续使用 [`enumerate_transforms`] 并在激活后经 `IMFDXGIDeviceManager` 绑卡。
pub fn enumerate_hardware_transforms_for_luid(
    category: GUID,
    input_subtype: Option<GUID>,
    output_subtype: Option<GUID>,
    flags: MFT_ENUM_FLAG,
    adapter_luid: u64,
) -> std::result::Result<Vec<(MftInfo, IMFActivate)>, String> {
    if adapter_luid == 0 {
        return enumerate_transforms(category, input_subtype, output_subtype, flags);
    }
    use windows::Win32::Media::MediaFoundation::{MFMediaType_Video, MFT_REGISTER_TYPE_INFO};
    let register = |subtype| {
        Some(MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: subtype,
        })
    };
    let input = input_subtype.and_then(register);
    let output = output_subtype.and_then(register);
    let mut attrs: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs, 1) }
        .map_err(|e| format!("MFCreateAttributes 失败：{e:?}"))?;
    let attrs = attrs.ok_or_else(|| "MFCreateAttributes 未返回属性对象".to_string())?;
    unsafe { attrs.SetUINT64(&MFT_ENUM_ADAPTER_LUID, adapter_luid) }
        .map_err(|e| format!("设置 MFT_ENUM_ADAPTER_LUID 失败：{e:?}"))?;
    let mut act_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    let hr = unsafe {
        MFTEnum2(
            category,
            flags,
            input.as_ref().map(|info| info as *const _),
            output.as_ref().map(|info| info as *const _),
            &attrs,
            &mut act_ptr,
            &mut count,
        )
    };
    if let Err(e) = hr {
        return Err(format!("MFTEnum2(LUID=0x{adapter_luid:016x}) 失败：{e:?}"));
    }
    if act_ptr.is_null() || count == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(count as usize);
    for index in 0..count as usize {
        let slot = unsafe { act_ptr.add(index) };
        let Some(activate) = (unsafe { std::ptr::read(slot) }) else {
            continue;
        };
        out.push((activate_info(&activate), activate));
    }
    unsafe { CoTaskMemFree(Some(act_ptr.cast())) };
    Ok(out)
}

/// 已激活的 MFT：丢弃时调 `IMFActivate::ShutdownObject`，把硬件会话真正收回（见模块文档）。
pub struct ActivatedMft {
    /// 友好名称与硬件标记。
    pub info: MftInfo,
    activate: IMFActivate,
    /// MFT 本体；丢弃流程里先于 `ShutdownObject` 释放（见 `Drop`）。
    transform: Option<IMFTransform>,
}

impl ActivatedMft {
    /// 激活一个枚举到的 MFT；失败时错误里带上它的友好名称。
    pub fn activate(activate: IMFActivate) -> std::result::Result<Self, String> {
        let info = activate_info(&activate);
        let transform = unsafe { activate.ActivateObject::<IMFTransform>() }
            .map_err(|err| format!("{} 激活失败：{err}", info.friendly_name))?;
        Ok(Self {
            info,
            activate,
            transform: Some(transform),
        })
    }

    /// MFT 本体。
    pub fn transform(&self) -> &IMFTransform {
        self.transform
            .as_ref()
            .expect("MFT 本体只在丢弃流程里才被放掉")
    }
}

impl Drop for ActivatedMft {
    fn drop(&mut self) {
        // 先放掉 MFT 本体（调用方自己留的接口引用会随后释放），再让激活对象收走硬件会话。
        // 顺序照 Chromium：`Destroy()` 里就是 `activate_->ShutdownObject()`。
        self.transform = None;
        if let Err(err) = unsafe { self.activate.ShutdownObject() } {
            tracing::warn!(
                "[mf] {} 关闭硬件会话失败（这个会话可能要等进程退出才收回）：{err}",
                self.info.friendly_name
            );
        }
    }
}

/// 读取一个已枚举 MFT 的友好名称与硬件标记（编码器 / 解码器选型时打印候选列表）。
pub fn activate_info(activate: &IMFActivate) -> MftInfo {
    let friendly_name = allocated_string(activate, &MFT_FRIENDLY_NAME_Attribute)
        .unwrap_or_else(|| "<未命名 MFT>".into());
    let hardware = allocated_string(activate, &MFT_ENUM_HARDWARE_URL_Attribute).is_some();
    MftInfo {
        friendly_name,
        hardware,
    }
}

fn allocated_string(activate: &IMFActivate, key: &GUID) -> Option<String> {
    let mut buffer = PWSTR::null();
    let mut length = 0u32;
    let hr = unsafe { activate.GetAllocatedString(key, &mut buffer, &mut length) };
    if hr.is_err() || buffer.is_null() {
        return None;
    }
    let text = unsafe { buffer.to_string().unwrap_or_default() };
    unsafe { CoTaskMemFree(Some(buffer.as_ptr().cast())) };
    Some(text)
}
