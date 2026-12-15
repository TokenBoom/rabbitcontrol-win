//! probe-caps：跑一次轻量硬件编解码探测并把结果写进磁盘缓存（`hardware-caps-win-v5.json`、`hardware-caps-win-v5-store.json` 与 `hardware-caps-cache.json`）。
//!
//! 主界面在缓存缺失或切换显卡时以子进程方式调用本命令：真探测要在显卡驱动 / MFT 里
//! 跑 3-6 秒并留下几百 MB 的驻留堆，放进子进程跑完即退，主进程只读缓存、
//! 待机时不加载媒体栈。给主进程的探测结果消费方（能力上报、编解码选型）
//! 提供「缓存一定就绪」的保证。

use std::process::ExitCode;

fn to_adapter_selector(
    sel: Option<&rc_appcore::local_prefs::GpuSelector>,
) -> Option<rc_platform_win::AdapterSelector> {
    sel.map(|s| rc_platform_win::AdapterSelector {
        vendor_id: s.vendor_id,
        device_id: s.device_id,
        sub_sys_id: s.sub_sys_id,
        revision: s.revision,
        description: s.description.clone(),
        ordinal: s.ordinal,
    })
}

pub(crate) fn run() -> ExitCode {
    // 同步读取用户配置的编码/解码显卡偏好，确保子进程严格探测目标显卡组合。
    let local = rc_appcore::local_prefs::LocalPrefs::load_from(
        &rc_appcore::local_prefs::LocalPrefs::path(),
    );
    let _ = rc_platform_win::apply_gpu_preferences(
        to_adapter_selector(local.encode_gpu.as_ref()),
        to_adapter_selector(local.decode_gpu.as_ref()),
    );
    // 平台注册：缓存条目的静帧细化能力取自 provider（这里必须先注册）。
    rc_platform_win::register_all();
    let caps = rc_platform_win::media_caps::probe();
    let saved = rc_platform_win::media_caps::save_caps_to_core_cache(&caps);
    println!(
        "probe-caps 完成：encode {} 档 / decode {} 档，{}",
        caps.encode.len(),
        caps.decode.len(),
        if saved {
            "已写入 hardware-caps-win-v5.json"
        } else {
            "已跳过写缓存（非 Auto 编解码覆盖或写盘失败）"
        }
    );
    if saved {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
