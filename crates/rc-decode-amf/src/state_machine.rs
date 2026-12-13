//! AMD AMF 同步解码循环的纯逻辑状态机与几何校验（无 Windows/FFI 依赖，可在任意平台单测）。
//!
//! 职责：
//! - 约束单包提交/轮询的双重有界上限（迭代上限 + 墙钟超时：普通帧 50 ms / IDR 100 ms，全程零 `sleep`，仅 `yield_now`）；
//! - 映射 `AMFComponent::SubmitInput`（[`SubmitDecision`]）、背压抽帧 `QueryOutput`（[`DrainQueryDecision`]）
//!   与等待输出 `QueryOutput`（[`QueryDecision`]）的全部返回码，区分 `AMF_NEED_MORE_INPUT` 与超时；
//! - 强制超时/码流错误无孤儿收口（[`on_timeout_or_error`]：必调用 `AMFComponent::Flush()`、清空 `OutputQueue`、
//!   置 `waiting_keyframe = true` 并返回 `NeedKeyframe`）；
//! - 校验 `TextureArrayIndex` 子资源越界与 NV12 偶数对齐裁剪框（[`resolve_subresource`] / [`visible_crop_box`]），
//!   以及分辨率切换 `ReInit` 目标尺寸校验（[`resolve_reinit_size`]）。

use std::time::Duration;

use rc_decode_sync::output_queue::{OutputQueue, SyncGate, Verdict};

use crate::abi_dec::*;
use crate::error::{classify_decode_result, is_device_fatal_code, DecodeResultClass};

/// 普通帧（P 帧）单包同步等待的墙钟超时上限。
pub const NORMAL_FRAME_TIMEOUT: Duration = Duration::from_millis(50);

/// 关键帧（IDR）单包同步等待的墙钟超时上限（首帧或大码量 IDR 允许略宽裕）。
pub const IDR_FRAME_TIMEOUT: Duration = Duration::from_millis(100);

/// 单包内 `AMF_INPUT_FULL` / `AMF_DECODER_NO_FREE_SURFACES` 重试次数熔断保险丝
/// （仅防单调时钟异常时无限循环；正常场景由 50 ms / 100 ms 墙钟超时裁决，避免高速 CPU 提前误超时）。
pub const MAX_SUBMIT_RETRIES: u32 = 250_000;

/// 单包内 `SubmitInput` 返回 `AMF_REPEAT`（单缓冲含多帧，需传 `NULL` 续交）的次数上限。
///
/// 官方依据：`SimpleDecoder.cpp:207-210`、`AMF_Video_Decode_API.md:328`。
pub const MAX_REPEAT_SUBMISSIONS_PER_PACKET: u32 = 8;

/// 单包内 `QueryOutput` 返回 `AMF_REPEAT`（或 `AMF_OK + NULL`）的轮询次数熔断保险丝
/// （仅防单调时钟异常时无限循环；正常场景由 50 ms / 100 ms 墙钟超时裁决）。
pub const MAX_QUERY_RETRIES: u32 = 500_000;

/// 单包内响应 `AMF_RESOLUTION_CHANGED` 触发重建（`Flush + ReInit`）的次数上限。
pub const MAX_RES_CHANGES_PER_PACKET: u32 = 2;

/// 按帧类型返回本包允许的同步等待墙钟超时上限。
#[inline]
pub const fn frame_timeout(is_idr: bool) -> Duration {
    if is_idr {
        IDR_FRAME_TIMEOUT
    } else {
        NORMAL_FRAME_TIMEOUT
    }
}

