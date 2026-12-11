//! 跨端（Windows Host → macOS `rc-decode-vt`）100% 同构码流校验、参数集追踪与闭合 GOP 核对器。
//!
//! 覆盖跨端 Bug 清单 M1–M7：
//! - **M1**：真实码流关键帧裁决（H.264 `nal_type==5` / HEVC `16..=21` 且拦截 RASL / AV1 首个帧 OBU 语义）；
//! - **M2 / M3**：参数集追踪——与 macOS `rc-decode-vt/src/params.rs` 1:1 对齐，拦截 P 帧参数变更与不完整单边变更，
//!   在合法部分更新时同步更新缓存并严格按 `VPS → SPS → PPS`（或 AV1 `TD → SeqHdr`）顺序补齐；
//! - **M4**：AV1 OBU 严格校验（`obu_forbidden_bit==0`、`obu_has_size_field==1`、LEB128、禁止隐藏关键帧与纯隐藏 TU）；
//! - **M6**：H.264 SPS（含 `frame_crop_*_offset`）与 AV1 Sequence Header 有效尺寸精确解析；
//! - **M7**：严格 Annex-B 切分（首字节起始码、零空 NAL、HEVC NAL ≥ 2 字节、至少 1 个 VCL）。

use std::fmt;
use std::ops::Range;

use rc_encode::Codec;
use rc_types::FrameKind;

const START_CODE_4: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

const H264_NAL_AUD: u8 = 9;
const HEVC_NAL_AUD: u8 = 35;

/// 码流校验失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BitstreamError {
    /// 输入为空。
    Empty,
    /// 不以合法 Annex-B 起始码开头或存在空 NAL / 非法位。
    MalformedAnnexB(&'static str),
    /// 缺少可解码的 VCL Slice 或 AV1 可见帧 OBU。
    NoDecodableFrame,
    /// HEVC 出现 Open-GOP RASL 前导帧（丢包恢复/随机接入必花屏）。
    HevcRaslLeadingFrame,
    /// AV1 OBU 语法或结构非法。
    InvalidAv1Obu(&'static str),
    /// AV1 输出了隐藏关键帧（`show_frame == 0`），违反零延迟闭合 GOP 红线。
    HiddenAv1Keyframe,
}

impl fmt::Display for BitstreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "码流为空"),
            Self::MalformedAnnexB(msg) => write!(f, "Annex-B 结构非法：{msg}"),
            Self::NoDecodableFrame => write!(f, "访问单元缺少可解码帧载荷"),
            Self::HevcRaslLeadingFrame => write!(f, "HEVC 存在 Open-GOP RASL 前导帧"),
            Self::InvalidAv1Obu(msg) => write!(f, "AV1 OBU 非法：{msg}"),
            Self::HiddenAv1Keyframe => write!(f, "AV1 输出了 show_frame=0 隐藏关键帧"),
        }
    }
}

/// `pos` 处是否为 Annex-B 起始码（4 字节或 3 字节）。
#[inline]
fn start_code_len_at(buf: &[u8], pos: usize) -> Option<usize> {
    let rest = buf.get(pos..)?;
    if rest.len() >= 4 && rest[0] == 0 && rest[1] == 0 && rest[2] == 0 && rest[3] == 1 {
        Some(4)
    } else if rest.len() >= 3 && rest[0] == 0 && rest[1] == 0 && rest[2] == 1 {
        Some(3)
    } else {
        None
    }
}

/// 8 字节 SWAR 定位下一个 Annex-B 起始码。
#[inline]
fn find_next_start_code(buf: &[u8], mut pos: usize) -> usize {
    let len = buf.len();
    while pos + 3 <= len {
        while pos + 8 <= len {
            let word = u64::from_ne_bytes([
                buf[pos],
                buf[pos + 1],
                buf[pos + 2],
                buf[pos + 3],
                buf[pos + 4],
                buf[pos + 5],
                buf[pos + 6],
                buf[pos + 7],
            ]);
            let has_zero =
                (word.wrapping_sub(0x0101_0101_0101_0101)) & !word & 0x8080_8080_8080_8080;
            if has_zero == 0 {
                pos += 8;
            } else {
                break;
            }
        }
        if pos + 3 > len {
            return len;
        }
        if buf[pos] == 0 && buf[pos + 1] == 0 {
            if buf[pos + 2] == 1 {
                return pos;
            }
            if pos + 3 < len && buf[pos + 2] == 0 && buf[pos + 3] == 1 {
                return pos;
            }
        }
        pos += 1;
    }
    len
}

/// 严格切分 Annex-B 流为 `(nal_type, payload_range)`，与 macOS `rc-decode-vt` 100% 同构。
pub(crate) fn split_annexb_nals(
    codec: Codec,
    input: &[u8],
    out: &mut Vec<(u8, Range<usize>)>,
) -> Result<(), BitstreamError> {
    out.clear();
    if input.is_empty() {
        return Err(BitstreamError::Empty);
    }
    let min_nal_len = if codec == Codec::Hevc { 2 } else { 1 };
    let mut pos = 0usize;
    while pos < input.len() {
        let sc_len = start_code_len_at(input, pos)
            .ok_or(BitstreamError::MalformedAnnexB("未以起始码开头"))?;
        let payload_start = pos + sc_len;
        if payload_start >= input.len() {
            return Err(BitstreamError::MalformedAnnexB("尾随孤立起始码"));
        }
        let next = find_next_start_code(input, payload_start);
        if next.saturating_sub(payload_start) < min_nal_len {
            return Err(BitstreamError::MalformedAnnexB("存在空 NAL 或短于最小头长"));
        }
        let hdr = input[payload_start];
        if (hdr & 0x80) != 0 {
            return Err(BitstreamError::MalformedAnnexB("forbidden_zero_bit 非零"));
        }
        let nal_type = match codec {
            Codec::H264 => hdr & 0x1f,
            Codec::Hevc => (hdr >> 1) & 0x3f,
            Codec::Av1 => unreachable!(),
        };
        out.push((nal_type, payload_start..next));
        pos = next;
    }
    Ok(())
}

/// 单条 AV1 OBU 解析结果（零拷贝范围）。
#[derive(Debug, Clone)]
pub(crate) struct ObuSpan {
    pub(crate) obu_type: u8,
    pub(crate) raw: Range<usize>,
    pub(crate) payload: Range<usize>,
}

const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_TEMPORAL_DELIMITER: u8 = 2;
const OBU_FRAME_HEADER: u8 = 3;
const OBU_FRAME: u8 = 6;

/// 按 AV1 Low Overhead Bitstream Format 严格解析全部 OBU（与 macOS `rc-decode-vt::av1_obu` 同构）。
pub(crate) fn parse_av1_obus(input: &[u8], out: &mut Vec<ObuSpan>) -> Result<(), BitstreamError> {
    out.clear();
    if input.is_empty() {
        return Err(BitstreamError::Empty);
    }
    let mut pos = 0usize;
    while pos < input.len() {
        let raw_start = pos;
        let hdr = input[pos];
        pos += 1;
        if (hdr & 0x80) != 0 {
            return Err(BitstreamError::InvalidAv1Obu("obu_forbidden_bit 非零"));
        }
        let obu_type = (hdr >> 3) & 0x0f;
        let has_ext = (hdr & 0x04) != 0;
        let has_size = (hdr & 0x02) != 0;
        if has_ext {
            if pos >= input.len() {
                return Err(BitstreamError::InvalidAv1Obu("缺少扩展头字节"));
            }
            pos += 1;
        }
        if !has_size {
            return Err(BitstreamError::InvalidAv1Obu(
                "缺少 obu_has_size_field（macOS VT 拒绝无长度字段 OBU）",
            ));
        }
        let (size, leb_bytes) = read_leb128(&input[pos..])?;
        pos += leb_bytes;
        let payload_start = pos;
        let payload_end = payload_start
            .checked_add(size)
            .ok_or(BitstreamError::InvalidAv1Obu("OBU 长度溢出"))?;
        if payload_end > input.len() {
            return Err(BitstreamError::InvalidAv1Obu("OBU 载荷越界截断"));
        }
        out.push(ObuSpan {
            obu_type,
            raw: raw_start..payload_end,
            payload: payload_start..payload_end,
        });
        pos = payload_end;
    }
    Ok(())
}

