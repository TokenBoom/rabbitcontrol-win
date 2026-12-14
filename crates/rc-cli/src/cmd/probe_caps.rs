//! probe-caps：跑一次真编解码探测并把结果写进磁盘缓存（`hardware-caps-win-v3.json` 与 `hardware-caps-cache.json`）。
//!
//! 主界面在缓存缺失时以子进程方式调用本命令：真探测要在显卡驱动 / MFT 里
//! 跑 3-6 秒并留下几百 MB 的驻留堆，放进子进程跑完即退，主进程只读缓存、
//! 待机时不加载媒体栈。给主进程的探测结果消费方（能力上报、编解码选型）
//! 提供「缓存一定就绪」的保证。

use std::process::ExitCode;

pub(crate) fn run() -> ExitCode {
    // 平台注册：缓存条目的静帧细化能力取自 provider（这里必须先注册）。
    rc_platform_win::register_all();
    let caps = rc_platform_win::media_caps::probe();
    let saved = rc_platform_win::media_caps::save_caps_to_core_cache(&caps);
    println!(
        "probe-caps 完成：encode {} 档 / decode {} 档，{}",
        caps.encode.len(),
        caps.decode.len(),
        if saved {
            "已写入 hardware-caps-win-v3.json"
        } else {
            "已跳过写缓存（非 Auto 编码覆盖或写盘失败）"
        }
    );
    if saved {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
