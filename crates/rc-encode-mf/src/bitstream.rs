//! 按码流核对编码器吐出来的图片构成：片类型（I / P / B）和随机接入点的种类。
//!
//! 「编码器有没有听 B 帧 / 开放 GOP 的参数」不能看 `ICodecAPI` 返回成功就算——这台机器上
//! 已经见过「收下不办」的编码器（见 [`crate::encoder`] 模块文档）。这里直接读码流，
//! 解码端看到的也是它。
//!
//! core 的延迟红线要求零输出延迟、输出顺序等于输入顺序（E3 / E4）。一旦有 B 片，编码器
//! 就得等到后面的帧进来才能出这一帧；HEVC 的前导图像（RASL）参照的是随机接入点**之前**
//! 的图像，AV1 的隐藏前向关键帧是专门给后面的帧当参考用的——这些都是开放 GOP 的产物。
//! 所以判据是「没有 B 片、没有前导图像、没有隐藏关键帧」（[`GopSummary::is_closed`]）。
//!
//! 只读每个片头最前面的几个位域，不解码图像数据：
//!
//! - **H.264**：`first_mb_in_slice` 后面就是 `slice_type`，不依赖参数集；
//! - **HEVC**：`slice_type` 排在 `slice_pic_parameter_set_id` 后面，中间有没有
//!   `dependent_slice_segment_flag`、前面有几个保留位，都取自 PPS，所以 [`GopInspector`]
//!   记住房间里见过的 PPS；只读每个图像的第一个片段（一帧里其余片段的类型跟它走）；
//! - **AV1**：帧头开头的 `show_existing_frame` / `frame_type` / `show_frame`。
//!
//! 只在能力探测和诊断里用（每次核对要把访问单元拷一份去掉防竞争字节），不在会话热路径上；
//! 会话里判关键帧用的是 [`crate::encoder`] 里不分配内存的那两个函数。

#![deny(missing_docs)]

use rc_encode::Codec;

/// 片类型计数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SliceCounts {
    /// 帧内片（含 SI）。
    pub intra: u32,
    /// 单向预测片（含 SP）。
    pub inter: u32,
    /// 双向预测片。
    pub bi: u32,
}

impl SliceCounts {
    fn intra() -> Self {
        Self {
            intra: 1,
            inter: 0,
            bi: 0,
        }
    }

    fn inter() -> Self {
        Self {
            intra: 0,
            inter: 1,
            bi: 0,
        }
    }

    fn bi() -> Self {
        Self {
            intra: 0,
            inter: 0,
            bi: 1,
        }
    }

    fn add(&mut self, other: Self) {
        self.intra += other.intra;
        self.inter += other.inter;
        self.bi += other.bi;
    }
}

/// 随机接入点的种类（这一帧第一个片所在的图像）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RandomAccess {
    /// 不是随机接入点（普通帧）。
    None,
    /// 闭合的随机接入点：H.264 IDR、HEVC IDR / BLA、AV1 显示出来的关键帧。
    Closed,
    /// HEVC 的 CRA（干净随机接入）：后面可能跟着参照它之前图像的前导图像。
    Clean,
}

/// 一帧码流的图片构成。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Picture {
    /// 这是不是随机接入点、是哪一种。
    pub access: RandomAccess,
    /// 这一帧里各片类型的数量。
    pub slices: SliceCounts,
    /// 参照随机接入点之前图像的前导图像（HEVC RASL）的片：只出现在开放 GOP 里。
    pub leading_slices: u32,
    /// 隐藏的关键帧（AV1 `show_frame = 0` 的前向关键帧）：开放 GOP 用的。
    pub hidden_keyframe: bool,
}

/// 一段码流（若干帧）的汇总。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GopSummary {
    /// 读出图片构成的帧数。
    pub frames: u32,
    /// 读不出来的帧数（一个片都没有，或者语法读不下去）。
    pub unreadable: u32,
    /// 闭合的随机接入点（IDR / BLA）有几个。
    pub closed_keyframes: u32,
    /// HEVC CRA 有几个。
    pub clean_keyframes: u32,
    /// 各片类型的总数。
    pub slices: SliceCounts,
    /// 前导图像的片（HEVC RASL）总数。
    pub leading_slices: u32,
    /// 隐藏关键帧的帧数。
    pub hidden_keyframes: u32,
}

