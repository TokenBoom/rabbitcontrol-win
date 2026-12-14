use super::*;

#[test]
fn embedded_probe_streams_parse_cleanly_for_all_codecs() {
    for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
        let (res, frames) = decode_probe_stream(codec).expect("embedded stream must parse");
        assert_eq!(res, PROBE_STREAM_RESOLUTION);
        assert_eq!(frames.len(), 60, "{codec:?} must expand 30-frame GOP x2");
        assert!(frames[0].1, "{codec:?} frame 0 must be keyframe");
        assert!(
            frames[30].1,
            "{codec:?} repeated GOP frame 30 must be keyframe"
        );
        assert!(!frames[1].1, "{codec:?} frame 1 must be inter frame");
        assert!(frames.iter().all(|(data, _)| !data.is_empty()));

        match codec {
            Codec::H264 | Codec::Hevc => {
                let first = &frames[0].0;
                assert!(
                    first.starts_with(&[0, 0, 0, 1]) || first.starts_with(&[0, 0, 1]),
                    "{codec:?} keyframe must start with Annex-B start code"
                );
            }
            Codec::Av1 => {
                let obu_type = (frames[0].0[0] >> 3) & 0x0F;
                assert!(
                    obu_type == 1 || obu_type == 2,
                    "AV1 keyframe must begin with Sequence Header or Temporal Delimiter OBU, got {obu_type}"
                );
            }
        }
    }
}

#[test]
fn parse_rcps_stream_rejects_corrupted_headers_and_truncation() {
    assert!(parse_rcps_stream(b"BAD!", 1).is_err());
    assert!(parse_rcps_stream(b"RCPS\x02\x00\x05\xd0\x02\x01\x00", 1).is_err());
    assert!(parse_rcps_stream(
        b"RCPS\x01\x00\x05\xd0\x02\x01\x00\x05\x00\x00\x00\x01\xAA",
        1
    )
    .is_err());
}