/// 一次 `AMFComponent::SubmitInput` 调用后的纯逻辑裁决。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitDecision {
    /// 输入已被 AMF 接受，进入 `QueryOutput` 收集本帧输出。
    Submitted {
        /// 是否伴随 `AMF_RESOLUTION_UPDATED`（adaptive 模式 ROI 更新，无需 `ReInit`）。
        res_updated: bool,
    },
    /// AMF 返回 `AMF_NEED_MORE_INPUT`（例如仅含参数集的包，尚未构成完整可解画面）：
    /// 不视为超时或错误，**不**调用 `Flush()`，结束本包并按 `SyncGate::finish` 收口。
    NeedMoreInput,
    /// `AMF_INPUT_FULL` / `AMF_DECODER_NO_FREE_SURFACES`（在预算内）：
    /// 先尝试一次 `QueryOutput` 排空释放表面池，再 `yield_now()` 重试提交同一缓冲（防死锁）。
    DrainAndRetrySubmit,
    /// `SubmitInput` 返回 `AMF_REPEAT`（单缓冲含多帧，在预算内）：
    /// 先尝试一次 `QueryOutput` 释放输出池，再 `yield_now()` 并调用 `SubmitInput(NULL)` 处理剩余数据。
    DrainAndSubmitNull,
    /// `AMF_RESOLUTION_CHANGED`（在单包重建预算内）：
    /// `Flush` → 清旧分辨率 `OutputQueue` → 读 `AMF_VIDEO_DECODER_CURRENT_SIZE` 并 `ReInit` → 重新提交本包缓冲。
    ReinitAndRetrySubmit,
    /// 提交重试次数或墙钟超时超限：必须 `Flush` + 清空 `OutputQueue` + `waiting_keyframe = true` + `NeedKeyframe`。
    Timeout {
        /// 超限时的 `AMF_RESULT`。
        code: AMF_RESULT,
    },
    /// 设备级致命错误：立刻向上层返回 `Err`。
    DeviceFatal(AMF_RESULT),
    /// 其它码流级错误或单包分辨率重建超限：走 `Flush` + `NeedKeyframe`。
    StreamFail {
        /// 简明原因。
        reason: &'static str,
        /// 触发时的 `AMF_RESULT`。
        code: AMF_RESULT,
    },
}

/// 在 `SubmitInput` 背压重试期间执行一次非阻塞 `QueryOutput` 抽帧的纯逻辑裁决。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainQueryDecision {
    /// 抽到一张完整输出，拷入纹理环并入 `OutputQueue` 后继续重试 `SubmitInput`。
    OutputReady {
        /// 是否伴随 `AMF_RESOLUTION_UPDATED`。
        res_updated: bool,
    },
    /// 暂无可抽输出（`AMF_REPEAT` / `AMF_NEED_MORE_INPUT` / `AMF_OK + NULL`），可 `yield_now()` 后继续重试。
    NoOutputYet,
    /// 抽帧时检测到 `AMF_RESOLUTION_CHANGED`（在预算内）：重建并重新提交当前缓冲。
    ReinitAndResubmit,
    /// 设备级致命错误：立刻返回 `Err`。
    DeviceFatal(AMF_RESULT),
    /// 流错误或重建超限：走 `Flush` + `NeedKeyframe`。
    StreamFail {
        /// 简明原因。
        reason: &'static str,
        /// 触发时的 `AMF_RESULT`。
        code: AMF_RESULT,
    },
}

/// 在 `SubmitInput` 成功后轮询 `AMFComponent::QueryOutput` 的纯逻辑裁决。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryDecision {
    /// 取得非空输出：拷入纹理环并入 `OutputQueue`，结束本包等待（1 进 1 出）。
    OutputReady {
        /// 是否伴随 `AMF_RESOLUTION_UPDATED`（ROI 已更新，无需 `ReInit`）。
        res_updated: bool,
    },
    /// 尚未就绪（`AMF_REPEAT` 或 `AMF_OK + NULL`，在预算内）：`yield_now()` 后重试 `QueryOutput`。
    YieldRetryQuery {
        /// 是否伴随 `AMF_RESOLUTION_UPDATED`。
        res_updated: bool,
    },
    /// AMF 显式返回 `AMF_NEED_MORE_INPUT`：当前未出帧且解码器未出错，不调用 `Flush`，按 `SyncGate::finish` 收口。
    NeedMoreInput,
    /// 检测到 `AMF_RESOLUTION_CHANGED`（在预算内）：`Flush` + `ReInit` 并重新提交当前包。
    ReinitAndResubmit,
    /// 轮询次数或墙钟超时超限：必须 `Flush` + 清空 `OutputQueue` + `waiting_keyframe = true` + `NeedKeyframe`。
    Timeout {
        /// 超限时的 `AMF_RESULT`。
        code: AMF_RESULT,
    },
    /// 设备级致命错误：立刻返回 `Err`。
    DeviceFatal(AMF_RESULT),
    /// 其它流错误或重建超限：走 `Flush` + `NeedKeyframe`。
    StreamFail {
        /// 简明原因。
        reason: &'static str,
        /// 触发时的 `AMF_RESULT`。
        code: AMF_RESULT,
    },
}

/// 单次 `decode()` 调用内 AMF 提交/轮询循环的有界预算状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AmfLoopState {
    timeout: Duration,
    submit_retries: u32,
    repeat_submits: u32,
    query_repeats: u32,
    res_changes: u32,
}