fn read_leb128(buf: &[u8]) -> Result<(usize, usize), BitstreamError> {
    let mut value: u64 = 0;
    for (i, &byte) in buf.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7f) << (i * 7);
        if (byte & 0x80) == 0 {
            let v = usize::try_from(value)
                .map_err(|_| BitstreamError::InvalidAv1Obu("LEB128 超出 usize"))?;
            if value > u64::from(u32::MAX) {
                return Err(BitstreamError::InvalidAv1Obu("LEB128 超过 u32::MAX"));
            }
            return Ok((v, i + 1));
        }
    }
    Err(BitstreamError::InvalidAv1Obu("LEB128 截断或超过 8 字节"))
}

/// 严格校验单个访问单元（覆盖 M1/M4/M7），返回真实 `FrameKind`。
pub fn classify_frame_kind(codec: Codec, data: &[u8]) -> Result<FrameKind, BitstreamError> {
    let mut nals = Vec::with_capacity(8);
    let mut obus = Vec::with_capacity(6);
    classify_frame_kind_with_scratch(codec, data, &mut nals, &mut obus)
}

/// 校验访问单元合法性（与 [`classify_frame_kind`] 同源）。
pub fn validate_access_unit(codec: Codec, data: &[u8]) -> Result<FrameKind, BitstreamError> {
    classify_frame_kind(codec, data)
}

pub(crate) fn classify_frame_kind_with_scratch(
    codec: Codec,
    data: &[u8],
    nals: &mut Vec<(u8, Range<usize>)>,
    obus: &mut Vec<ObuSpan>,
) -> Result<FrameKind, BitstreamError> {
    match codec {
        Codec::H264 => {
            split_annexb_nals(Codec::H264, data, nals)?;
            let mut has_vcl = false;
            let mut is_idr = false;
            for &(t, _) in nals.iter() {
                if (1..=5).contains(&t) {
                    has_vcl = true;
                    if t == 5 {
                        is_idr = true;
                    }
                }
            }
            if !has_vcl {
                return Err(BitstreamError::NoDecodableFrame);
            }
            Ok(if is_idr { FrameKind::Idr } else { FrameKind::P })
        }
        Codec::Hevc => {
            split_annexb_nals(Codec::Hevc, data, nals)?;
            let mut has_vcl = false;
            let mut is_irap = false;
            for &(t, _) in nals.iter() {
                if t > 31 {
                    continue;
                }
                if t == 8 || t == 9 {
                    return Err(BitstreamError::HevcRaslLeadingFrame);
                }
                has_vcl = true;
                if (16..=21).contains(&t) {
                    is_irap = true;
                }
            }
            if !has_vcl {
                return Err(BitstreamError::NoDecodableFrame);
            }
            Ok(if is_irap {
                FrameKind::Idr
            } else {
                FrameKind::P
            })
        }
        Codec::Av1 => {
            parse_av1_obus(data, obus)?;
            let mut reduced_still = false;
            if let Some(seq) = obus.iter().find(|o| o.obu_type == OBU_SEQUENCE_HEADER) {
                let payload = &data[seq.payload.clone()];
                let (profile, rs) = parse_av1_seq_header_basics(payload).ok_or(
                    BitstreamError::InvalidAv1Obu("OBU_SEQUENCE_HEADER 语法非法"),
                )?;
                if profile > 2 {
                    return Err(BitstreamError::InvalidAv1Obu("seq_profile 非法"));
                }
                reduced_still = rs;
            }

            // 与 macOS `rc-decode-vt/src/av1_obu/mod.rs` 100% 同构：
            // 1) 关键帧语义由第一个帧 OBU 决定；
            // 2) 全 TU 禁止任何隐藏关键帧（show_frame=0），且至少含 1 个可见帧。
            let mut first_frame_is_key: Option<bool> = None;
            let mut has_visible_frame = false;
            for o in obus.iter() {
                if o.obu_type != OBU_FRAME && o.obu_type != OBU_FRAME_HEADER {
                    continue;
                }
                let payload = &data[o.payload.clone()];
                if payload.is_empty() {
                    return Err(BitstreamError::InvalidAv1Obu("帧 OBU 载荷为空"));
                }
                if reduced_still {
                    first_frame_is_key.get_or_insert(true);
                    has_visible_frame = true;
                    continue;
                }
                let mut br = BitReader::new(payload);
                let show_existing = br.bit().ok_or(BitstreamError::InvalidAv1Obu("帧头截断"))?;
                if show_existing != 0 {
                    first_frame_is_key.get_or_insert(false);
                    has_visible_frame = true;
                    continue;
                }
                let frame_type = br
                    .bits(2)
                    .ok_or(BitstreamError::InvalidAv1Obu("帧头 frame_type 截断"))?;
                let show_frame = br
                    .bit()
                    .ok_or(BitstreamError::InvalidAv1Obu("帧头 show_frame 截断"))?;
                if frame_type == 0 && show_frame == 0 {
                    return Err(BitstreamError::HiddenAv1Keyframe);
                }
                if show_frame == 1 {
                    has_visible_frame = true;
                }
                first_frame_is_key.get_or_insert(frame_type == 0 && show_frame == 1);
            }
            let is_key = first_frame_is_key.ok_or(BitstreamError::NoDecodableFrame)?;
            if !has_visible_frame {
                return Err(BitstreamError::NoDecodableFrame);
            }
            Ok(if is_key { FrameKind::Idr } else { FrameKind::P })
        }
    }
}

/// 参数集追踪结果（与 macOS `rc-decode-vt/src/params.rs` 1:1 对齐）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamSetEvent {
    /// 参数集状态健康（已缓存或沿用，无需修改码流）。
    Ok,
    /// IDR 缺失部分/全部参数集，已按规范顺序（`VPS→SPS→PPS` 或 `TD→SeqHdr`）补齐（M3 防线）。
    PrependedCachedToIdr,
    /// P 帧夹带了与当前会话不同的参数集：必须拦截丢弃并请求新 IDR（M2 防线）。
    PFrameChangedParams,
    /// IDR 携带了不完整的变更参数集（例如新 SPS 缺配套新 PPS）：绝不混拼旧缓存，丢弃并请求完整 IDR。
    IncompleteChangedParams,
    /// 首个 IDR 缺少完整参数集且尚无缓存，无法解码。
    InitialIdrMissingParams,
}

/// 跨帧参数集一致性追踪器（零堆分配热路径，仅参数集变动时更新缓存）。
#[derive(Debug, Clone)]
pub struct ParamSetTracker {
    codec: Codec,
    vps: Vec<u8>,
    sps: Vec<u8>,
    pps: Vec<u8>,
    av1_seq_raw: Vec<u8>,
    has_cached: bool,
}

impl ParamSetTracker {
    /// 创建指定 codec 的参数集追踪器。
    pub fn new(codec: Codec) -> Self {
        Self {
            codec,
            vps: Vec::new(),
            sps: Vec::new(),
            pps: Vec::new(),
            av1_seq_raw: Vec::new(),
            has_cached: false,
        }
    }

    /// 复位缓存（编码器 flush / 分辨率重建后调用）。
    pub fn reset(&mut self) {
        self.vps.clear();
        self.sps.clear();
        self.pps.clear();
        self.av1_seq_raw.clear();
        self.has_cached = false;
    }

    /// 是否已缓存至少一组完整参数集。
    pub fn has_cached(&self) -> bool {
        self.has_cached
    }

    /// 审查一帧已通过合法性检查的码流；必要时按规范顺序补齐（M3）或拦截非法变更（M2）。
    pub(crate) fn inspect_and_heal(
        &mut self,
        kind: FrameKind,
        data: &mut Vec<u8>,
        nals: &[(u8, Range<usize>)],
        obus: &[ObuSpan],
    ) -> ParamSetEvent {
        match self.codec {
            Codec::H264 => self.handle_h264(kind, data, nals),
            Codec::Hevc => self.handle_hevc(kind, data, nals),
            Codec::Av1 => self.handle_av1(kind, data, obus),
        }
    }

