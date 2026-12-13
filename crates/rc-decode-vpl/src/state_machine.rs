//! oneVPL 同步解码循环的纯逻辑状态机（无 Windows/FFI 依赖，可在任意平台单测）。
//!
//! 职责：
//! - 把 `MFXVideoDECODE_DecodeFrameAsync` 返回码映射为有界循环动作（[`StepDecision`]）；
//! - 约束单包解码迭代上限（[`MAX_DECODE_ITERS`]）、`MFX_WRN_DEVICE_BUSY` 重试上限
//!   （[`MAX_BUSY_RETRIES`]，仅 `yield_now`，禁止阻塞睡眠轮询）、以及单包重建上限
//!   （[`MAX_REINITS_PER_PACKET`]），杜绝畸形码流造成无限循环；
//! - 分类 `MFXVideoCORE_SyncOperation` 返回码（[`SyncDecision`]）；
//! - 校验 `mfxBitstream` 偏移/长度边界（[`bitstream_bounds_ok`]）并计算偶数对齐的可见输出尺寸
//!   （[`visible_size`]）。

use std::time::Duration;

use rc_decode_sync::output_queue::{OutputQueue, SyncGate, Verdict};

use crate::abi_dec::*;
use crate::error::{classify_decode_status, is_device_fatal_status, DecodeStatusClass};

/// 单次 `decode()` 内 `DecodeFrameAsync` 非 busy 迭代上限（防止畸形码流无限循环）。
pub const MAX_DECODE_ITERS: u32 = 32;

/// 单次 `decode()` 内 `MFX_WRN_DEVICE_BUSY` / `MFX_WRN_ALLOC_TIMEOUT_EXPIRED` 的有界重试次数上限
/// （每次重试仅 `std::thread::yield_now()`，严禁睡眠轮询；同时受 [`MAX_BUSY_WAIT`] 时长上限约束）。
pub const MAX_BUSY_RETRIES: u32 = 2000;

/// 单次 `decode()` 内 `MFX_WRN_DEVICE_BUSY` 真实 busy 段累计重试时长上限（与 [`MAX_BUSY_RETRIES`] 双重兜底，不含中间 `SyncOperation`/`Init` 耗时）。
pub const MAX_BUSY_WAIT: Duration = Duration::from_millis(5);

/// 单次 `decode()` 内响应 `MFX_ERR_INCOMPATIBLE_VIDEO_PARAM` 重建解码器的上限。
pub const MAX_REINITS_PER_PACKET: u32 = 2;

/// `MFXVideoCORE_SyncOperation` 的有界超时（毫秒）。
pub const SYNC_TIMEOUT_MS: u32 = 100;

/// 一次 `DecodeFrameAsync` 调用后的纯逻辑裁决。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepDecision {
    /// 已产出 `surface_out` 与 `syncp`：须 `SyncOperation` → 拷入环 → 释放表面。
    /// 若 `param_changed` 为真，同时累加 `params_changed` 计数。
    SyncAndCopy {
        /// 是否伴随 `MFX_WRN_VIDEO_PARAM_CHANGED`。
        param_changed: bool,
    },
    /// 本包码流已消化完，退出循环（`MFX_ERR_MORE_DATA` 或无输出警告）。
    NeedMoreData,
    /// 需要重新取表面再试（`MFX_ERR_MORE_SURFACE` / `MFX_ERR_REALLOC_SURFACE`）。
    RetryMoreSurface,
    /// 设备忙或内部表面池暂满（在预算内）：调用方 `std::thread::yield_now()` 后重试。
    YieldRetryBusy,
    /// 检测到参数变化且本次无输出表面：计数并继续解析剩余码流。
    ContinueParamChanged,
    /// 参数与当前解码器不兼容（在重建预算内）：`Close` → 用剩余码流重新 `DecodeHeader` → `Init`。
    ReinitFromBitstream,
    /// 设备级致命错误（`DEVICE_LOST` / `DEVICE_FAILED` / `GPU_HANG`）：清空输出并返回 `Err`。
    DeviceFatal(mfxStatus),
    /// 码流级错误或迭代/busy/重建超限：走 `fail_state` 并返回 `NeedKeyframe`。
    StreamFail {
        /// 简明原因。
        reason: &'static str,
        /// 触发时的 `mfxStatus`。
        status: mfxStatus,
    },
}

