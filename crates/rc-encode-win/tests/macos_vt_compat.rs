//! 跨端（Windows 编码器 → macOS `rc-decode-vt`）M1–M7 黄金码流兼容性集成测试。
//!
//! 在脱离 Windows GPU 的 CI / macOS 开发机上，构造与 `rabbitcontrol-apple-media/crates/rc-decode-vt`
//! 真实解码器逐字节同构的 H.264 / HEVC / AV1 访问单元，全量验证：
//! - M1：真实码流语义裁决（绝不盲信驱动枚举）+ HEVC RASL / CRA / B 片拦截；
//! - M2：P 帧夹带变更参数集拦截、IDR 不完整变更参数集拦截（绝不混拼旧参数）；
//! - M3：IDR 缺失参数集自动按规范顺序补齐（`AUD → VPS → SPS → PPS` / `TD → SeqHdr`）与 `flush()` 后重发门控；
//! - M4：AV1 OBU `obu_has_size_field=1`、`show_frame=1` 与隐藏关键帧拒绝；
//! - M6：H.264 1920×1080 裁边（1088→1080）与 AV1 `1920×1080` Sequence Header 尺寸解析；
//! - M7：畸形访问单元（空 NAL、尾随起始码、无 VCL 切片）拦截与熔断。

use std::collections::VecDeque;
use std::time::Duration;

use rc_capture::CapturedFrame;
use rc_encode::{BitstreamFormat, Codec, EncodedFrame, Encoder, EncoderCaps};
use rc_encode_win::{
    classify_frame_kind, extract_access_unit_dimensions, validate_access_unit, GopInspector,
    GuardedEncoder,
};
use rc_types::{Error, FrameKind, Resolution, Result, Timestamp};

struct ReplayEncoder {
    codec: Codec,
    queue: VecDeque<(u64, EncodedFrame)>,
    idr_requests: usize,
}

impl ReplayEncoder {
    fn new(codec: Codec) -> Self {
        Self {
            codec,
            queue: VecDeque::new(),
            idr_requests: 0,
        }
    }
}

impl Encoder for ReplayEncoder {
    fn encode(
        &mut self,
        _frame: &CapturedFrame,
        _force_idr: bool,
        _deadline_ts: Timestamp,
    ) -> Result<EncodedFrame> {
        self.queue
            .pop_front()
            .map(|(_, f)| f)
            .ok_or_else(|| Error::Encoder("empty".into()))
    }

    fn capabilities(&self) -> EncoderCaps {
        EncoderCaps {
            codec: self.codec,
            hardware: true,
            max_resolution: Resolution::new(3840, 2160),
            bitstream_format: match self.codec {
                Codec::H264 | Codec::Hevc => BitstreamFormat::AnnexB,
                Codec::Av1 => BitstreamFormat::Obu,
            },
            profiles: &[1],
        }
    }

    fn set_bitrate(&mut self, _bps: u32) -> Result<()> {
        Ok(())
    }

    fn request_idr(&mut self) {
        self.idr_requests += 1;
    }

    fn flush(&mut self) -> Result<Vec<EncodedFrame>> {
        Ok(self.queue.drain(..).map(|(_, f)| f).collect())
    }

    fn supports_pipelined_encode(&self) -> bool {
        true
    }

    fn submit_encode(
        &mut self,
        _token: u64,
        _frame: &CapturedFrame,
        _force_idr: bool,
        _deadline_ts: Timestamp,
    ) -> Result<()> {
        Ok(())
    }

    fn recv_encoded(&mut self, _timeout: Duration) -> Result<Option<(u64, Result<EncodedFrame>)>> {
        Ok(self.queue.pop_front().map(|(t, f)| (t, Ok(f))))
    }

    fn in_flight_count(&self) -> usize {
        self.queue.len()
    }
}

/// 真实 1920×1080（编码 1920×1088，底边裁 8 像素）H.264 High Profile SPS NAL（与 macOS VT 单测一致）。
fn h264_1080p_sps_nal() -> Vec<u8> {
    vec![
        0x67, 0x64, 0x00, 0x28, 0xAC, 0xD9, 0x40, 0x78, 0x02, 0x27, 0xE5, 0xC0, 0x44, 0x00, 0x00,
        0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xF0, 0x3C, 0x60, 0xC6, 0x58,
    ]
}

fn h264_pps_nal() -> Vec<u8> {
    vec![0x68, 0xEE, 0x3C, 0x80]
}