impl GopSummary {
    /// 这段码流是不是闭合 GOP、无重排：读过至少一帧、帧帧读得出来、没有 B 片、没有前导
    /// 图像、没有隐藏关键帧。CRA 本身不算开放——没有前导图像跟着它，就没有重排。
    pub fn is_closed(&self) -> bool {
        self.frames > 0
            && self.unreadable == 0
            && self.slices.bi == 0
            && self.leading_slices == 0
            && self.hidden_keyframes == 0
    }

    fn observe(&mut self, picture: Picture) {
        self.frames += 1;
        match picture.access {
            RandomAccess::Closed => self.closed_keyframes += 1,
            RandomAccess::Clean => self.clean_keyframes += 1,
            RandomAccess::None => {}
        }
        self.slices.add(picture.slices);
        self.leading_slices += picture.leading_slices;
        self.hidden_keyframes += u32::from(picture.hidden_keyframe);
    }
}

impl std::fmt::Display for GopSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} 帧：片 I {} / P {} / B {}，闭合关键帧 {}，CRA {}，前导图像片 {}，隐藏关键帧 {}",
            self.frames,
            self.slices.intra,
            self.slices.inter,
            self.slices.bi,
            self.closed_keyframes,
            self.clean_keyframes,
            self.leading_slices,
            self.hidden_keyframes
        )?;
        if self.unreadable > 0 {
            write!(f, "，读不出 {}", self.unreadable)?;
        }
        Ok(())
    }
}

/// 跨帧的码流核对器：记住房间里见过的 PPS，逐帧读出图片构成并汇总。
#[derive(Debug, Clone)]
pub struct GopInspector {
    codec: Codec,
    /// HEVC：见过的 PPS（编号 → 片段头里多出来的位域）。
    pps: Vec<(u32, PpsFlags)>,
    summary: GopSummary,
}

/// HEVC 的 PPS 里影响片头读法的两项。
#[derive(Debug, Clone, Copy)]
struct PpsFlags {
    dependent_slice_segments: bool,
    extra_slice_header_bits: u32,
}

impl GopInspector {
    /// 建一个核对器。
    pub fn new(codec: Codec) -> Self {
        Self {
            codec,
            pps: Vec::new(),
            summary: GopSummary::default(),
        }
    }

    /// 读一帧的图片构成并记进汇总（[`GopInspector::summary`]）。`data` 是编码器对一个
    /// 输入帧吐出的全部码流（一个访问单元）。读不出来记为「读不出」并返回 `None`。
    pub fn feed(&mut self, data: &[u8]) -> Option<Picture> {
        let picture = match self.codec {
            Codec::H264 => h264(data),
            Codec::Hevc => self.hevc(data),
            Codec::Av1 => av1(data),
        };
        match picture {
            Some(picture) => self.summary.observe(picture),
            None => self.summary.unreadable += 1,
        }
        picture
    }

    /// 到目前为止的汇总。
    pub fn summary(&self) -> GopSummary {
        self.summary
    }

