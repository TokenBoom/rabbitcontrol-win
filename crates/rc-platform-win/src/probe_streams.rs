//! 内嵌标准解码探测码流（H.264 / HEVC / AV1，1280×720、8-bit YUV420p、零 B 帧闭合 GOP）。
//!
//! 解码能力实测必须与本机编码器彻底解耦：
//! - 很多 GPU 支持某种 codec 的硬件解码但不支持其硬件编码（如 Intel 12 代 / RTX 30 系支持 AV1 硬解但无 AV1 硬编）；
//! - 个别驱动的 MF 编码 MFT 在探测阶段可能异常报错或吐出非法码流（如 Intel 12 代 H.264 MF 报 `0x8000FFFF`、
//!   AV1 MF 吐出损坏 OBU），若用本机现编测试流测解码会导致全部硬件解码被误判为软件档。
//!
//! 每个内嵌 `.rcps` 文件含 30 帧闭合 GOP（1 IDR + 29 P），运行时零编码开销直接按 2× 循环展开为 60 帧喂给解码器。

use rc_encode::Codec;
use rc_types::Resolution;

/// 内嵌探测码流的帧尺寸（1280×720）。
pub const PROBE_STREAM_RESOLUTION: Resolution = Resolution::new(1280, 720);

/// 将 30 帧闭合 GOP 重复的轮数（2 × 30 = 60 帧，既保持二进制体积极小又保证单线程 CPU 软解耗时远超 20 ms 节拍门槛）。
const PROBE_GOP_REPEATS: usize = 2;

const RCPS_MAGIC: &[u8; 4] = b"RCPS";
const RCPS_VERSION: u8 = 1;
const RCPS_HEADER_LEN: usize = 11;

const H264_720P_RCPS: &[u8] = include_bytes!("../assets/probe_h264_720p.rcps");
const HEVC_720P_RCPS: &[u8] = include_bytes!("../assets/probe_hevc_720p.rcps");
const AV1_720P_RCPS: &[u8] = include_bytes!("../assets/probe_av1_720p.rcps");

/// 已解析的解码探测码流：`(帧尺寸, 访问单元列表)`，每项为 `(码流载荷, 是否关键帧)`。
pub type ProbeStream = (Resolution, Vec<(Vec<u8>, bool)>);

/// 解析内嵌 `RCPS` 探测码流，返回 `(分辨率, 访问单元序列)`；按 `repeats` 展开闭合 GOP。
pub(crate) fn parse_rcps_stream(
    raw: &[u8],
    repeats: usize,
) -> std::result::Result<ProbeStream, String> {
    if raw.len() < RCPS_HEADER_LEN || &raw[..4] != RCPS_MAGIC {
        return Err("RCPS 文件头魔数无效".to_string());
    }
    let version = raw[4];
    if version != RCPS_VERSION {
        return Err(format!("不支持的 RCPS 版本：{version}"));
    }
    let width = u32::from(u16::from_le_bytes([raw[5], raw[6]]));
    let height = u32::from(u16::from_le_bytes([raw[7], raw[8]]));
    let frame_count = usize::from(u16::from_le_bytes([raw[9], raw[10]]));
    if width == 0 || height == 0 || frame_count == 0 {
        return Err("RCPS 元数据为空".to_string());
    }

    let mut base_frames = Vec::with_capacity(frame_count);
    let mut pos = RCPS_HEADER_LEN;
    for idx in 0..frame_count {
        if pos + 5 > raw.len() {
            return Err(format!("RCPS 第 {idx} 帧头截断"));
        }
        let len = u32::from_le_bytes([raw[pos], raw[pos + 1], raw[pos + 2], raw[pos + 3]]) as usize;
        let is_keyframe = (raw[pos + 4] & 1) != 0;
        pos += 5;
        if len == 0 || pos + len > raw.len() {
            return Err(format!("RCPS 第 {idx} 帧载荷越界（len={len}）"));
        }
        base_frames.push((raw[pos..pos + len].to_vec(), is_keyframe));
        pos += len;
    }
    if pos != raw.len() {
        return Err(format!("RCPS 存在尾部冗余字节（{} B）", raw.len() - pos));
    }
    if !base_frames.first().is_some_and(|(_, kf)| *kf) {
        return Err("RCPS 首帧不是关键帧".to_string());
    }

    let repeat_count = repeats.max(1);
    let mut out = Vec::with_capacity(base_frames.len() * repeat_count);
    for _ in 0..repeat_count {
        out.extend(base_frames.iter().cloned());
    }
    Ok((Resolution::new(width, height), out))
}

/// 返回指定编解码器的标准 720p 60 帧解码实测码流（零编码开销、不依赖本机编码器）。
pub fn decode_probe_stream(codec: Codec) -> std::result::Result<ProbeStream, String> {
    let raw = match codec {
        Codec::H264 => H264_720P_RCPS,
        Codec::Hevc => HEVC_720P_RCPS,
        Codec::Av1 => AV1_720P_RCPS,
    };
    let (res, frames) = parse_rcps_stream(raw, PROBE_GOP_REPEATS)?;
    if res != PROBE_STREAM_RESOLUTION {
        return Err(format!(
            "内嵌 {codec:?} 探测码流分辨率异常：{}×{}（预期 {}×{}）",
            res.width, res.height, PROBE_STREAM_RESOLUTION.width, PROBE_STREAM_RESOLUTION.height
        ));
    }
    Ok((res, frames))
}

#[cfg(test)]
#[path = "probe_streams_tests.rs"]
mod tests;