/// 单次 `decode()` 调用内解码循环的有界计数器状态。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DecodeLoopState {
    iters: u32,
    busy_retries: u32,
    reinits: u32,
}

impl DecodeLoopState {
    /// 创建新的单包循环状态。
    pub const fn new() -> Self {
        Self {
            iters: 0,
            busy_retries: 0,
            reinits: 0,
        }
    }

    /// 已消耗的非 busy 迭代次数。
    pub const fn iters(&self) -> u32 {
        self.iters
    }

    /// 已消耗的 busy 重试次数。
    pub const fn busy_retries(&self) -> u32 {
        self.busy_retries
    }

    /// 已触发的重建次数。
    pub const fn reinits(&self) -> u32 {
        self.reinits
    }

    /// 根据本次 `DecodeFrameAsync` 返回码、是否产出了 `(surface_out, syncp)` 以及本次包内真实
    /// busy 段累计等待时长 `busy_elapsed`（不含中间 `SyncOperation`/`Init` 耗时）决定下一步动作。
    pub fn on_decode_status(
        &mut self,
        status: mfxStatus,
        has_output: bool,
        busy_elapsed: Duration,
    ) -> StepDecision {
        if is_device_fatal_status(status) {
            return StepDecision::DeviceFatal(status);
        }

        // `MFX_WRN_DEVICE_BUSY` 与 `MFX_WRN_ALLOC_TIMEOUT_EXPIRED` 走独立有界重试预算
        // （次数上限 MAX_BUSY_RETRIES 与时长上限 MAX_BUSY_WAIT 双重兜底），避免正常 busy yield
        // 耗尽 `MAX_DECODE_ITERS`，也避免多核下 200 次 yield 仅 ~0.2ms 就误判超时。
        if matches!(status, MFX_WRN_DEVICE_BUSY | MFX_WRN_ALLOC_TIMEOUT_EXPIRED) {
            if self.busy_retries >= MAX_BUSY_RETRIES || busy_elapsed >= MAX_BUSY_WAIT {
                return StepDecision::StreamFail {
                    reason: "MFX_WRN_DEVICE_BUSY 重试次数或时长超限",
                    status,
                };
            }
            self.busy_retries += 1;
            return StepDecision::YieldRetryBusy;
        }

        if self.iters >= MAX_DECODE_ITERS {
            return StepDecision::StreamFail {
                reason: "单包解码迭代次数超限",
                status,
            };
        }
        self.iters += 1;

        match classify_decode_status(status) {
            DecodeStatusClass::Ok => {
                if has_output {
                    StepDecision::SyncAndCopy {
                        param_changed: false,
                    }
                } else {
                    StepDecision::StreamFail {
                        reason: "DecodeFrameAsync 返回 NONE 但缺少输出表面或同步点",
                        status,
                    }
                }
            }
            DecodeStatusClass::NeedMoreData => StepDecision::NeedMoreData,
            DecodeStatusClass::NeedMoreSurface | DecodeStatusClass::ReallocSurface => {
                StepDecision::RetryMoreSurface
            }
            DecodeStatusClass::ParamChanged => {
                if has_output {
                    StepDecision::SyncAndCopy {
                        param_changed: true,
                    }
                } else {
                    StepDecision::ContinueParamChanged
                }
            }
            DecodeStatusClass::Incompatible => {
                if self.reinits >= MAX_REINITS_PER_PACKET {
                    StepDecision::StreamFail {
                        reason: "单包 INCOMPATIBLE_VIDEO_PARAM 重建次数超限",
                        status,
                    }
                } else {
                    self.reinits += 1;
                    StepDecision::ReinitFromBitstream
                }
            }
            DecodeStatusClass::OtherWarning => {
                if has_output {
                    StepDecision::SyncAndCopy {
                        param_changed: false,
                    }
                } else {
                    StepDecision::NeedMoreData
                }
            }
            DecodeStatusClass::DeviceFatal => StepDecision::DeviceFatal(status),
            DecodeStatusClass::DeviceBusy => StepDecision::YieldRetryBusy,
            DecodeStatusClass::OtherError => StepDecision::StreamFail {
                reason: "DecodeFrameAsync 返回码流错误",
                status,
            },
        }
    }
}

