//! `relay-check` 子命令：验证桌面采集的跨设备中转链路，以及「把指针画进画面」的合成。
//!
//! 桌面采集在独立的 D3D11 设备上，帧经共享纹理搬到全进程共享设备。被控端「采到帧但编码器报错 / 画面不对」时先跑它：
//! 不依赖桌面内容，锁屏时也能跑。

/// 纯灰 (128, 128, 128) 经 BT.709 有限范围转换后的期望值与允许误差。
const EXPECTED_LUMA: i32 = 126;
const EXPECTED_CHROMA: i32 = 128;
const TOLERANCE: i32 = 6;
/// 指针叠加自检里四处亮度的期望值（桌面 / 不透明 / 半透明 / 全透明）和允许误差。
const POINTER_EXPECTED: [i32; 4] = [126, 235, 181, 126];
const POINTER_TOLERANCE: i32 = 12;

/// 运行中转链路自检；像素对得上才算通过。
pub fn run() -> Result<(), String> {
    rc_platform_win::register_all();
    println!("== 桌面采集中转链路自检 ==");
    let (luma, chroma) = rc_capture_win::relay_self_check()?;
    println!(
        "纯灰 128 经「采集专用设备 → 共享纹理 → 共享设备 → NV12」后读回：亮度 {luma}（期望 {EXPECTED_LUMA}）· U {chroma}（期望 {EXPECTED_CHROMA}）"
    );
    if (luma as i32 - EXPECTED_LUMA).abs() > TOLERANCE
        || (chroma as i32 - EXPECTED_CHROMA).abs() > TOLERANCE
    {
        return Err("中转后的像素与写入值对不上（允许误差 ±6）".to_string());
    }
    println!("通过：中转链路正常");

    // 「使用被控端鼠标」：指针当视频处理器的第二路输入、按 alpha 混进画面
    println!("== 指针叠加自检（控制端选「使用被控端鼠标」时走这条路径） ==");
    let samples = rc_capture_win::pointer_overlay_self_check()?;
    let names = ["桌面", "指针不透明", "指针半透明", "指针全透明"];
    for ((name, got), want) in names.iter().zip(samples).zip(POINTER_EXPECTED) {
        println!("  {name}处读回亮度 {got}（期望 {want}）");
    }
    if samples
        .iter()
        .zip(POINTER_EXPECTED)
        .any(|(&got, want)| (i32::from(got) - want).abs() > POINTER_TOLERANCE)
    {
        return Err(
            "指针没有按 alpha 混进画面：这台显卡的视频处理器不支持第二路输入的 alpha 混合（「使用被控端鼠标」时指针会画错）"
                .to_string(),
        );
    }
    println!("通过：指针叠加正常");
    Ok(())
}