    /// 找 Annex-B 帧前导 AUD 之后的插入偏移（若无 AUD 则为 0）。
    fn annexb_param_insert_offset(nals: &[(u8, Range<usize>)], aud_nal_type: u8) -> usize {
        if let Some((first_type, range)) = nals.first() {
            if *first_type == aud_nal_type {
                return range.end;
            }
        }
        0
    }

    fn handle_h264(
        &mut self,
        kind: FrameKind,
        data: &mut Vec<u8>,
        nals: &[(u8, Range<usize>)],
    ) -> ParamSetEvent {
        let sps = nals
            .iter()
            .find(|(t, _)| *t == 7)
            .map(|(_, r)| (r.clone(), &data[r.clone()]));
        let pps = nals
            .iter()
            .find(|(t, _)| *t == 8)
            .map(|(_, r)| (r.clone(), &data[r.clone()]));

        if kind == FrameKind::P {
            let sps_changed =
                sps.is_some_and(|(_, s)| !self.has_cached || s != self.sps.as_slice());
            let pps_changed =
                pps.is_some_and(|(_, p)| !self.has_cached || p != self.pps.as_slice());
            return if sps_changed || pps_changed {
                ParamSetEvent::PFrameChangedParams
            } else {
                ParamSetEvent::Ok
            };
        }

        match (sps, pps) {
            (Some((_, s)), Some((_, p))) => {
                if !self.has_cached || s != self.sps.as_slice() || p != self.pps.as_slice() {
                    self.sps.clear();
                    self.sps.extend_from_slice(s);
                    self.pps.clear();
                    self.pps.extend_from_slice(p);
                    self.has_cached = true;
                }
                ParamSetEvent::Ok
            }
            (None, None) => {
                if !self.has_cached {
                    return ParamSetEvent::InitialIdrMissingParams;
                }
                let offset = Self::annexb_param_insert_offset(nals, H264_NAL_AUD);
                let mut prefix = Vec::with_capacity(8 + self.sps.len() + self.pps.len());
                prefix.extend_from_slice(&START_CODE_4);
                prefix.extend_from_slice(&self.sps);
                prefix.extend_from_slice(&START_CODE_4);
                prefix.extend_from_slice(&self.pps);
                insert_bytes_at(data, offset, &prefix);
                ParamSetEvent::PrependedCachedToIdr
            }
            (None, Some((_, p))) => {
                if !self.has_cached {
                    return ParamSetEvent::InitialIdrMissingParams;
                }
                // 合法部分更新（对齐 rc-decode-vt/src/params.rs:56-58）：保留当前 SPS，同步更新 PPS 缓存，
                // 并将缓存 SPS 插在当前 PPS 前面以保证 SPS → PPS → IDR 顺序。
                if p != self.pps.as_slice() {
                    let new_pps = p.to_vec();
                    self.pps = new_pps;
                }
                let offset = Self::annexb_param_insert_offset(nals, H264_NAL_AUD);
                let mut prefix = Vec::with_capacity(4 + self.sps.len());
                prefix.extend_from_slice(&START_CODE_4);
                prefix.extend_from_slice(&self.sps);
                insert_bytes_at(data, offset, &prefix);
                ParamSetEvent::PrependedCachedToIdr
            }
            (Some((sps_range, s)), None) => {
                if !self.has_cached {
                    return ParamSetEvent::InitialIdrMissingParams;
                }
                if s != self.sps.as_slice() {
                    // 变更了 SPS 却缺配套 PPS：绝不混拼旧 PPS（对齐 rc-decode-vt/src/params.rs:63）。
                    return ParamSetEvent::IncompleteChangedParams;
                }
                // SPS 未变、仅缺 PPS：把缓存 PPS 紧贴插在 SPS 之后，严格保持 SPS → PPS → IDR 顺序。
                let mut pps_chunk = Vec::with_capacity(4 + self.pps.len());
                pps_chunk.extend_from_slice(&START_CODE_4);
                pps_chunk.extend_from_slice(&self.pps);
                insert_bytes_at(data, sps_range.end, &pps_chunk);
                ParamSetEvent::PrependedCachedToIdr
            }
        }
    }

    fn handle_hevc(
        &mut self,
        kind: FrameKind,
        data: &mut Vec<u8>,
        nals: &[(u8, Range<usize>)],
    ) -> ParamSetEvent {
        let vps = nals
            .iter()
            .find(|(t, _)| *t == 32)
            .map(|(_, r)| (r.clone(), &data[r.clone()]));
        let sps = nals
            .iter()
            .find(|(t, _)| *t == 33)
            .map(|(_, r)| (r.clone(), &data[r.clone()]));
        let pps = nals
            .iter()
            .find(|(t, _)| *t == 34)
            .map(|(_, r)| (r.clone(), &data[r.clone()]));

        if kind == FrameKind::P {
            let v_chg = vps.is_some_and(|(_, v)| !self.has_cached || v != self.vps.as_slice());
            let s_chg = sps.is_some_and(|(_, s)| !self.has_cached || s != self.sps.as_slice());
            let p_chg = pps.is_some_and(|(_, p)| !self.has_cached || p != self.pps.as_slice());
            return if v_chg || s_chg || p_chg {
                ParamSetEvent::PFrameChangedParams
            } else {
                ParamSetEvent::Ok
            };
        }

        if let (Some((_, v)), Some((_, s)), Some((_, p))) = (&vps, &sps, &pps) {
            if !self.has_cached
                || *v != self.vps.as_slice()
                || *s != self.sps.as_slice()
                || *p != self.pps.as_slice()
            {
                let nv = v.to_vec();
                let ns = s.to_vec();
                let np = p.to_vec();
                self.vps = nv;
                self.sps = ns;
                self.pps = np;
                self.has_cached = true;
            }
            return ParamSetEvent::Ok;
        }

        if !self.has_cached {
            return ParamSetEvent::InitialIdrMissingParams;
        }

        let vps_same = vps.as_ref().is_none_or(|(_, v)| *v == self.vps.as_slice());
        let sps_same = sps.as_ref().is_none_or(|(_, s)| *s == self.sps.as_slice());
        let pps_same = pps.as_ref().is_none_or(|(_, p)| *p == self.pps.as_slice());

        // 对齐 rc-decode-vt/src/params.rs:110-128 允许的部分更新集合：
        // 1) 出现的全部与缓存一致（纯缺项）；
        // 2) VPS/SPS 未变、仅 PPS 变更；
        // 3) 省略不变 VPS、同时提供新 SPS+PPS。
        // 其余变更但不完整组合（如新 VPS 缺 SPS/PPS、新 SPS 缺 PPS）一律拒绝，绝不混拼旧缓存。
        let allowed_partial = (vps_same && sps_same && pps_same)
            || (vps_same && sps_same && pps.is_some())
            || (vps.is_none() && sps.is_some() && pps.is_some());
        if !allowed_partial {
            return ParamSetEvent::IncompleteChangedParams;
        }

        // 先更新缓存中的新参数集（借用 data 之前先拷贝出来）
        if let Some((_, s)) = &sps {
            if *s != self.sps.as_slice() {
                self.sps = s.to_vec();
            }
        }
        if let Some((_, p)) = &pps {
            if *p != self.pps.as_slice() {
                self.pps = p.to_vec();
            }
        }

        // 严格按 VPS → SPS → PPS 顺序插补缺失项：
        // 策略：将「本帧已带参数集 + 缺失缓存参数集」在第一个参数集（或 AUD 之后）处规范化，
        // 为保持实现简洁且零逆序风险，按已知范围逆序插入缺失项。
        let aud_end = Self::annexb_param_insert_offset(nals, HEVC_NAL_AUD);
        match (
            vps.as_ref().map(|(r, _)| r.clone()),
            sps.as_ref().map(|(r, _)| r.clone()),
            pps.as_ref().map(|(r, _)| r.clone()),
        ) {
            (None, None, None) => {
                let mut chunk =
                    Vec::with_capacity(12 + self.vps.len() + self.sps.len() + self.pps.len());
                chunk.extend_from_slice(&START_CODE_4);
                chunk.extend_from_slice(&self.vps);
                chunk.extend_from_slice(&START_CODE_4);
                chunk.extend_from_slice(&self.sps);
                chunk.extend_from_slice(&START_CODE_4);
                chunk.extend_from_slice(&self.pps);
                insert_bytes_at(data, aud_end, &chunk);
            }
            (None, Some(_), Some(_)) => {
                let mut chunk = Vec::with_capacity(4 + self.vps.len());
                chunk.extend_from_slice(&START_CODE_4);
                chunk.extend_from_slice(&self.vps);
                insert_bytes_at(data, aud_end, &chunk);
            }
            (None, None, Some(_)) => {
                let mut chunk = Vec::with_capacity(8 + self.vps.len() + self.sps.len());
                chunk.extend_from_slice(&START_CODE_4);
                chunk.extend_from_slice(&self.vps);
                chunk.extend_from_slice(&START_CODE_4);
                chunk.extend_from_slice(&self.sps);
                insert_bytes_at(data, aud_end, &chunk);
            }
            (None, Some(sps_r), None) => {
                // 先在后位插 PPS，再在前位插 VPS，索引不互相偏移。
                let mut pps_chunk = Vec::with_capacity(4 + self.pps.len());
                pps_chunk.extend_from_slice(&START_CODE_4);
                pps_chunk.extend_from_slice(&self.pps);
                insert_bytes_at(data, sps_r.end, &pps_chunk);

                let mut vps_chunk = Vec::with_capacity(4 + self.vps.len());
                vps_chunk.extend_from_slice(&START_CODE_4);
                vps_chunk.extend_from_slice(&self.vps);
                insert_bytes_at(data, aud_end, &vps_chunk);
            }
            (Some(vps_r), None, None) => {
                let mut chunk = Vec::with_capacity(8 + self.sps.len() + self.pps.len());
                chunk.extend_from_slice(&START_CODE_4);
                chunk.extend_from_slice(&self.sps);
                chunk.extend_from_slice(&START_CODE_4);
                chunk.extend_from_slice(&self.pps);
                insert_bytes_at(data, vps_r.end, &chunk);
            }
            (Some(vps_r), None, Some(_)) => {
                let mut chunk = Vec::with_capacity(4 + self.sps.len());
                chunk.extend_from_slice(&START_CODE_4);
                chunk.extend_from_slice(&self.sps);
                insert_bytes_at(data, vps_r.end, &chunk);
            }
            (Some(_), Some(sps_r), None) => {
                let mut chunk = Vec::with_capacity(4 + self.pps.len());
                chunk.extend_from_slice(&START_CODE_4);
                chunk.extend_from_slice(&self.pps);
                insert_bytes_at(data, sps_r.end, &chunk);
            }
            (Some(_), Some(_), Some(_)) => unreachable!(),
        }
        ParamSetEvent::PrependedCachedToIdr
    }