/// `MFXVideoCORE_SyncOperation` 返回码分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncDecision {
    /// 同步完成，输出表面可读。
    Ready,
    /// 超时仍未完成（`MFX_WRN_IN_EXECUTION`）。
    Timeout,
    /// 设备级致命错误。
    DeviceFatal(mfxStatus),
    /// 其它错误（如 `MFX_ERR_ABORTED` 等）。
    Error(mfxStatus),
}

/// 分类 `MFXVideoCORE_SyncOperation` 返回状态。
pub const fn classify_sync_status(status: mfxStatus) -> SyncDecision {
    match status {
        MFX_ERR_NONE => SyncDecision::Ready,
        MFX_WRN_IN_EXECUTION => SyncDecision::Timeout,
        s if is_device_fatal_status(s) => SyncDecision::DeviceFatal(s),
        s => SyncDecision::Error(s),
    }
}

/// `DecodeHeader` 返回 `MFX_ERR_MORE_DATA`（`!initialized`）时的收口决策。
///
/// 因 `VplDecoder` 不做跨包 bitstream 缓存，在 `!initialized` 时无法靠后续 P 帧补全序列头；
/// 无论处于初始路径还是 `ReinitFromBitstream` 路径，都必须强制维持不变量
/// **`!initialized => waiting_keyframe == true`** 并同步返回 [`Verdict::NeedKeyframe`]
/// （满足 `rc-decode` 的 `NeedKeyframe` 与 `needs_keyframe()` 双置位契约，同时杜绝
/// `initialized=false && waiting_keyframe=false` 放行后续 P 帧造成永久黑屏死锁）。
pub fn on_header_more_data<T>(gate: &mut SyncGate, out: &mut OutputQueue<T>) -> Verdict<T> {
    gate.fail(out);
    debug_assert!(gate.waiting_keyframe());
    Verdict::NeedKeyframe
}

/// 校验 `mfxBitstream` 的 `DataOffset + DataLength <= MaxLength`（防止异常驱动越界写回）。
#[inline]
pub const fn bitstream_bounds_ok(data_offset: u32, data_length: u32, max_length: u32) -> bool {
    match data_offset.checked_add(data_length) {
        Some(end) => end <= max_length,
        None => false,
    }
}

/// 计算送入 NV12 `TextureRing::copy_subresource` 的偶数对齐可见尺寸 `(width, height)`。
///
/// 策略与 MF / NVDEC 对齐：
/// 1. 优先取 `CropW`/`CropH`（非 0 时），为 0 则分别回退到 `FrameInfo.Width`/`Height`；
///    若仍为 0 则回退到源纹理尺寸 `tex_w`/`tex_h`；
/// 2. 当源纹理尺寸非 0 时，夹紧至不超过 `(tex_w, tex_h)`，杜绝越界拷贝；
/// 3. NV12 要求宽高为非零偶数：向下取偶（`& !1`，与 NVDEC `visible_rect` 一致，绝不读超源纹理）；
/// 4. 结果任一维度为 0 时报错。
pub fn visible_size(
    crop_w: u16,
    crop_h: u16,
    frame_w: u16,
    frame_h: u16,
    tex_w: u32,
    tex_h: u32,
) -> Result<(u32, u32), String> {
    let raw_w = if crop_w > 0 {
        u32::from(crop_w)
    } else if frame_w > 0 {
        u32::from(frame_w)
    } else {
        tex_w
    };
    let raw_h = if crop_h > 0 {
        u32::from(crop_h)
    } else if frame_h > 0 {
        u32::from(frame_h)
    } else {
        tex_h
    };
    let clamped_w = if tex_w > 0 { raw_w.min(tex_w) } else { raw_w };
    let clamped_h = if tex_h > 0 { raw_h.min(tex_h) } else { raw_h };
    let w = clamped_w & !1;
    let h = clamped_h & !1;
    if w == 0 || h == 0 {
        return Err(format!(
            "oneVPL 可见尺寸非法：crop={crop_w}x{crop_h} frame={frame_w}x{frame_h} tex={tex_w}x{tex_h}"
        ));
    }
    Ok((w, h))
}

#[cfg(test)]
#[path = "state_machine_tests.rs"]
mod tests;