    fn hevc(&mut self, data: &[u8]) -> Option<Picture> {
        // 先读这一帧里带的 PPS（片的读法取决于它）
        for nal in AnnexB::new(data) {
            if nal_type_hevc(nal) != 34 {
                continue;
            }
            let mut bits = Bits::rbsp(nal.get(2..)?);
            let id = bits.ue()?;
            bits.ue()?; // pps_seq_parameter_set_id
            let dependent_slice_segments = bits.u(1)? != 0;
            // output_flag_present_flag：开着的话片类型后面还有一位 pic_output_flag，读不到它，不用记
            bits.u(1)?;
            let flags = PpsFlags {
                dependent_slice_segments,
                extra_slice_header_bits: bits.u(3)?,
            };
            self.pps.retain(|(seen, _)| *seen != id);
            self.pps.push((id, flags));
        }
        let mut picture = Picture {
            access: RandomAccess::None,
            slices: SliceCounts::default(),
            leading_slices: 0,
            hidden_keyframe: false,
        };
        let mut seen = false;
        for nal in AnnexB::new(data) {
            // 非视频层（参数集、SEI、AUD……）和保留的 VCL 类型（10 / 11 / 31）不是片
            let Some(kind) = HevcPicture::of(nal_type_hevc(nal)) else {
                continue;
            };
            if kind == HevcPicture::Leading {
                picture.leading_slices += 1;
                seen = true;
                continue;
            }
            let mut bits = Bits::rbsp(nal.get(2..)?);
            if bits.u(1)? == 0 {
                continue; // 同一图像的后续片段：类型跟第一个片段走
            }
            if kind.is_random_access() {
                bits.u(1)?; // no_output_of_prior_pics_flag
            }
            let id = bits.ue()?;
            let (_, flags) = self.pps.iter().find(|(seen, _)| *seen == id)?;
            if flags.dependent_slice_segments && bits.u(1)? != 0 {
                continue;
            }
            for _ in 0..flags.extra_slice_header_bits {
                bits.u(1)?;
            }
            let slice_type = bits.u(2)?;
            // 实测 NVIDIA 和微软的 HEVC 编码器都把 IDR 的片标成 P（slice_type = 1）。随机接入点
            // 没有参考图像可用，本来就是帧内：按帧内计，不然汇总里看着像「关键帧是 P 帧」
            picture.slices.add(if kind.is_random_access() {
                SliceCounts::intra()
            } else {
                match slice_type {
                    0 => SliceCounts::bi(),
                    1 => SliceCounts::inter(),
                    _ => SliceCounts::intra(),
                }
            });
            picture.access = match kind {
                HevcPicture::Closed => RandomAccess::Closed,
                HevcPicture::Clean => RandomAccess::Clean,
                _ => RandomAccess::None,
            };
            seen = true;
        }
        seen.then_some(picture)
    }
}

/// HEVC 的 VCL NAL 单元按图片种类归的类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HevcPicture {
    /// 前导图像（RASL 8 / 9）：参照随机接入点之前的图像。
    Leading,
    /// IDR（19 / 20）与 BLA（16–18）：闭合的随机接入点。
    Closed,
    /// CRA（21）：干净随机接入。
    Clean,
    /// 拖尾、STSA、RADL：普通帧。
    Trailing,
}

impl HevcPicture {
    fn of(nal_type: u8) -> Option<Self> {
        match nal_type {
            8 | 9 => Some(Self::Leading),
            16..=20 => Some(Self::Closed),
            21 => Some(Self::Clean),
            0..=7 => Some(Self::Trailing),
            _ => None,
        }
    }

    fn is_random_access(self) -> bool {
        self == Self::Closed || self == Self::Clean
    }
}

/// 读 H.264 的一个访问单元。`slice_type` 紧跟在 `first_mb_in_slice` 后面，不依赖参数集。
fn h264(data: &[u8]) -> Option<Picture> {
    let mut picture = Picture {
        access: RandomAccess::None,
        slices: SliceCounts::default(),
        leading_slices: 0,
        hidden_keyframe: false,
    };
    let mut seen = false;
    for nal in AnnexB::new(data) {
        // 只认不带数据分区的片：IDR（5）和非 IDR（1）；同一图像的片 NAL 类型相同
        let idr = match nal.first()? & 0x1F {
            5 => true,
            1 => false,
            _ => continue,
        };
        let mut bits = Bits::rbsp(nal.get(1..)?);
        let first_mb = bits.ue()?;
        // 每种片型有两个取值：0–4 是「这种类型的其余片」，5–9 是「这种类型的第一个片」
        picture.slices.add(match bits.ue()? % 5 {
            0 | 3 => SliceCounts::inter(),
            1 => SliceCounts::bi(),
            _ => SliceCounts::intra(),
        });
        if first_mb == 0 {
            picture.access = if idr {
                RandomAccess::Closed
            } else {
                RandomAccess::None
            };
        }
        seen = true;
    }
    seen.then_some(picture)
}

/// AV1 的 OBU 类型（AV1 Spec §6.2.2）：序列头、帧头、帧（帧头 + tile 组）。
const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_FRAME_HEADER: u8 = 3;
const OBU_FRAME: u8 = 6;