    fn handle_av1(
        &mut self,
        kind: FrameKind,
        data: &mut Vec<u8>,
        obus: &[ObuSpan],
    ) -> ParamSetEvent {
        let seq_raw = obus
            .iter()
            .find(|o| o.obu_type == OBU_SEQUENCE_HEADER)
            .map(|o| &data[o.raw.clone()]);
        if kind == FrameKind::P {
            let changed =
                seq_raw.is_some_and(|s| !self.has_cached || s != self.av1_seq_raw.as_slice());
            return if changed {
                ParamSetEvent::PFrameChangedParams
            } else {
                ParamSetEvent::Ok
            };
        }
        if let Some(raw) = seq_raw {
            if !self.has_cached || raw != self.av1_seq_raw.as_slice() {
                self.av1_seq_raw.clear();
                self.av1_seq_raw.extend_from_slice(raw);
                self.has_cached = true;
            }
            ParamSetEvent::Ok
        } else if self.has_cached {
            // 遵守 AV1 §7.5：若首条 OBU 是 Temporal Delimiter (2)，插在其后而非其前。
            let insert_at = obus
                .first()
                .filter(|o| o.obu_type == OBU_TEMPORAL_DELIMITER)
                .map_or(0, |o| o.raw.end);
            let prefix = self.av1_seq_raw.clone();
            insert_bytes_at(data, insert_at, &prefix);
            ParamSetEvent::PrependedCachedToIdr
        } else {
            ParamSetEvent::InitialIdrMissingParams
        }
    }
}

fn insert_bytes_at(target: &mut Vec<u8>, offset: usize, chunk: &[u8]) {
    if chunk.is_empty() {
        return;
    }
    let pos = offset.min(target.len());
    let old_len = target.len();
    target.resize(old_len + chunk.len(), 0);
    target.copy_within(pos..old_len, pos + chunk.len());
    target[pos..pos + chunk.len()].copy_from_slice(chunk);
}

/// 从 H.264 SPS NAL（含 1 字节 NAL 头）解析裁剪后的有效显示分辨率（M6 校验：1080 而非 1088）。
pub fn parse_h264_sps_dimensions(sps_nal: &[u8]) -> Option<(u32, u32)> {
    if sps_nal.len() < 4 || (sps_nal[0] & 0x1f) != 7 {
        return None;
    }
    let rbsp = remove_epb(&sps_nal[1..]);
    let mut br = BitReader::new(&rbsp);
    let profile_idc = br.bits(8)?;
    let _constraint_and_reserved = br.bits(8)?;
    let _level_idc = br.bits(8)?;
    let _sps_id = br.ue()?;

    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane = false;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = br.ue()?;
        if chroma_format_idc == 3 {
            separate_colour_plane = br.bit()? != 0;
        }
        let _bit_depth_luma = br.ue()?;
        let _bit_depth_chroma = br.ue()?;
        let _qpprime = br.bit()?;
        if br.bit()? != 0 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if br.bit()? != 0 {
                    skip_h264_scaling_list(&mut br, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    let _log2_max_frame_num = br.ue()?;
    let poc_type = br.ue()?;
    if poc_type == 0 {
        let _ = br.ue()?;
    } else if poc_type == 1 {
        let _ = br.bit()?;
        let _ = br.se()?;
        let _ = br.se()?;
        let n = br.ue()?;
        for _ in 0..n {
            let _ = br.se()?;
        }
    }
    let _max_num_ref_frames = br.ue()?;
    let _gaps = br.bit()?;
    let pic_width_in_mbs_minus1 = br.ue()?;
    let pic_height_in_map_units_minus1 = br.ue()?;
    let frame_mbs_only_flag = br.bit()?;
    if frame_mbs_only_flag == 0 {
        let _ = br.bit()?;
    }
    let _direct_8x8 = br.bit()?;
    let cropping = br.bit()? != 0;
    let (crop_l, crop_r, crop_t, crop_b) = if cropping {
        (br.ue()?, br.ue()?, br.ue()?, br.ue()?)
    } else {
        (0, 0, 0, 0)
    };

    let raw_w = pic_width_in_mbs_minus1.checked_add(1)?.checked_mul(16)?;
    let raw_h = pic_height_in_map_units_minus1
        .checked_add(1)?
        .checked_mul(16)?
        .checked_mul(2 - frame_mbs_only_flag)?;

    let (sub_x, sub_y) = if separate_colour_plane || chroma_format_idc == 0 {
        (1u32, 1u32)
    } else if chroma_format_idc == 1 {
        (2, 2)
    } else if chroma_format_idc == 2 {
        (2, 1)
    } else {
        (1, 1)
    };
    let crop_unit_x = sub_x;
    let crop_unit_y = sub_y * (2 - frame_mbs_only_flag);

    let w = raw_w.checked_sub(crop_l.checked_add(crop_r)?.checked_mul(crop_unit_x)?)?;
    let h = raw_h.checked_sub(crop_t.checked_add(crop_b)?.checked_mul(crop_unit_y)?)?;
    (w > 0 && h > 0).then_some((w, h))
}

fn skip_h264_scaling_list(br: &mut BitReader<'_>, size: usize) -> Option<()> {
    let mut last_scale: i32 = 8;
    let mut next_scale: i32 = 8;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = br.se()?;
            next_scale = last_scale.wrapping_add(delta).rem_euclid(256);
        }
        last_scale = if next_scale == 0 {
            last_scale
        } else {
            next_scale
        };
    }
    Some(())
}