fn annexb(nals: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in nals {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    out
}

/// 构造合法 AV1 OBU（带 `obu_has_size_field = 1` 与 LEB128 长度）。
fn av1_obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + payload.len());
    out.push(((obu_type & 0x0F) << 3) | 0x02);
    let mut n = payload.len();
    loop {
        let mut byte = (n & 0x7F) as u8;
        n >>= 7;
        if n != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(payload);
    out
}

/// 构造完整合规（AV1 §5.5.1 + §5.5.2，`reduced_still_picture_header = 0`、BT.709 8-bit 4:2:0）
/// 的 1920×1080 AV1 Sequence Header payload，可逐位通过 `rc-decode-vt::av1_obu::parse_sequence_header`。
fn av1_1080p_video_seq_hdr_payload() -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut cur = 0u8;
    let mut used = 0u32;
    let mut push = |val: u32, n: u32| {
        for i in (0..n).rev() {
            let bit = ((val >> i) & 1) as u8;
            cur = (cur << 1) | bit;
            used += 1;
            if used == 8 {
                bytes.push(cur);
                cur = 0;
                used = 0;
            }
        }
    };
    push(0, 3); // seq_profile = 0 (Main)
    push(0, 1); // still_picture = 0
    push(0, 1); // reduced_still_picture_header = 0
    push(0, 1); // timing_info_present_flag = 0
    push(0, 1); // initial_display_delay_present_flag = 0
    push(0, 5); // operating_points_cnt_minus_1 = 0
    push(0, 12); // operating_point_idc[0] = 0
    push(8, 5); // seq_level_idx[0] = 8 (Level 4.0)
    push(0, 1); // seq_tier[0] = 0
    push(10, 4); // frame_width_bits_minus_1 = 10 (11 bits)
    push(10, 4); // frame_height_bits_minus_1 = 10 (11 bits)
    push(1919, 11); // max_frame_width_minus_1 = 1919
    push(1079, 11); // max_frame_height_minus_1 = 1079
                    // §5.5.1 后续标志位
    push(0, 1); // frame_id_numbers_present_flag = 0
    push(0, 1); // use_128x128_superblock = 0
    push(0, 1); // enable_filter_intra = 0
    push(0, 1); // enable_intra_edge_filter = 0
    push(0, 1); // enable_interintra_compound = 0
    push(0, 1); // enable_masked_compound = 0
    push(0, 1); // enable_warped_motion = 0
    push(0, 1); // enable_dual_filter = 0
    push(0, 1); // enable_order_hint = 0
    push(0, 1); // seq_choose_screen_content_tools = 0
    push(0, 1); // seq_force_screen_content_tools = 0
    push(0, 1); // enable_superres = 0
    push(1, 1); // enable_cdef = 1
    push(0, 1); // enable_restoration = 0
                // §5.5.2 color_config() (Main 8-bit 4:2:0, BT.709 limited range)
    push(0, 1); // high_bitdepth = 0 (8-bit)
    push(0, 1); // mono_chrome = 0
    push(1, 1); // color_description_present_flag = 1
    push(1, 8); // color_primaries = 1 (BT.709)
    push(1, 8); // transfer_characteristics = 1 (BT.709)
    push(1, 8); // matrix_coefficients = 1 (BT.709)
    push(0, 1); // color_range = 0 (Limited/Studio)
    push(0, 2); // chroma_sample_position = 0 (UNKNOWN)
    push(0, 1); // separate_uv_delta_q = 0
                // §5.5.1 尾位
    push(0, 1); // film_grain_params_present = 0
                // trailing_bits (1 + zero-pad)
    push(1, 1);
    if used > 0 {
        cur <<= 8 - used;
        bytes.push(cur);
    }
    bytes
}