/// 读 AV1 的一个访问单元。帧头第一个字节是 `show_existing_frame`（1 位）和 `frame_type`
/// （2 位；序列头声明了 `reduced_still_picture_header` 的静帧流没有这 2 位，帧帧都是关键帧），
/// `show_frame` 的位置随帧类型变（SWITCH 帧在它前面多 2 位 `frame_flags`）。
fn av1(data: &[u8]) -> Option<Picture> {
    let mut picture = Picture {
        access: RandomAccess::None,
        slices: SliceCounts::default(),
        leading_slices: 0,
        hidden_keyframe: false,
    };
    let mut still_stream = false;
    let mut seen = false;
    let mut at = 0usize;
    while at < data.len() {
        let header = *data.get(at)?;
        if header & 0x80 != 0 {
            return None;
        }
        let obu_type = (header >> 3) & 0x0F;
        let has_extension = header & 0x04 != 0;
        let has_size = header & 0x02 != 0;
        at += 1 + usize::from(has_extension);
        if !has_size {
            return None;
        }
        let (size, used) = read_leb128(data.get(at..)?)?;
        at += used;
        let end = at.checked_add(size as usize)?;
        let payload = data.get(at..end)?;
        at = end;
        match obu_type {
            OBU_SEQUENCE_HEADER => {
                // seq_profile(3) still_picture(1) reduced_still_picture_header(1)
                still_stream = payload.first()? & 0x08 != 0;
            }
            OBU_FRAME_HEADER | OBU_FRAME => {
                let first = *payload.first()?;
                // show_existing_frame = 1 的帧头只是显示一帧之前解好的，不算新解的图像
                if first >> 7 == 0 {
                    let (frame_type, show_frame) = if still_stream {
                        (0, first & 0x40 != 0)
                    } else {
                        let frame_type = (first >> 5) & 0x03;
                        let show_frame = if frame_type == 3 {
                            payload.get(1)? & 0x04 != 0
                        } else {
                            first & 0x10 != 0
                        };
                        (frame_type, show_frame)
                    };
                    seen = true;
                    match (frame_type, show_frame) {
                        // 关键帧（KEY = 0、INTRA_ONLY = 2）；不显示的关键帧是给后面的帧当参考的
                        (0 | 2, true) => {
                            picture.access = RandomAccess::Closed;
                            picture.slices.add(SliceCounts::intra());
                        }
                        (0, false) => picture.hidden_keyframe = true,
                        _ => picture.slices.add(SliceCounts::inter()),
                    }
                }
            }
            _ => {}
        }
    }
    seen.then_some(picture)
}

/// Annex-B 码流的 NAL 单元迭代：每个单元含头字节（H.264 1 字节、HEVC 2 字节）。
struct AnnexB<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> AnnexB<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// 从 `from` 起找三字节起始码 `00 00 01` 的位置。
    fn start_code(data: &'a [u8], from: usize) -> Option<usize> {
        (from..data.len().saturating_sub(2))
            .find(|&i| data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1)
    }
}

impl<'a> Iterator for AnnexB<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        let start = Self::start_code(self.data, self.pos)? + 3;
        let stop = Self::start_code(self.data, start).unwrap_or(self.data.len());
        self.pos = stop;
        self.data.get(start..stop).filter(|nal| !nal.is_empty())
    }
}

/// HEVC 的 NAL 单元类型：第一个字节的第 1–6 位。
fn nal_type_hevc(nal: &[u8]) -> u8 {
    (nal[0] >> 1) & 0x3F
}

/// MSB-first 位读取器，读的是去掉防竞争字节的 RBSP。
struct Bits {
    data: Vec<u8>,
    pos: usize,
}

impl Bits {
    /// 去掉防竞争字节（`00 00 03` 里的 `03`）。片头只读最前面几位，本来碰不上它；
    /// PPS 要一路读到第 5 个字段，照规矩去一遍。
    fn rbsp(payload: &[u8]) -> Self {
        let mut data = Vec::with_capacity(payload.len());
        let mut zeros = 0usize;
        for &byte in payload {
            if zeros >= 2 && byte == 3 {
                zeros = 0;
                continue;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            data.push(byte);
        }
        Self { data, pos: 0 }
    }

    fn u(&mut self, count: u32) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..count {
            let byte = *self.data.get(self.pos / 8)?;
            value = (value << 1) | u32::from(byte >> (7 - self.pos % 8) & 1);
            self.pos += 1;
        }
        Some(value)
    }

    /// 无符号指数哥伦布码：`n` 个前导 0、一个 1、再 `n` 位；值是 `2^n − 1 + 后 n 位`。
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.u(1)? == 0 {
            zeros += 1;
            if zeros >= 32 {
                return None;
            }
        }
        let code = (1u64 << zeros) - 1 + u64::from(self.u(zeros)?);
        u32::try_from(code).ok()
    }
}