/// 从 AV1 `OBU_SEQUENCE_HEADER` 载荷解析 `(max_frame_width, max_frame_height)`（M6 校验，
/// 对齐 AV1 §5.5.1 与 macOS `rc-decode-vt/src/av1_obu`）。
pub fn parse_av1_seq_dimensions(seq_payload: &[u8]) -> Option<(u32, u32)> {
    let mut br = BitReader::new(seq_payload);
    let seq_profile = br.bits(3)?;
    if seq_profile > 2 {
        return None;
    }
    let _still_picture = br.bit()?;
    let reduced_still = br.bit()? != 0;
    if reduced_still {
        // AV1 §5.5.1: reduced_still_picture_header == 1 时紧跟 5-bit seq_level_idx[0]。
        br.skip(5)?;
    } else {
        let timing_info_present = br.bit()? != 0;
        let mut decoder_model_info_present = false;
        let mut buffer_delay_length = 0usize;
        if timing_info_present {
            br.skip(64)?; // num_units_in_display_tick + time_scale
            if br.bit()? != 0 {
                let _ = br.uvlc()?;
            }
            decoder_model_info_present = br.bit()? != 0;
            if decoder_model_info_present {
                buffer_delay_length = (br.bits(5)? as usize) + 1;
                br.skip(32 + 5 + 5)?;
            }
        }
        let initial_display_delay_present = br.bit()? != 0;
        let op_cnt_minus1 = br.bits(5)?;
        for _ in 0..=op_cnt_minus1 {
            br.skip(12)?; // operating_point_idc
            let seq_level_idx = br.bits(5)?;
            if seq_level_idx > 7 {
                let _ = br.bit()?;
            }
            if decoder_model_info_present && br.bit()? != 0 {
                br.skip(buffer_delay_length * 2 + 1)?;
            }
            if initial_display_delay_present && br.bit()? != 0 {
                br.skip(4)?;
            }
        }
    }
    let w_bits = br.bits(4)? + 1;
    let h_bits = br.bits(4)? + 1;
    let max_w = br.bits(w_bits as usize)?.checked_add(1)?;
    let max_h = br.bits(h_bits as usize)?.checked_add(1)?;
    Some((max_w, max_h))
}

fn parse_av1_seq_header_basics(seq_payload: &[u8]) -> Option<(u32, bool)> {
    let mut br = BitReader::new(seq_payload);
    let profile = br.bits(3)?;
    let _still = br.bit()?;
    let reduced_still = br.bit()? != 0;
    Some((profile, reduced_still))
}

/// 片类型计数（用于闭合 GOP 核对）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SliceCounts {
    /// 帧内片（I/SI）。
    pub intra: u32,
    /// 前向预测片（P/SP）。
    pub inter: u32,
    /// 双向预测片（B，闭合零延迟流必须为 0）。
    pub bi: u32,
}

impl SliceCounts {
    fn add(&mut self, other: Self) {
        self.intra += other.intra;
        self.inter += other.inter;
        self.bi += other.bi;
    }
}

/// 随机接入点种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RandomAccess {
    /// 普通帧。
    None,
    /// 闭合随机接入点（H.264 IDR / HEVC IDR & BLA / AV1 显示关键帧）。
    Closed,
    /// HEVC CRA（Open-GOP）。
    Clean,
}

/// 单帧图片构成摘要。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Picture {
    /// 随机接入点种类。
    pub access: RandomAccess,
    /// 片类型计数。
    pub slices: SliceCounts,
    /// HEVC RADL/RASL 前导图像片计数。
    pub leading_slices: u32,
    /// 是否包含 AV1 隐藏关键帧（`show_frame == 0`）。
    pub hidden_keyframe: bool,
}

/// 一段码流的闭合 GOP 核对汇总。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GopSummary {
    /// 有效解析帧数。
    pub frames: u32,
    /// 不可读帧数。
    pub unreadable: u32,
    /// 闭合关键帧数。
    pub closed_keyframes: u32,
    /// HEVC CRA 帧数（闭合零延迟流必须为 0）。
    pub clean_keyframes: u32,
    /// 总片统计。
    pub slices: SliceCounts,
    /// 前导图像片总数。
    pub leading_slices: u32,
    /// 隐藏关键帧总数。
    pub hidden_keyframes: u32,
}

impl GopSummary {
    /// 是否满足零延迟闭合 GOP 红线：至少 1 帧、零不可读、零 B 片、零 CRA、零前导片、零隐藏关键帧。
    pub fn is_closed(&self) -> bool {
        self.frames > 0
            && self.unreadable == 0
            && self.slices.bi == 0
            && self.clean_keyframes == 0
            && self.leading_slices == 0
            && self.hidden_keyframes == 0
    }
}

#[derive(Debug, Clone, Copy)]
struct HevcPpsInfo {
    id: u32,
    sps_id: u32,
    dependent_slice_segments: bool,
    extra_slice_header_bits: u32,
}

#[derive(Debug, Clone, Copy)]
struct HevcSpsInfo {
    id: u32,
    display_width: u32,
    display_height: u32,
    zero_reorder: bool,
}

/// 解析 HEVC SPS NAL（不含起始码，首 2 字节为 NAL header）提取 `sps_id`、conformance window 裁边显示尺寸与零重排标志。
///
/// 依据 ISO/IEC 23008-2 §7.3.2.2.1：当所有子层 `sps_max_num_reorder_pics[i] == 0` 时，
/// Intel Gen12+ HEVC VDENC 产出的 `slice_type == 0` 属于零重排低延迟 GPB（L0/L1 仅参考过去帧），
/// 可经 Apple VideoToolbox 0 缓冲直解。
fn parse_hevc_sps_info(nal: &[u8]) -> Option<HevcSpsInfo> {
    if nal.len() < 16 {
        return None;
    }
    let rbsp = remove_epb(&nal[2..]);
    let mut br = BitReader::new(&rbsp);
    let _vps_id = br.bits(4)?;
    let max_sub_layers_minus1 = br.bits(3)? as usize;
    if max_sub_layers_minus1 > 6 {
        return None;
    }
    let _temporal_id_nesting = br.bit()?;

    // profile_tier_level(1, max_sub_layers_minus1)
    br.skip(96)?;
    let mut sub_profile = [false; 6];
    let mut sub_level = [false; 6];
    for i in 0..max_sub_layers_minus1 {
        sub_profile[i] = br.bit()? != 0;
        sub_level[i] = br.bit()? != 0;
    }
    if max_sub_layers_minus1 > 0 {
        br.skip((8 - max_sub_layers_minus1) * 2)?;
    }
    for i in 0..max_sub_layers_minus1 {
        if sub_profile[i] {
            br.skip(88)?;
        }
        if sub_level[i] {
            br.skip(8)?;
        }
    }

    let id = br.ue()?;
    let chroma_format_idc = br.ue()?;
    if chroma_format_idc == 3 {
        let _separate_colour_plane = br.bit()?;
    }
    let pic_w = br.ue()?;
    let pic_h = br.ue()?;
    let (crop_l, crop_r, crop_t, crop_b) = if br.bit()? != 0 {
        (br.ue()?, br.ue()?, br.ue()?, br.ue()?)
    } else {
        (0, 0, 0, 0)
    };
    let sub_w = if chroma_format_idc == 1 || chroma_format_idc == 2 {
        2
    } else {
        1
    };
    let sub_h = if chroma_format_idc == 1 { 2 } else { 1 };
    let display_width = pic_w.checked_sub(sub_w * crop_l.checked_add(crop_r)?)?;
    let display_height = pic_h.checked_sub(sub_h * crop_t.checked_add(crop_b)?)?;
    if display_width == 0 || display_height == 0 {
        return None;
    }

    let _bit_depth_luma_minus8 = br.ue()?;
    let _bit_depth_chroma_minus8 = br.ue()?;
    let _log2_max_poc_lsb_minus4 = br.ue()?;
    let sub_layer_ordering_present = br.bit()? != 0;
    let start_layer = if sub_layer_ordering_present {
        0
    } else {
        max_sub_layers_minus1
    };
    let mut zero_reorder = true;
    for _ in start_layer..=max_sub_layers_minus1 {
        let _max_dec_pic_buffering_minus1 = br.ue()?;
        let max_num_reorder_pics = br.ue()?;
        let _max_latency_increase_plus1 = br.ue()?;
        if max_num_reorder_pics != 0 {
            zero_reorder = false;
        }
    }

    Some(HevcSpsInfo {
        id,
        display_width,
        display_height,
        zero_reorder,
    })
}

