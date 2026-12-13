//! 需要真实 AMD GPU + System32 `amfrt64.dll` 的真机集成用例（`#[ignore]`，在 AMD Windows 机器上执行：
//! `cargo test -p rc-decode-amf -- --ignored`）。纯逻辑用例见 `state_machine_tests.rs` / `diag_tests.rs`。

use std::sync::atomic::Ordering;

use rc_decode::{DecodeOutput, Decoder};
use rc_encode::Codec;
use rc_types::{FrameKind, Resolution, Timestamp};

use super::*;

fn cfg(codec: Codec) -> AmfDecoderConfig {
    AmfDecoderConfig {
        codec,
        frame_size: Resolution::new(1920, 1080),
        max_resolution: Resolution::new(4096, 4096),
    }
}

fn epoch() -> u64 {
    rc_d3d11::DECODER_EPOCH.load(Ordering::Relaxed)
}

#[test]
#[ignore = "需要真实 AMD GPU"]
fn contract_state_without_gpu_stream() {
    let mut d = AmfDecoder::new(cfg(Codec::Hevc)).expect("创建 AMD AMF 解码器");
    assert!(!d.supports_pipelined_decode());
    assert_eq!(d.in_flight_count(), 0);
    assert!(d.needs_keyframe(), "入会后未解出 IDR 前应等关键帧");
    // 等关键帧期间 P 帧被拒收
    let out = d
        .decode(&[0, 0, 0, 1, 0x02, 0x01], FrameKind::P, Timestamp(0))
        .unwrap();
    assert!(matches!(out, DecodeOutput::NeedKeyframe));
    // 空包不送 AMF
    assert!(matches!(
        d.decode(&[], FrameKind::Idr, Timestamp(0)).unwrap(),
        DecodeOutput::NeedKeyframe
    ));
    // 垃圾 IDR：不 panic、不留孤儿输出
    let _ = d.decode(&[1, 2, 3, 4, 5, 6, 7, 8], FrameKind::Idr, Timestamp(0));
    d.flush().unwrap();
    assert!(d.needs_keyframe(), "flush 后必须等关键帧");
}

#[test]
#[ignore = "需要真实 AMD GPU"]
fn drop_bumps_epoch_and_create_destroy_cycles_are_clean() {
    let before = epoch();
    for _ in 0..5 {
        let d = AmfDecoder::new(cfg(Codec::Hevc)).expect("创建 AMD AMF 解码器");
        drop(d);
    }
    assert!(epoch() >= before + 5, "每次 Drop 都应 bump_decoder_epoch");
}

#[test]
#[ignore = "需要真实 AMD GPU"]
fn decoder_is_send_and_drops_on_another_thread() {
    let d = AmfDecoder::new(cfg(Codec::H264)).expect("创建 AMD AMF 解码器");
    std::thread::spawn(move || drop(d))
        .join()
        .expect("跨线程 Drop 不得 panic");
}
