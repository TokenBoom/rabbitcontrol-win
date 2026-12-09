//! mem-probe：分阶段量化「D3D11 设备 + 编解码探测」的驻留内存成本。
//!
//! 回答一个问题：主界面待机时（信令在线、没有会话）的私有内存里，
//! 显卡驱动用户态堆与编解码探测各占多少、探测完成后能不能回落。
//! 数据是同进程前后差值（Working Set 与私有提交），口径与趋势可比。

use std::process::ExitCode;

use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::GetCurrentProcess;

/// 采样一次本进程的内存（字节 → MB），`PM.Extra` 是私有提交。
fn sample(tag: &str) {
    unsafe {
        let mut pmc = PROCESS_MEMORY_COUNTERS_EX {
            cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        let ok = GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS,
            pmc.cb,
        )
        .is_ok();
        if ok {
            let ws = pmc.WorkingSetSize as f64 / (1024.0 * 1024.0);
            let commit = pmc.PrivateUsage as f64 / (1024.0 * 1024.0);
            println!("MEM[{tag}] WS={ws:.1}MB PrivateCommit={commit:.1}MB");
        } else {
            println!("MEM[{tag}] 采样失败");
        }
    }
}

/// 让系统把上一步的分配/释放消化完（驱动清理是异步的）。
fn settle() {
    std::thread::sleep(std::time::Duration::from_millis(2500));
}

pub(crate) fn run() -> ExitCode {
    println!("== mem-probe：媒体侧驻留内存成本分阶段量化 ==");
    sample("1-baseline（无 D3D）");

    // SharedDevice：OnceLock 单例，进程退出统一释放；这里只是触发驱动加载
    let _device = rc_d3d11::SharedDevice::get();
    settle();
    sample("2-d3d-device（共享 D3D11 设备 + 显卡驱动加载）");

    let caps = rc_platform_win::media_caps::probe();
    settle();
    sample("3-after-probe（编解码能力探测：MFT 真建真编真配）");

    // 探测结果自己持有（进程内缓存），显式丢弃探测值看驻留是否回落
    drop(caps);
    // SharedDevice 是进程内单例（OnceLock 持有 Arc）：探针进程退出时统一释放，
    // 这里不额外持有引用。
    settle();
    sample("4-settled（探测值丢弃后）");

    println!("== 结论：阶段 3 与阶段 1 的差 = 媒体侧驻留（驱动 + MFT）；");
    println!("   阶段 4 不回落说明驱动堆随进程驻留，只有退出才释放。 ==");
    ExitCode::SUCCESS
}