/// 从完整编码访问单元（Annex-B 或 AV1 OBU）中提取参数集声明的裁边显示尺寸 `(width, height)`。
///
/// - H.264：定位 SPS（NAL type 7）并按 `frame_cropping_flag` 精确解析显示宽高（检出 1088 vs 1080 绿边）；
/// - HEVC：定位 SPS（NAL type 33）并按 `conformance_window_flag` 精确解析显示宽高；
/// - AV1：定位 `OBU_SEQUENCE_HEADER (1)` 并解析 `max_frame_width / max_frame_height`；
/// - 不含参数集的 P 帧返回 `None`。
pub fn extract_access_unit_dimensions(codec: Codec, data: &[u8]) -> Option<(u32, u32)> {
    match codec {
        Codec::H264 => {
            let mut nals = Vec::with_capacity(8);
            split_annexb_nals(Codec::H264, data, &mut nals).ok()?;
            for (nal_type, range) in nals {
                if nal_type == 7 {
                    return parse_h264_sps_dimensions(&data[range]);
                }
            }
            None
        }
        Codec::Hevc => {
            let mut nals = Vec::with_capacity(8);
            split_annexb_nals(Codec::Hevc, data, &mut nals).ok()?;
            for (nal_type, range) in nals {
                if nal_type == 33 {
                    let info = parse_hevc_sps_info(&data[range])?;
                    return Some((info.display_width, info.display_height));
                }
            }
            None
        }
        Codec::Av1 => {
            let mut obus = Vec::with_capacity(6);
            parse_av1_obus(data, &mut obus).ok()?;
            for obu in obus {
                if obu.obu_type == 1 {
                    return parse_av1_seq_dimensions(&data[obu.payload]);
                }
            }
            None
        }
    }
}

/// 跨帧闭合 GOP 核对器（能力探测与自检使用）。
#[derive(Debug, Clone)]
pub struct GopInspector {
    codec: Codec,
    hevc_sps: Vec<HevcSpsInfo>,
    hevc_pps: Vec<HevcPpsInfo>,
    summary: GopSummary,
}

impl GopInspector {
    /// 构造核对器。
    pub fn new(codec: Codec) -> Self {
        Self {
            codec,
            hevc_sps: Vec::new(),
            hevc_pps: Vec::new(),
            summary: GopSummary::default(),
        }
    }

    /// 喂入单个访问单元并更新汇总。
    pub fn feed(&mut self, data: &[u8]) -> Option<Picture> {
        let pic = match self.codec {
            Codec::H264 => inspect_h264_picture(data),
            Codec::Hevc => self.inspect_hevc_picture(data),
            Codec::Av1 => inspect_av1_picture(data),
        };
        match pic {
            Some(p) => {
                self.summary.frames += 1;
                match p.access {
                    RandomAccess::Closed => self.summary.closed_keyframes += 1,
                    RandomAccess::Clean => self.summary.clean_keyframes += 1,
                    RandomAccess::None => {}
                }
                self.summary.slices.add(p.slices);
                self.summary.leading_slices += p.leading_slices;
                self.summary.hidden_keyframes += u32::from(p.hidden_keyframe);
                Some(p)
            }
            None => {
                self.summary.unreadable += 1;
                None
            }
        }
    }

    /// 当前累计汇总。
    pub fn summary(&self) -> GopSummary {
        self.summary
    }

    fn inspect_hevc_picture(&mut self, data: &[u8]) -> Option<Picture> {
        let mut nals = Vec::with_capacity(8);
        split_annexb_nals(Codec::Hevc, data, &mut nals).ok()?;
        for (t, r) in &nals {
            if *t == 33 {
                if let Some(info) = parse_hevc_sps_info(&data[r.clone()]) {
                    self.hevc_sps.retain(|s| s.id != info.id);
                    self.hevc_sps.push(info);
                }
                continue;
            }
            if *t != 34 {
                continue;
            }
            let rbsp = remove_epb(&data[r.start + 2..r.end]);
            let mut br = BitReader::new(&rbsp);
            let id = br.ue()?;
            let sps_id = br.ue()?;
            let dependent_slice_segments = br.bit()? != 0;
            let _output_flag_present = br.bit()?;
            let extra_slice_header_bits = br.bits(3)?;
            self.hevc_pps.retain(|p| p.id != id);
            self.hevc_pps.push(HevcPpsInfo {
                id,
                sps_id,
                dependent_slice_segments,
                extra_slice_header_bits,
            });
        }

        let mut leading = 0u32;
        let mut access = RandomAccess::None;
        let mut slices = SliceCounts::default();
        let mut has_vcl = false;
        for (t, r) in nals {
            if t > 31 {
                continue;
            }
            has_vcl = true;
            if (6..=9).contains(&t) {
                leading += 1;
            }
            if (16..=20).contains(&t) {
                access = RandomAccess::Closed;
            } else if t == 21 {
                access = RandomAccess::Clean;
            }

            // 解析 HEVC 独立片段头的 slice_type（ISO/IEC 23008-2 §7.3.6.1）
            let rbsp = remove_epb(&data[r.start + 2..r.end]);
            let mut br = BitReader::new(&rbsp);
            let first_slice = br.bit()?;
            if (16..=23).contains(&t) {
                let _no_output_of_prior_pics = br.bit()?;
            }
            let pps_id = br.ue()?;
            if let Some(pps) = self.hevc_pps.iter().find(|p| p.id == pps_id) {
                // 非首片段需要先跳 slice_segment_address，仅首片段无条件解析 slice_type
                let dependent = first_slice == 0;
                if !dependent {
                    if pps.extra_slice_header_bits > 0 {
                        br.skip(pps.extra_slice_header_bits as usize)?;
                    }
                    let slice_type = br.ue()?;
                    match slice_type {
                        0 => {
                            // 仅当引用 SPS 显式声明 `sps_max_num_reorder_pics == 0` 且非前导片时，
                            // 视作零重排低延迟 GPB 帧间片（如 Intel Gen12+ HEVC VDENC）；否则按重排 B 片拦截。
                            let zero_reorder = self
                                .hevc_sps
                                .iter()
                                .find(|s| s.id == pps.sps_id)
                                .is_some_and(|s| s.zero_reorder);
                            if zero_reorder && !(6..=9).contains(&t) {
                                slices.inter += 1;
                            } else {
                                slices.bi += 1;
                            }
                        }
                        1 => slices.inter += 1,
                        2 => slices.intra += 1,
                        _ => return None,
                    }
                    let _ = pps.dependent_slice_segments;
                }
            } else if (16..=21).contains(&t) {
                slices.intra += 1;
            } else {
                slices.inter += 1;
            }
        }
        if !has_vcl {
            return None;
        }
        Some(Picture {
            access,
            slices,
            leading_slices: leading,
            hidden_keyframe: false,
        })
    }
}