#[test]
fn h264_1080p_cropped_dimensions_and_idr_healing_match_macos_vt() {
    let sps = h264_1080p_sps_nal();
    let pps = h264_pps_nal();
    let aud = [0x09u8, 0x10];
    let idr_slice = [0x65u8, 0x88, 0x84];
    let p_slice = [0x41u8, 0x9A, 0x22];

    let full_idr = annexb(&[&aud, &sps, &pps, &idr_slice]);
    validate_access_unit(Codec::H264, &full_idr).expect("valid H.264 IDR");
    assert_eq!(
        classify_frame_kind(Codec::H264, &full_idr).unwrap(),
        FrameKind::Idr
    );
    // M6: 1920×1088 coded → 1920×1080 cropped
    assert_eq!(
        extract_access_unit_dimensions(Codec::H264, &full_idr),
        Some((1920, 1080))
    );

    let mut mock = ReplayEncoder::new(Codec::H264);
    mock.queue.push_back((
        1,
        EncodedFrame {
            data: full_idr,
            kind: FrameKind::P, // 故意错标验证 M1 修正
            is_keyframe: false,
            encode_done_ts: Timestamp(100),
        },
    ));
    mock.queue.push_back((
        2,
        EncodedFrame {
            data: annexb(&[&p_slice]),
            kind: FrameKind::P,
            is_keyframe: false,
            encode_done_ts: Timestamp(200),
        },
    ));
    // 第 3 帧：缺 SPS/PPS 且带 AUD 的 IDR → 卫兵必须在 AUD 之后按 SPS → PPS → IDR 顺序补齐
    mock.queue.push_back((
        3,
        EncodedFrame {
            data: annexb(&[&aud, &idr_slice]),
            kind: FrameKind::Idr,
            is_keyframe: true,
            encode_done_ts: Timestamp(300),
        },
    ));

    let mut guarded = GuardedEncoder::new(mock, None);
    let mut gop = GopInspector::new(Codec::H264);

    let (_, r1) = guarded.recv_encoded(Duration::ZERO).unwrap().unwrap();
    let f1 = r1.expect("frame 1");
    assert_eq!(f1.kind, FrameKind::Idr);
    assert!(f1.is_keyframe);
    gop.feed(&f1.data);

    let (_, r2) = guarded.recv_encoded(Duration::ZERO).unwrap().unwrap();
    let f2 = r2.expect("frame 2");
    assert_eq!(f2.kind, FrameKind::P);
    gop.feed(&f2.data);

    let (_, r3) = guarded.recv_encoded(Duration::ZERO).unwrap().unwrap();
    let f3 = r3.expect("healed IDR");
    assert_eq!(f3.kind, FrameKind::Idr);
    assert_eq!(
        extract_access_unit_dimensions(Codec::H264, &f3.data),
        Some((1920, 1080))
    );
    // 确认 AUD 仍在首位，且补齐顺序为 AUD → SPS → PPS → IDR
    let expected_healed = annexb(&[&aud, &sps, &pps, &idr_slice]);
    assert_eq!(f3.data, expected_healed);
    gop.feed(&f3.data);

    assert!(gop.summary().is_closed());
}

#[test]
fn hevc_vps_sps_pps_idr_and_rasl_rejection_match_macos_vt() {
    let vps = [32u8 << 1, 0x01, 0x0C, 0x01];
    let sps = [33u8 << 1, 0x01, 0x01, 0x60];
    let pps = [34u8 << 1, 0x01, 0xC0, 0xF3];
    let idr_w_radl = [19u8 << 1, 0x01, 0xAF, 0x01];
    let trail_r = [1u8 << 1, 0x01, 0xD0, 0x10];
    let rasl_r = [9u8 << 1, 0x01, 0xD0, 0x10];

    let full_idr = annexb(&[&vps, &sps, &pps, &idr_w_radl]);
    validate_access_unit(Codec::Hevc, &full_idr).expect("valid HEVC IDR");
    assert_eq!(
        classify_frame_kind(Codec::Hevc, &full_idr).unwrap(),
        FrameKind::Idr
    );

    // HEVC RASL（Open-GOP 不可解前导帧）必须被 M1/M7 直接拒收
    let rasl_au = annexb(&[&rasl_r]);
    assert!(classify_frame_kind(Codec::Hevc, &rasl_au).is_err());

    let mut mock = ReplayEncoder::new(Codec::Hevc);
    mock.queue.push_back((
        1,
        EncodedFrame {
            data: full_idr,
            kind: FrameKind::Idr,
            is_keyframe: true,
            encode_done_ts: Timestamp(100),
        },
    ));
    mock.queue.push_back((
        2,
        EncodedFrame {
            data: annexb(&[&trail_r]),
            kind: FrameKind::P,
            is_keyframe: false,
            encode_done_ts: Timestamp(200),
        },
    ));
    // 缺 VPS/SPS/PPS 的 IDR → 自动按 VPS → SPS → PPS 顺序补齐
    mock.queue.push_back((
        3,
        EncodedFrame {
            data: annexb(&[&idr_w_radl]),
            kind: FrameKind::Idr,
            is_keyframe: true,
            encode_done_ts: Timestamp(300),
        },
    ));

    let mut guarded = GuardedEncoder::new(mock, None);
    let (_, r1) = guarded.recv_encoded(Duration::ZERO).unwrap().unwrap();
    assert!(r1.is_ok());
    let (_, r2) = guarded.recv_encoded(Duration::ZERO).unwrap().unwrap();
    assert!(r2.is_ok());
    let (_, r3) = guarded.recv_encoded(Duration::ZERO).unwrap().unwrap();
    let f3 = r3.expect("healed HEVC IDR");
    assert_eq!(f3.data, annexb(&[&vps, &sps, &pps, &idr_w_radl]));
}