/// AV1 的 `leb128()`：低 7 位是数值，最高位表示后面还有字节。返回 `(值, 用了几字节)`。
pub(crate) fn read_leb128(data: &[u8]) -> Option<(u32, usize)> {
    let mut value: u64 = 0;
    for (used, byte) in data.iter().take(8).enumerate() {
        value |= u64::from(byte & 0x7F) << (7 * used);
        if byte & 0x80 == 0 {
            return u32::try_from(value).ok().map(|value| (value, used + 1));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 把 ue(v) 写成位串。
    fn ue(value: u32) -> String {
        let code = format!("{:b}", value + 1);
        format!("{}{code}", "0".repeat(code.len() - 1))
    }

    /// 位串（不足一字节补零）转字节。
    fn bytes(bits: &str) -> Vec<u8> {
        let width = bits.len().div_ceil(8) * 8;
        let padded = format!("{bits:0<width$}");
        (0..width / 8)
            .map(|i| u8::from_str_radix(&padded[i * 8..i * 8 + 8], 2).unwrap())
            .collect()
    }

    /// 按防竞争规矩加回 `03`（`00 00` 后面跟着 `00`–`03` 时插一个）。
    fn escape(rbsp: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(rbsp.len());
        let mut zeros = 0usize;
        for &byte in rbsp {
            if zeros >= 2 && byte <= 3 {
                out.push(3);
                zeros = 0;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            out.push(byte);
        }
        out
    }

    fn annex_b(units: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for unit in units {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(unit);
        }
        out
    }

    /// H.264 的片：NAL 头 + `first_mb_in_slice`、`slice_type`。
    fn h264_slice(nal_type: u8, first_mb: u32, slice_type: u32) -> Vec<u8> {
        let mut unit = vec![nal_type];
        unit.extend(bytes(&format!("{}{}", ue(first_mb), ue(slice_type))));
        unit
    }

    /// HEVC 的片段：NAL 头（2 字节）+ 片段头的位串。
    fn hevc_slice(nal_type: u8, bits: &str) -> Vec<u8> {
        let mut unit = vec![nal_type << 1, 1];
        unit.extend(bytes(bits));
        unit
    }

    /// HEVC 的 PPS：编号、引用的 SPS、从属片段开关、output_flag 开关、额外片头位数。
    fn hevc_pps(id: u32, dependent: bool, output_flag: bool, extra_bits: u32) -> Vec<u8> {
        let mut unit = vec![34 << 1, 1];
        unit.extend(escape(&bytes(&format!(
            "{}{}{}{}{:03b}",
            ue(id),
            ue(0),
            u8::from(dependent),
            u8::from(output_flag),
            extra_bits
        ))));
        unit
    }

    #[test]
    fn h264_slice_types_follow_first_mb_without_parameter_sets() {
        let idr = annex_b(&[h264_slice(0x65, 0, 7)]);
        let mut inspector = GopInspector::new(Codec::H264);
        assert_eq!(
            inspector.feed(&idr),
            Some(Picture {
                access: RandomAccess::Closed,
                slices: SliceCounts::intra(),
                leading_slices: 0,
                hidden_keyframe: false,
            })
        );
        let p = annex_b(&[h264_slice(0x41, 0, 5)]);
        assert_eq!(inspector.feed(&p).unwrap().slices, SliceCounts::inter());
        let b = annex_b(&[h264_slice(0x41, 0, 1)]);
        assert_eq!(inspector.feed(&b).unwrap().slices, SliceCounts::bi());
        assert!(!inspector.summary().is_closed());
    }

    #[test]
    fn h264_counts_every_slice_of_a_multi_slice_picture() {
        let frame = annex_b(&[h264_slice(0x41, 0, 6), h264_slice(0x41, 5, 5)]);
        let mut inspector = GopInspector::new(Codec::H264);
        let picture = inspector.feed(&frame).unwrap();
        assert_eq!(picture.access, RandomAccess::None);
        assert_eq!(
            picture.slices,
            SliceCounts {
                intra: 0,
                inter: 1,
                bi: 1
            }
        );
        assert!(!inspector.summary().is_closed());
    }

    #[test]
    fn hevc_reads_slice_type_the_way_the_pps_says() {
        // IDR：首片段 1、no_output_of_prior_pics 0、pps 0、片类型 10（I）
        let mut inspector = GopInspector::new(Codec::Hevc);
        let idr = annex_b(&[hevc_pps(0, false, false, 0), hevc_slice(19, "10110")]);
        assert_eq!(inspector.feed(&idr).unwrap().access, RandomAccess::Closed);
        assert_eq!(inspector.feed(&idr).unwrap().slices, SliceCounts::intra());
        // PPS 开了从属片段：片头里多一位 dependent_slice_segment_flag；多 2 位额外片头位。
        // 普通帧自己不带 PPS，用的是上一帧见过的
        let p = annex_b(&[
            hevc_pps(3, true, false, 2),
            hevc_slice(1, &format!("1{}00001", ue(3))),
        ]);
        assert_eq!(inspector.feed(&p).unwrap().slices, SliceCounts::inter());
        let i = annex_b(&[hevc_slice(1, &format!("1{}00010", ue(3)))]);
        assert_eq!(inspector.feed(&i).unwrap().slices, SliceCounts::intra());
        assert!(inspector.summary().is_closed());
    }

    #[test]
    fn hevc_random_access_pictures_count_as_intra_whatever_their_slice_type() {
        // 实测 NVIDIA / 微软的 HEVC 编码器给 IDR 的片类型是 P（01）
        let mut inspector = GopInspector::new(Codec::Hevc);
        let idr = annex_b(&[hevc_pps(0, false, false, 0), hevc_slice(19, "10101")]);
        let picture = inspector.feed(&idr).unwrap();
        assert_eq!(picture.access, RandomAccess::Closed);
        assert_eq!(picture.slices, SliceCounts::intra());
        let cra = annex_b(&[hevc_slice(21, "10101")]);
        assert_eq!(inspector.feed(&cra).unwrap().slices, SliceCounts::intra());
        assert!(inspector.summary().is_closed());
    }

    #[test]
    fn hevc_output_flag_in_the_pps_does_not_shift_slice_type() {
        // PPS 开了 output_flag_present_flag：片类型后面才多一位 pic_output_flag，片类型本身不挪
        let frame = annex_b(&[
            hevc_pps(1, false, true, 0),
            hevc_slice(1, &format!("1{}01", ue(1))),
        ]);
        let picture = GopInspector::new(Codec::Hevc).feed(&frame).unwrap();
        assert_eq!(picture.slices, SliceCounts::inter());
    }

    #[test]
    fn hevc_b_slice_and_leading_pictures_break_the_closed_verdict() {
        let mut inspector = GopInspector::new(Codec::Hevc);
        // CRA 后面没有前导图像：不算开放 GOP
        let cra = annex_b(&[hevc_pps(0, false, false, 0), hevc_slice(21, "10110")]);
        assert_eq!(inspector.feed(&cra).unwrap().access, RandomAccess::Clean);
        assert!(inspector.summary().is_closed());
        // 前导图像（RASL）参照 CRA 之前的图像
        let rasl = annex_b(&[hevc_slice(9, "10000000"), hevc_slice(1, "1101")]);
        assert_eq!(inspector.feed(&rasl).unwrap().leading_slices, 1);
        assert!(!inspector.summary().is_closed());

        let mut inspector = GopInspector::new(Codec::Hevc);
        let b = inspector
            .feed(&annex_b(&[
                hevc_pps(0, false, false, 0),
                hevc_slice(1, "1100"),
            ]))
            .unwrap();
        assert_eq!(b.slices, SliceCounts::bi());
        assert!(!inspector.summary().is_closed());
    }

    #[test]
    fn hevc_skips_parameter_sets_and_reads_pps_across_frames() {
        let mut inspector = GopInspector::new(Codec::Hevc);
        let idr = annex_b(&[
            vec![0x40, 0x01, 0x01],       // VPS
            vec![0x42, 0x01, 0x01],       // SPS
            vec![0x4E, 0x01, 0x01, 0x80], // SEI 前缀
            hevc_pps(0, false, false, 0),
            hevc_slice(19, "10110"),
        ]);
        assert_eq!(inspector.feed(&idr).unwrap().slices, SliceCounts::intra());
        // 参数集和 AUD（35）混在普通帧里
        let p = annex_b(&[vec![0x46, 0x01, 0x50], hevc_slice(1, "1101")]);
        assert_eq!(inspector.feed(&p).unwrap().slices, SliceCounts::inter());
        assert!(inspector.summary().is_closed());
    }

    #[test]
    fn hevc_without_a_known_pps_counts_as_unreadable() {
        let mut inspector = GopInspector::new(Codec::Hevc);
        assert!(inspector
            .feed(&annex_b(&[hevc_slice(19, "1010")]))
            .is_none());
        assert_eq!(inspector.summary().unreadable, 1);
        assert!(!inspector.summary().is_closed());
    }

    #[test]
    fn emulation_prevention_bytes_do_not_shift_the_pps_fields() {
        // PPS 编号 2^23 − 1：指数哥伦布码是 23 个 0 加 24 位，字节串里出现 `00 00 01`，
        // 加防竞争字节后多出 `03`
        let id = (1u32 << 23) - 1;
        let unit = hevc_pps(id, true, false, 2);
        assert!(
            unit.windows(3).any(|window| window == [0, 0, 3]),
            "这串 PPS 里该出现防竞争字节"
        );
        // 首片段 1、no_output_of_prior_pics 0、pps 编号、从属片段标志 0、额外片头位 00、片类型 10（I）
        let frame = annex_b(&[unit, hevc_slice(19, &format!("10{}00010", ue(id)))]);
        let mut inspector = GopInspector::new(Codec::Hevc);
        let picture = inspector.feed(&frame).unwrap();
        assert_eq!(picture.slices, SliceCounts::intra());
        assert!(inspector.summary().is_closed());
    }

    fn av1_frame(frame_type: u8, show_frame: bool) -> Vec<u8> {
        let first = frame_type << 5 | u8::from(show_frame) << 4;
        [vec![0x0A, 0x01, 0x00], vec![0x32, 0x01, first]].concat()
    }

    #[test]
    fn av1_shown_keyframes_are_closed_and_hidden_ones_flag_open_gop() {
        let mut inspector = GopInspector::new(Codec::Av1);
        let key = inspector.feed(&av1_frame(0, true)).unwrap();
        assert_eq!(key.access, RandomAccess::Closed);
        assert_eq!(key.slices, SliceCounts::intra());
        assert_eq!(
            inspector.feed(&av1_frame(1, true)).unwrap().slices,
            SliceCounts::inter()
        );
        assert!(inspector.summary().is_closed());
        inspector.feed(&av1_frame(0, false)).unwrap();
        assert_eq!(inspector.summary().hidden_keyframes, 1);
        assert!(!inspector.summary().is_closed());
    }

    #[test]
    fn av1_switch_frame_reads_show_frame_after_frame_flags() {
        // SWITCH 帧：show_existing 0、类型 11、frame_flags 00、show_frame 1
        let frame = [vec![0x0A, 0x01, 0x00], vec![0x32, 0x02, 0x60, 0x04]].concat();
        let picture = GopInspector::new(Codec::Av1).feed(&frame).unwrap();
        assert_eq!(picture.slices, SliceCounts::inter());
    }

    #[test]
    fn streams_without_slices_are_unreadable_not_closed() {
        for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
            let mut inspector = GopInspector::new(codec);
            assert!(inspector.feed(&[]).is_none());
            // 只有参数集的访问单元
            assert!(inspector
                .feed(&annex_b(&[
                    vec![0x67, 0x42, 0x00, 0x1F],
                    vec![0x40, 0x01, 0x0C]
                ]))
                .is_none());
            assert_eq!(inspector.summary().unreadable, 2);
            assert!(!inspector.summary().is_closed());
        }
    }

    #[test]
    fn summary_reads_well() {
        let mut summary = GopSummary::default();
        summary.observe(Picture {
            access: RandomAccess::Closed,
            slices: SliceCounts::intra(),
            leading_slices: 0,
            hidden_keyframe: false,
        });
        summary.observe(Picture {
            access: RandomAccess::Clean,
            slices: SliceCounts::inter(),
            leading_slices: 2,
            hidden_keyframe: false,
        });
        summary.unreadable = 1;
        assert_eq!(
            summary.to_string(),
            "2 帧：片 I 1 / P 1 / B 0，闭合关键帧 1，CRA 1，前导图像片 2，隐藏关键帧 0，读不出 1"
        );
        assert!(!summary.is_closed());
    }
}
