use super::*;

#[test]
fn input_subtype_follows_the_codec() {
    assert_eq!(input_subtype(Codec::H264), MFVideoFormat_H264);
    assert_eq!(input_subtype(Codec::Hevc), MFVideoFormat_HEVC);
    assert_eq!(input_subtype(Codec::Av1), MFVideoFormat_AV1);
}

#[test]
fn decode_measure_requires_dxgi_surface_and_low_cpu_ratio() {
    // 1) 系统内存软解（dxgi_frames == 0）：即使 CPU 时间低也绝不能误判走显卡
    let sysmem_only = DecodeMeasure {
        calls: 60,
        dxgi_frames: 0,
        wall: Duration::from_millis(120),
        cpu: Duration::from_millis(10),
    };
    assert!(!sysmem_only.runs_off_cpu());

    // 1.5) 仅极少数偶发帧走 DXGI（不足半数）：仍按软件档拒绝
    let minority_dxgi = DecodeMeasure {
        calls: 60,
        dxgi_frames: 5,
        wall: Duration::from_millis(120),
        cpu: Duration::from_millis(10),
    };
    assert!(!minority_dxgi.runs_off_cpu());

    // 2) 真 DXVA 硬解：IMFDXGIBuffer 产出且含批末 GPU 排空等待的 wall 明显高于 CPU
    let real_dxva = DecodeMeasure {
        calls: 60,
        dxgi_frames: 60,
        wall: Duration::from_millis(130),
        cpu: Duration::from_millis(24),
    };
    assert!(real_dxva.runs_off_cpu());

    // 3) 超快显卡（如高端独显）：总 CPU 不足 20ms 节拍门槛且走 DXGI 表面
    let ultra_fast_gpu = DecodeMeasure {
        calls: 60,
        dxgi_frames: 60,
        wall: Duration::from_millis(25),
        cpu: Duration::from_millis(15),
    };
    assert!(ultra_fast_gpu.runs_off_cpu());

    // 4) 挂 D3D11 壳子的 CPU 软解（如旧卡 HEVCVideoExtension 回退 CPU）：CPU 接近 wall 且远超 20ms
    let cpu_wrapped_dxgi = DecodeMeasure {
        calls: 60,
        dxgi_frames: 60,
        wall: Duration::from_millis(420),
        cpu: Duration::from_millis(405),
    };
    assert!(!cpu_wrapped_dxgi.runs_off_cpu());
}

/// 实机：三种 codec 的解码器各自能不能配起来（没有的 codec 允许失败，但不许 panic）。
/// `cargo test -p rc-decode-mf probe_all_codecs -- --ignored --nocapture`
#[test]
#[ignore]
fn probe_all_codecs() {
    let _com =
        rc_win32core::ComApartment::init(rc_win32core::ApartmentModel::MultiThreaded).expect("COM");
    let _ = SharedDevice::get().expect("D3D11");
    for codec in [Codec::H264, Codec::Hevc, Codec::Av1] {
        match probe_decoder(codec) {
            Ok(info) => eprintln!(
                "{codec:?}: {} ({})",
                info.mft,
                if info.hardware { "硬件" } else { "软件" }
            ),
            Err(err) => eprintln!("{codec:?}: 不可用（{err}）"),
        }
    }
}