fn inspect_h264_picture(data: &[u8]) -> Option<Picture> {
    let mut nals = Vec::with_capacity(6);
    split_annexb_nals(Codec::H264, data, &mut nals).ok()?;
    let mut slices = SliceCounts::default();
    let mut access = RandomAccess::None;
    let mut has_vcl = false;
    for (t, r) in nals {
        if !(1..=5).contains(&t) {
            continue;
        }
        has_vcl = true;
        if t == 5 {
            access = RandomAccess::Closed;
        }
        let rbsp = remove_epb(&data[r.start + 1..r.end]);
        let mut br = BitReader::new(&rbsp);
        let _first_mb = br.ue()?;
        let slice_type = br.ue()? % 5;
        match slice_type {
            2 | 4 => slices.intra += 1,
            0 | 3 => slices.inter += 1,
            1 => slices.bi += 1,
            _ => return None,
        }
    }
    has_vcl.then_some(Picture {
        access,
        slices,
        leading_slices: 0,
        hidden_keyframe: false,
    })
}

fn inspect_av1_picture(data: &[u8]) -> Option<Picture> {
    let mut obus = Vec::with_capacity(6);
    parse_av1_obus(data, &mut obus).ok()?;
    let reduced_still = if let Some(seq) = obus.iter().find(|o| o.obu_type == OBU_SEQUENCE_HEADER) {
        let (profile, rs) = parse_av1_seq_header_basics(&data[seq.payload.clone()])?;
        if profile > 2 {
            return None;
        }
        rs
    } else {
        false
    };

    let mut has_frame = false;
    let mut access = RandomAccess::None;
    let mut slices = SliceCounts::default();
    let mut hidden_keyframe = false;
    for o in obus {
        if o.obu_type != OBU_FRAME && o.obu_type != OBU_FRAME_HEADER {
            continue;
        }
        let payload = &data[o.payload];
        if payload.is_empty() {
            return None;
        }
        has_frame = true;
        if reduced_still {
            access = RandomAccess::Closed;
            slices.intra += 1;
            continue;
        }
        let mut br = BitReader::new(payload);
        if br.bit()? != 0 {
            slices.inter += 1;
            continue;
        }
        let frame_type = br.bits(2)?;
        let show_frame = br.bit()?;
        if frame_type == 0 && show_frame == 0 {
            hidden_keyframe = true;
            slices.intra += 1;
        } else if frame_type == 0 && show_frame == 1 {
            access = RandomAccess::Closed;
            slices.intra += 1;
        } else if frame_type == 2 {
            slices.intra += 1;
        } else {
            slices.inter += 1;
        }
    }
    has_frame.then_some(Picture {
        access,
        slices,
        leading_slices: 0,
        hidden_keyframe,
    })
}