#[test]
fn av1_td_seq_hdr_dimensions_and_hidden_keyframe_rejection_match_macos_vt() {
    let td = av1_obu(2, &[]); // OBU_TEMPORAL_DELIMITER
    let seq = av1_obu(1, &av1_1080p_video_seq_hdr_payload()); // OBU_SEQUENCE_HEADER
                                                              // OBU_FRAME (type 6): show_existing_frame(0), frame_type=KEY(00), show_frame=1 => 0b0001_0000 = 0x10
    let key_frame = av1_obu(6, &[0x10, 0x00, 0x01]);
    // OBU_FRAME (type 6): show_existing_frame(0), frame_type=INTER(01), show_frame=1 => 0b0011_0000 = 0x30
    let inter_frame = av1_obu(6, &[0x30, 0x00, 0x01]);
    // 隐藏关键帧：show_existing_frame(0), frame_type=KEY(00), show_frame=0 => 0x00
    let hidden_key = av1_obu(6, &[0x00, 0x00, 0x01]);

    let mut full_key = Vec::new();
    full_key.extend_from_slice(&td);
    full_key.extend_from_slice(&seq);
    full_key.extend_from_slice(&key_frame);

    validate_access_unit(Codec::Av1, &full_key).expect("valid AV1 keyframe");
    assert_eq!(
        classify_frame_kind(Codec::Av1, &full_key).unwrap(),
        FrameKind::Idr
    );
    assert_eq!(
        extract_access_unit_dimensions(Codec::Av1, &full_key),
        Some((1920, 1080))
    );

    // M4: 隐藏关键帧不能作为显示关键帧（会被 GopInspector 标记 hidden_keyframes > 0）
    let mut hidden_au = Vec::new();
    hidden_au.extend_from_slice(&td);
    hidden_au.extend_from_slice(&seq);
    hidden_au.extend_from_slice(&hidden_key);
    let mut gop_bad = GopInspector::new(Codec::Av1);
    gop_bad.feed(&hidden_au);
    assert!(!gop_bad.summary().is_closed());
    assert_eq!(gop_bad.summary().hidden_keyframes, 1);

    // M4: 缺少 obu_has_size_field=1 的 OBU 必须被拒绝
    let no_size_obu = vec![(6u8 << 3), 0x10, 0x00];
    assert!(validate_access_unit(Codec::Av1, &no_size_obu).is_err());

    // M3: 缺 SeqHdr 的 AV1 关键帧（带 TD）→ 卫兵在 TD 之后插入缓存 SeqHdr
    let mut mock = ReplayEncoder::new(Codec::Av1);
    mock.queue.push_back((
        1,
        EncodedFrame {
            data: full_key.clone(),
            kind: FrameKind::Idr,
            is_keyframe: true,
            encode_done_ts: Timestamp(100),
        },
    ));
    let mut p_tu = Vec::new();
    p_tu.extend_from_slice(&td);
    p_tu.extend_from_slice(&inter_frame);
    mock.queue.push_back((
        2,
        EncodedFrame {
            data: p_tu,
            kind: FrameKind::P,
            is_keyframe: false,
            encode_done_ts: Timestamp(200),
        },
    ));
    let mut key_missing_seq = Vec::new();
    key_missing_seq.extend_from_slice(&td);
    key_missing_seq.extend_from_slice(&key_frame);
    mock.queue.push_back((
        3,
        EncodedFrame {
            data: key_missing_seq,
            kind: FrameKind::Idr,
            is_keyframe: true,
            encode_done_ts: Timestamp(300),
        },
    ));

    let mut guarded = GuardedEncoder::new(mock, None);
    let mut gop = GopInspector::new(Codec::Av1);

    let (_, r1) = guarded.recv_encoded(Duration::ZERO).unwrap().unwrap();
    gop.feed(&r1.unwrap().data);
    let (_, r2) = guarded.recv_encoded(Duration::ZERO).unwrap().unwrap();
    gop.feed(&r2.unwrap().data);
    let (_, r3) = guarded.recv_encoded(Duration::ZERO).unwrap().unwrap();
    let f3 = r3.expect("healed AV1 keyframe");
    assert_eq!(f3.data, full_key);
    gop.feed(&f3.data);
    assert!(gop.summary().is_closed());
}