impl AmfLoopState {
    /// 按帧类型创建单包循环状态（普通帧 50 ms，IDR 100 ms）。
    pub const fn new(is_idr: bool) -> Self {
        Self::with_timeout(frame_timeout(is_idr))
    }

    /// 以显式超时预算创建单包循环状态（便于单测自定义阈值）。
    pub const fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout,
            submit_retries: 0,
            repeat_submits: 0,
            query_repeats: 0,
            res_changes: 0,
        }
    }

    /// 本包墙钟超时上限。
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// 已消耗的背压提交重试次数。
    pub const fn submit_retries(&self) -> u32 {
        self.submit_retries
    }

    /// 已消耗的 `AMF_REPEAT` 续交次数。
    pub const fn repeat_submits(&self) -> u32 {
        self.repeat_submits
    }

    /// 已消耗的 `QueryOutput` 重试次数。
    pub const fn query_repeats(&self) -> u32 {
        self.query_repeats
    }

    /// 已触发的分辨率重建次数。
    pub const fn res_changes(&self) -> u32 {
        self.res_changes
    }

    /// 根据 `SubmitInput` 返回码与本包已流逝墙钟时间决定下一步动作。
    pub fn on_submit_result(&mut self, code: AMF_RESULT, elapsed: Duration) -> SubmitDecision {
        if is_device_fatal_code(code) {
            return SubmitDecision::DeviceFatal(code);
        }
        match classify_decode_result(code) {
            DecodeResultClass::Ok => SubmitDecision::Submitted { res_updated: false },
            DecodeResultClass::ResolutionUpdated => SubmitDecision::Submitted { res_updated: true },
            DecodeResultClass::NeedMoreInput => SubmitDecision::NeedMoreInput,
            DecodeResultClass::InputFull | DecodeResultClass::NoFreeSurfaces => {
                if self.submit_retries >= MAX_SUBMIT_RETRIES || elapsed >= self.timeout {
                    SubmitDecision::Timeout { code }
                } else {
                    self.submit_retries += 1;
                    SubmitDecision::DrainAndRetrySubmit
                }
            }
            DecodeResultClass::Repeat => {
                if self.repeat_submits >= MAX_REPEAT_SUBMISSIONS_PER_PACKET
                    || elapsed >= self.timeout
                {
                    SubmitDecision::Timeout { code }
                } else {
                    self.repeat_submits += 1;
                    SubmitDecision::DrainAndSubmitNull
                }
            }
            DecodeResultClass::ResolutionChanged => {
                if self.res_changes >= MAX_RES_CHANGES_PER_PACKET {
                    SubmitDecision::StreamFail {
                        reason: "单包 AMF_RESOLUTION_CHANGED 重建次数超限",
                        code,
                    }
                } else {
                    self.res_changes += 1;
                    SubmitDecision::ReinitAndRetrySubmit
                }
            }
            DecodeResultClass::DeviceFatal => SubmitDecision::DeviceFatal(code),
            DecodeResultClass::Eof | DecodeResultClass::OtherError => SubmitDecision::StreamFail {
                reason: "SubmitInput 返回码流错误",
                code,
            },
        }
    }

    /// 根据背压重试阶段单次非阻塞 `QueryOutput` 结果决定下一步动作。
    pub fn on_drain_query_result(
        &mut self,
        code: AMF_RESULT,
        has_data: bool,
    ) -> DrainQueryDecision {
        if is_device_fatal_code(code) {
            return DrainQueryDecision::DeviceFatal(code);
        }
        match classify_decode_result(code) {
            DecodeResultClass::Ok if has_data => {
                DrainQueryDecision::OutputReady { res_updated: false }
            }
            DecodeResultClass::ResolutionUpdated if has_data => {
                DrainQueryDecision::OutputReady { res_updated: true }
            }
            DecodeResultClass::Ok
            | DecodeResultClass::ResolutionUpdated
            | DecodeResultClass::Repeat
            | DecodeResultClass::NeedMoreInput => DrainQueryDecision::NoOutputYet,
            DecodeResultClass::ResolutionChanged => {
                if self.res_changes >= MAX_RES_CHANGES_PER_PACKET {
                    DrainQueryDecision::StreamFail {
                        reason: "单包 AMF_RESOLUTION_CHANGED 重建次数超限",
                        code,
                    }
                } else {
                    self.res_changes += 1;
                    DrainQueryDecision::ReinitAndResubmit
                }
            }
            DecodeResultClass::DeviceFatal => DrainQueryDecision::DeviceFatal(code),
            DecodeResultClass::Eof
            | DecodeResultClass::InputFull
            | DecodeResultClass::NoFreeSurfaces
            | DecodeResultClass::OtherError => DrainQueryDecision::StreamFail {
                reason: "背压抽帧 QueryOutput 返回异常状态",
                code,
            },
        }
    }

    /// 根据提交完成后的 `QueryOutput` 返回码、是否拿到非空数据和已流逝时长决定下一步动作。
    pub fn on_query_result(
        &mut self,
        code: AMF_RESULT,
        has_data: bool,
        elapsed: Duration,
    ) -> QueryDecision {
        if is_device_fatal_code(code) {
            return QueryDecision::DeviceFatal(code);
        }
        match classify_decode_result(code) {
            DecodeResultClass::Ok if has_data => QueryDecision::OutputReady { res_updated: false },
            DecodeResultClass::ResolutionUpdated if has_data => {
                QueryDecision::OutputReady { res_updated: true }
            }
            DecodeResultClass::Repeat
            | DecodeResultClass::Ok
            | DecodeResultClass::ResolutionUpdated => {
                let res_updated = code == AMF_RESOLUTION_UPDATED;
                if self.query_repeats >= MAX_QUERY_RETRIES || elapsed >= self.timeout {
                    QueryDecision::Timeout { code }
                } else {
                    self.query_repeats += 1;
                    QueryDecision::YieldRetryQuery { res_updated }
                }
            }
            DecodeResultClass::NeedMoreInput => QueryDecision::NeedMoreInput,
            DecodeResultClass::ResolutionChanged => {
                if self.res_changes >= MAX_RES_CHANGES_PER_PACKET {
                    QueryDecision::StreamFail {
                        reason: "单包 AMF_RESOLUTION_CHANGED 重建次数超限",
                        code,
                    }
                } else {
                    self.res_changes += 1;
                    QueryDecision::ReinitAndResubmit
                }
            }
            DecodeResultClass::DeviceFatal => QueryDecision::DeviceFatal(code),
            DecodeResultClass::Eof
            | DecodeResultClass::InputFull
            | DecodeResultClass::NoFreeSurfaces
            | DecodeResultClass::OtherError => QueryDecision::StreamFail {
                reason: "QueryOutput 返回异常状态",
                code,
            },
        }
    }
}