fn remove_epb(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    let mut zeros = 0u32;
    for &b in src {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(b);
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

struct BitReader<'a> {
    buf: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, bit_pos: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        let b = *self.buf.get(byte_idx)?;
        self.bit_pos += 1;
        Some(u32::from((b >> bit_idx) & 1))
    }

    fn bits(&mut self, n: usize) -> Option<u32> {
        if n > 32 {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..n {
            val = (val << 1) | self.bit()?;
        }
        Some(val)
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        let end = self.bit_pos.checked_add(n)?;
        if end > self.buf.len().saturating_mul(8) {
            return None;
        }
        self.bit_pos = end;
        Some(())
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let suffix = self.bits(zeros)?;
        (1u32 << zeros).checked_sub(1)?.checked_add(suffix)
    }

    fn se(&mut self) -> Option<i32> {
        let code = self.ue()?;
        let mag = code.div_ceil(2) as i32;
        Some(if code % 2 == 1 { mag } else { -mag })
    }

    fn uvlc(&mut self) -> Option<u32> {
        self.ue()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_param_tracker_preserves_order_updates_cache_and_rejects_partial_sps_change() {
        let mut tracker = ParamSetTracker::new(Codec::H264);
        let mut nals = Vec::new();
        let mut obus = Vec::new();

        // 1. 首帧带完整 SPS/PPS 的 IDR
        let mut idr1 = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, // SPS v1
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80, // PPS v1
            0, 0, 0, 1, 0x65, 0x88, 0x84, // IDR
        ];
        let k1 = classify_frame_kind_with_scratch(Codec::H264, &idr1, &mut nals, &mut obus)
            .expect("idr1");
        assert_eq!(k1, FrameKind::Idr);
        assert_eq!(
            tracker.inspect_and_heal(k1, &mut idr1, &nals, &obus),
            ParamSetEvent::Ok
        );

        // 2. IDR 仅含变更 PPS（缺 SPS）→ 补旧 SPS 且更新 PPS 缓存，顺序仍为 SPS → PPS → IDR
        let mut idr_new_pps = vec![
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x99, // PPS v2
            0, 0, 0, 1, 0x65, 0x88, 0x84,
        ];
        let k2 = classify_frame_kind_with_scratch(Codec::H264, &idr_new_pps, &mut nals, &mut obus)
            .expect("idr2");
        assert_eq!(
            tracker.inspect_and_heal(k2, &mut idr_new_pps, &nals, &obus),
            ParamSetEvent::PrependedCachedToIdr
        );
        split_annexb_nals(Codec::H264, &idr_new_pps, &mut nals).expect("healed");
        assert_eq!(nals.len(), 3);
        assert_eq!((nals[0].0, nals[1].0, nals[2].0), (7, 8, 5));
        assert_eq!(&idr_new_pps[nals[1].1.clone()], &[0x68, 0xEE, 0x3C, 0x99]);

        // 3. 随后 P 帧携带 PPS v2（已更新进缓存）应放行 Ok
        let mut p_v2 = vec![0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x99, 0, 0, 0, 1, 0x41, 0x9A];
        let kp =
            classify_frame_kind_with_scratch(Codec::H264, &p_v2, &mut nals, &mut obus).expect("p");
        assert_eq!(
            tracker.inspect_and_heal(kp, &mut p_v2, &nals, &obus),
            ParamSetEvent::Ok
        );

        // 4. IDR 含不变 SPS 缺 PPS → PPS 紧跟 SPS 之后（绝不逆序成 PPS→SPS→IDR）
        let mut idr_only_sps = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, // SPS v1
            0, 0, 0, 1, 0x65, 0x88, 0x84,
        ];
        let k3 = classify_frame_kind_with_scratch(Codec::H264, &idr_only_sps, &mut nals, &mut obus)
            .expect("idr3");
        assert_eq!(
            tracker.inspect_and_heal(k3, &mut idr_only_sps, &nals, &obus),
            ParamSetEvent::PrependedCachedToIdr
        );
        split_annexb_nals(Codec::H264, &idr_only_sps, &mut nals).expect("ordered");
        assert_eq!((nals[0].0, nals[1].0, nals[2].0), (7, 8, 5));

        // 5. IDR 含变更 SPS 却缺配套 PPS → 拒绝（绝不混拼旧 PPS）
        let mut idr_changed_sps = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x33, // 新 SPS v2
            0, 0, 0, 1, 0x65, 0x88, 0x84,
        ];
        let k4 =
            classify_frame_kind_with_scratch(Codec::H264, &idr_changed_sps, &mut nals, &mut obus)
                .expect("idr4");
        assert_eq!(
            tracker.inspect_and_heal(k4, &mut idr_changed_sps, &nals, &obus),
            ParamSetEvent::IncompleteChangedParams
        );
    }

    #[test]
    fn av1_td_insert_order_and_multi_frame_tu_match_macos_vt() {
        // AV1 首个帧是隐藏 P (show_existing=0, frame_type=1, show_frame=0 => 0b0_01_0_0000 = 0x20),
        // 第二个帧是可见 KEY (0x10) → 与 macOS 一致判为 P（非 Idr），不产生错标。
        let multi_tu = [0x32u8, 0x02, 0x20, 0x00, 0x32u8, 0x02, 0x10, 0x00];
        assert_eq!(classify_frame_kind(Codec::Av1, &multi_tu), Ok(FrameKind::P));

        // 纯隐藏 P 帧 TU → 无可见帧拒绝
        let hidden_p_only = [0x32u8, 0x02, 0x20, 0x00];
        assert_eq!(
            classify_frame_kind(Codec::Av1, &hidden_p_only),
            Err(BitstreamError::NoDecodableFrame)
        );

        // AV1 TD (type=2, has_size=1, size=0 -> [0x12, 0x00]) 后插 SeqHdr，不破 TD 边界
        let mut tracker = ParamSetTracker::new(Codec::Av1);
        let mut nals = Vec::new();
        let mut obus = Vec::new();
        // SeqHdr: type=1, has_size=1 => 0x0A, size=2, profile=0, still=0, reduced=0 => 0x00, 0x00
        let mut key1 = vec![0x12, 0x00, 0x0A, 0x02, 0x00, 0x00, 0x32, 0x02, 0x10, 0x00];
        let k1 = classify_frame_kind_with_scratch(Codec::Av1, &key1, &mut nals, &mut obus)
            .expect("av1 key1");
        assert_eq!(k1, FrameKind::Idr);
        assert_eq!(
            tracker.inspect_and_heal(k1, &mut key1, &nals, &obus),
            ParamSetEvent::Ok
        );

        // 第二个 KEY 帧只有 TD + Frame，补齐后顺序必须为 TD → SeqHdr → Frame
        let mut key2 = vec![0x12, 0x00, 0x32, 0x02, 0x10, 0x00];
        let k2 = classify_frame_kind_with_scratch(Codec::Av1, &key2, &mut nals, &mut obus)
            .expect("av1 key2");
        assert_eq!(
            tracker.inspect_and_heal(k2, &mut key2, &nals, &obus),
            ParamSetEvent::PrependedCachedToIdr
        );
        parse_av1_obus(&key2, &mut obus).expect("healed av1");
        assert_eq!(
            obus.iter().map(|o| o.obu_type).collect::<Vec<_>>(),
            vec![OBU_TEMPORAL_DELIMITER, OBU_SEQUENCE_HEADER, OBU_FRAME]
        );
    }

    #[test]
    fn av1_reduced_still_dimensions_skips_seq_level_idx_5bits() {
        // profile=0(3b), still=1(1b), reduced_still=1(1b), seq_level_idx=4(5b),
        // w_bits_minus1=10 (11b, 4b), h_bits_minus1=10 (11b, 4b), max_w-1=1919(11b), max_h-1=1079(11b)
        // 位串：000 1 1 00100 1010 1010 11101111111 10000110111 00000000
        let bits: u64 = (0b00_0110_0100_1010_1010_u64 << 22) | (1919u64 << 11) | 1079u64;
        let bytes = [
            ((bits >> 32) & 0xff) as u8,
            ((bits >> 24) & 0xff) as u8,
            ((bits >> 16) & 0xff) as u8,
            ((bits >> 8) & 0xff) as u8,
            (bits & 0xff) as u8,
        ];
        assert_eq!(parse_av1_seq_dimensions(&bytes), Some((1920, 1080)));
    }

    #[test]
    fn hevc_rejects_rasl_and_gop_inspector_rejects_cra() {
        // HEVC RASL_R (nal_type=9 => header byte0 = 9<<1 = 0x12)
        let rasl = [0, 0, 0, 1, 0x12, 0x01, 0xAA];
        assert_eq!(
            classify_frame_kind(Codec::Hevc, &rasl),
            Err(BitstreamError::HevcRaslLeadingFrame)
        );

        // HEVC CRA (nal_type=21 => header byte0 = 21<<1 = 0x2A; 0xA0 => first_slice=1, no_output=0, pps_id=0)
        let cra = [0, 0, 0, 1, 0x2A, 0x01, 0xA0];
        let mut inspector = GopInspector::new(Codec::Hevc);
        inspector.feed(&cra);
        let summary = inspector.summary();
        assert_eq!(summary.unreadable, 0);
        assert_eq!(summary.clean_keyframes, 1);
        assert!(!summary.is_closed());
    }

    #[test]
    fn rejects_empty_nal_and_trailing_start_code() {
        let trailing = [0, 0, 0, 1, 0x65, 0x88, 0, 0, 0, 1];
        assert!(matches!(
            classify_frame_kind(Codec::H264, &trailing),
            Err(BitstreamError::MalformedAnnexB(_))
        ));
    }

    #[test]
    fn hevc_sps_parses_real_intel_and_nvenc_dimensions_and_zero_reorder_gpb() {
        // 实机 RTX 3080 Ti NVENC HEVC 1920x1088 裁边至 1920x1080（sps_max_num_reorder_pics=0）
        let nvenc_sps: [u8; 47] = [
            0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x7b, 0xa0, 0x03, 0xc0, 0x80, 0x11, 0x07, 0xcb, 0x96, 0xb4, 0xa4,
            0x21, 0x19, 0x2e, 0x30, 0x16, 0xa0, 0x20, 0x20, 0x20, 0x80, 0x00, 0x00, 0x03, 0x00,
            0x80, 0x00, 0x00, 0x1e, 0x04,
        ];
        let info_nv = parse_hevc_sps_info(&nvenc_sps).expect("nvenc hevc sps");
        assert_eq!(
            (info_nv.display_width, info_nv.display_height),
            (1920, 1080)
        );
        assert!(info_nv.zero_reorder);

        // 实机 Intel UHD Graphics oneVPL HEVC 1920x1080（sps_max_num_reorder_pics=0）
        let intel_sps: [u8; 32] = [
            0x42, 0x01, 0x01, 0x01, 0x40, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x7b, 0xa0, 0x03, 0xc0, 0x80, 0x10, 0xe5, 0xcb, 0x92, 0x46, 0xf8,
            0x43, 0xff, 0xfc, 0x21,
        ];
        let info_vpl = parse_hevc_sps_info(&intel_sps).expect("intel hevc sps");
        assert_eq!(
            (info_vpl.display_width, info_vpl.display_height),
            (1920, 1080)
        );
        assert!(info_vpl.zero_reorder);

        // 零重排 GPB 帧（slice_type=0，sps_max_num_reorder_pics=0）归入 inter，闭合 GOP 通过
        let pps: [u8; 7] = [0x44, 0x01, 0xc0, 0x76, 0x4c, 0x0e, 0xd9];
        let idr: [u8; 5] = [0x26, 0x01, 0xaf, 0xb0, 0xf6];
        let gpb: [u8; 5] = [0x02, 0x01, 0xe3, 0xf3, 0xb0];
        let mut au0 = Vec::new();
        au0.extend_from_slice(&[0, 0, 0, 1]);
        au0.extend_from_slice(&intel_sps);
        au0.extend_from_slice(&[0, 0, 0, 1]);
        au0.extend_from_slice(&pps);
        au0.extend_from_slice(&[0, 0, 0, 1]);
        au0.extend_from_slice(&idr);
        assert_eq!(
            extract_access_unit_dimensions(Codec::Hevc, &au0),
            Some((1920, 1080))
        );
        let mut au1 = Vec::new();
        au1.extend_from_slice(&[0, 0, 0, 1]);
        au1.extend_from_slice(&gpb);

        let mut gop = GopInspector::new(Codec::Hevc);
        gop.feed(&au0);
        gop.feed(&au1);
        let s = gop.summary();
        assert!(s.is_closed());
        assert_eq!(s.slices.intra, 1);
        assert_eq!(s.slices.inter, 1);
        assert_eq!(s.slices.bi, 0);

        // 若未见过零重排 SPS，slice_type=0 仍按 B 片 fail-closed 拦截
        let mut au_no_sps = Vec::new();
        au_no_sps.extend_from_slice(&[0, 0, 0, 1]);
        au_no_sps.extend_from_slice(&pps);
        au_no_sps.extend_from_slice(&[0, 0, 0, 1]);
        au_no_sps.extend_from_slice(&gpb);
        let mut gop_strict = GopInspector::new(Codec::Hevc);
        gop_strict.feed(&au_no_sps);
        assert_eq!(gop_strict.summary().slices.bi, 1);
        assert!(!gop_strict.summary().is_closed());
    }
}
