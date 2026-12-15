use super::*;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0, D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
    D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
};

#[test]
fn in_flight_texture_set_tracks_duplicate_and_raii_release() {
    let set = Arc::new(InFlightTextureSet::new());
    assert!(set.acquire(0).is_none());
    assert!(!set.contains(0));

    let g1 = set.acquire(0x1000).expect("first acquire");
    let g2 = set.acquire(0x1000).expect("duplicate acquire");
    assert!(set.contains(0x1000));
    assert_eq!(set.active_count(), 2);

    drop(g1);
    assert!(
        set.contains(0x1000),
        "dropping one guard must keep duplicate active"
    );
    assert_eq!(set.active_count(), 1);

    drop(g2);
    assert!(!set.contains(0x1000));
    assert_eq!(set.active_count(), 0);
}

#[test]
fn in_flight_texture_set_caps_without_blocking() {
    let set = Arc::new(InFlightTextureSet::new());
    let mut guards = Vec::new();
    for i in 1..=InFlightTextureSet::CAPACITY {
        guards.push(set.acquire(i * 0x100).expect("within capacity"));
    }
    assert!(
        set.acquire(0xDEAD).is_none(),
        "overflow returns None without blocking"
    );
    guards.pop();
    let reused = set.acquire(0xDEAD).expect("slot freed after drop");
    assert!(set.contains(0xDEAD));
    drop(reused);
    drop(guards);
    assert_eq!(set.active_count(), 0);
}

/// 实机：显卡报哪些硬件解码档、三种主流码流在各级分辨率下建不建得出解码器。
/// `cargo test -p rc-d3d11 video_decoder_on_this_machine -- --ignored --nocapture`
#[test]
#[ignore]
fn video_decoder_on_this_machine() {
    let shared = SharedDevice::get().expect("D3D11");
    let profiles = shared.video_decoder_profiles();
    let name = |guid: &GUID| {
        [
            ("H.264", &D3D11_DECODER_PROFILE_H264_VLD_NOFGT),
            ("HEVC", &D3D11_DECODER_PROFILE_HEVC_VLD_MAIN),
            ("AV1", &D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0),
        ]
        .into_iter()
        .find(|(_, known)| *known == guid)
        .map(|(name, _)| name)
        .unwrap_or("其它")
    };
    eprintln!(
        "设备 {:?}：{} 个能输出 NV12 的解码档（{}）",
        shared.kind(),
        profiles.len(),
        profiles.iter().map(name).collect::<Vec<_>>().join(" / ")
    );
    for (label, profile) in [
        ("H.264", D3D11_DECODER_PROFILE_H264_VLD_NOFGT),
        ("HEVC", D3D11_DECODER_PROFILE_HEVC_VLD_MAIN),
        ("AV1", D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0),
    ] {
        let ladder: Vec<String> = [
            (5120u32, 2880u32),
            (4096, 2304),
            (3840, 2160),
            (2560, 1440),
            (1920, 1080),
        ]
        .into_iter()
        .map(|(w, h)| {
            format!(
                "{w}x{h}={}",
                shared.can_create_video_decoder(&profile, w, h)
            )
        })
        .collect();
        eprintln!("{label}：{}", ladder.join("  "));
    }
}