/// 超时或流错误收口计划：强制组件 `Flush` 与队列清零。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResetPlan {
    /// 是否必须调用 `AMFComponent::Flush()` 清空 AMF 内部在途输入/输出。
    pub must_flush_component: bool,
    /// 从 `OutputQueue` 丢弃的在途输出数量。
    pub dropped_outputs: usize,
}

/// 超时或不可恢复码流错误的统一同步收口（方案 §3.2 契约）。
///
/// 强制要求：
/// 1. 清空 `OutputQueue` 并累加丢弃计数；
/// 2. 置 `gate.waiting_keyframe() == true`；
/// 3. 返回 `Verdict::NeedKeyframe` 与 `ResetPlan { must_flush_component: true, .. }`，
///    确保调用方必执行 `AMFComponent::Flush()`，绝不留下孤儿输出到下一次 `decode()`。
pub fn on_timeout_or_error<T>(
    gate: &mut SyncGate,
    out: &mut OutputQueue<T>,
) -> (Verdict<T>, ResetPlan) {
    let dropped_outputs = gate.fail(out);
    debug_assert!(gate.waiting_keyframe());
    debug_assert!(out.is_empty());
    (
        Verdict::NeedKeyframe,
        ResetPlan {
            must_flush_component: true,
            dropped_outputs,
        },
    )
}

/// NV12 源纹理裁剪区域（所有边均已偶数对齐且严格落于 `[0, tex_w] × [0, tex_h]` 内）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CropBox {
    /// 裁剪左边界（像素，偶数）。
    pub left: u32,
    /// 裁剪上边界（像素，偶数）。
    pub top: u32,
    /// 可见宽度（像素，非零偶数）。
    pub width: u32,
    /// 可见高度（像素，非零偶数）。
    pub height: u32,
}

/// 计算送入 D3D11 NV12 `CopySubresourceRegion` 的偶数对齐裁剪框（防越界、兼容非零偏移）。
///
/// - D3D11 要求 NV12（4:2:0）`D3D11_BOX` 的 `left / top / right / bottom` 均为 2 像素对齐；
/// - 负偏移直接报错拒绝；`plane_w / plane_h <= 0` 回退到源纹理剩余尺寸；
/// - 夹紧到 `(tex_w, tex_h)` 后向下取偶（`& !1`），绝不越界读取源纹理。
pub fn visible_crop_box(
    offset_x: i32,
    offset_y: i32,
    plane_w: i32,
    plane_h: i32,
    tex_w: u32,
    tex_h: u32,
) -> Result<CropBox, String> {
    if offset_x < 0 || offset_y < 0 {
        return Err(format!("AMF 平面偏移非法：offset=({offset_x},{offset_y})"));
    }
    let left = (offset_x as u32) & !1;
    let top = (offset_y as u32) & !1;
    if left >= tex_w || top >= tex_h {
        return Err(format!(
            "AMF 平面偏移超出源纹理：offset=({offset_x},{offset_y}) tex={tex_w}x{tex_h}"
        ));
    }
    let avail_w = tex_w - left;
    let avail_h = tex_h - top;
    let raw_w = if plane_w > 0 { plane_w as u32 } else { avail_w };
    let raw_h = if plane_h > 0 { plane_h as u32 } else { avail_h };
    let width = raw_w.min(avail_w) & !1;
    let height = raw_h.min(avail_h) & !1;
    if width == 0 || height == 0 {
        return Err(format!(
            "AMF 可见尺寸非法：offset=({offset_x},{offset_y}) plane={plane_w}x{plane_h} tex={tex_w}x{tex_h}"
        ));
    }
    Ok(CropBox {
        left,
        top,
        width,
        height,
    })
}

/// 校验并计算 `ID3D11DeviceContext::CopySubresourceRegion` 的源子资源索引
/// （`D3D11CalcSubresource(0, slice, mip_levels) = slice * mip_levels`）。
///
/// - 仅在单张纹理（`array_size == 1`）时允许缺失 `TextureArrayIndex` 属性并返回 `Ok(0)`；
/// - 当 `array_size > 1` 且 `raw_array_index == None` 时直接 fail-fast 报错（拒绝盲拷 slice 0 导致花屏/错帧）；
/// - 负值或 `slice >= array_size` 一律报错拒绝，绝不越界拷贝。
pub fn resolve_subresource(
    raw_array_index: Option<i64>,
    array_size: u32,
    mip_levels: u32,
) -> Result<u32, String> {
    if array_size == 0 || mip_levels == 0 {
        return Err(format!(
            "AMF 源纹理描述非法：ArraySize={array_size} MipLevels={mip_levels}"
        ));
    }
    let slice = match raw_array_index {
        None if array_size == 1 => 0u32,
        None => {
            return Err(format!(
                "AMF 纹理数组（ArraySize={array_size}）缺少 TextureArrayIndex 属性，拒绝盲拷 slice 0"
            ));
        }
        Some(idx) => u32::try_from(idx)
            .map_err(|_| format!("AMF TextureArrayIndex 非法（负值或溢出）：{idx}"))?,
    };
    if slice >= array_size {
        return Err(format!(
            "AMF TextureArrayIndex={slice} 越界（纹理 ArraySize={array_size}）"
        ));
    }
    slice
        .checked_mul(mip_levels)
        .ok_or_else(|| format!("AMF 子资源索引溢出：slice={slice} mip_levels={mip_levels}"))
}

/// 计算 `AMF_RESOLUTION_CHANGED` 后的 `ReInit(w, h)` 目标尺寸并校验硬件能力上下限。
///
/// - 若组件暴露了合法正尺寸 `AMF_VIDEO_DECODER_CURRENT_SIZE`，校验不超过 `(max_width, max_height)`，
///   且当 `min_width > 0` / `min_height > 0` 时不低于最小宽高下限；
/// - 若属性缺失或返回 `(0, 0)`，返回 `Ok((0, 0))` 由 `ReInit(0, 0)` 按后续码流自适应。
pub fn resolve_reinit_size(
    current_size: Option<AMFSize>,
    min_width: u32,
    min_height: u32,
    max_width: u32,
    max_height: u32,
) -> Result<(i32, i32), String> {
    let Some(sz) = current_size else {
        return Ok((0, 0));
    };
    if sz.width <= 0 || sz.height <= 0 {
        return Ok((0, 0));
    }
    let w = sz.width as u32;
    let h = sz.height as u32;
    if w > max_width
        || h > max_height
        || (min_width > 0 && w < min_width)
        || (min_height > 0 && h < min_height)
    {
        return Err(format!(
            "码流新分辨率 {w}x{h} 超出 AMF 硬件解码能力范围 {min_width}x{min_height}..={max_width}x{max_height}"
        ));
    }
    Ok((sz.width, sz.height))
}

#[cfg(test)]
#[path = "state_machine_tests.rs"]
mod tests;
