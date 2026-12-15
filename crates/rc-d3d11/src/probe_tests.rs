use super::*;

fn sample_adapters() -> Vec<HardwareAdapterDesc> {
    vec![
        HardwareAdapterDesc {
            vendor_id: 0x8086,
            device_id: 0xA7A0,
            sub_sys_id: 0x1001,
            revision: 4,
            luid: 0x100,
            description: "Intel(R) Iris(R) Xe Graphics".to_string(),
            dedicated_video_memory_bytes: 128 * 1024 * 1024,
            has_outputs: true,
            is_primary: true,
            ordinal: 0,
        },
        HardwareAdapterDesc {
            vendor_id: 0x10DE,
            device_id: 0x28E0,
            sub_sys_id: 0x2001,
            revision: 0xA1,
            luid: 0x200,
            description: "NVIDIA GeForce RTX 4060 Laptop GPU".to_string(),
            dedicated_video_memory_bytes: 8 * 1024 * 1024 * 1024,
            has_outputs: false,
            is_primary: false,
            ordinal: 0,
        },
        HardwareAdapterDesc {
            vendor_id: 0x10DE,
            device_id: 0x28E0,
            sub_sys_id: 0x2001,
            revision: 0xA1,
            luid: 0x300,
            description: "NVIDIA GeForce RTX 4060 Laptop GPU".to_string(),
            dedicated_video_memory_bytes: 8 * 1024 * 1024 * 1024,
            has_outputs: false,
            is_primary: false,
            ordinal: 1,
        },
    ]
}

#[test]
fn match_adapter_none_selects_primary_without_fallback() {
    let adapters = sample_adapters();
    assert_eq!(match_adapter_index(&adapters, None), (Some(0), false));
    assert_eq!(match_adapter_index(&[], None), (None, false));
}

#[test]
fn match_adapter_exact_ordinal_distinguishes_duplicate_gpus() {
    let adapters = sample_adapters();
    let sel_second = adapters[2].selector();
    assert_eq!(
        match_adapter_index(&adapters, Some(&sel_second)),
        (Some(2), false)
    );
    assert_eq!(
        adapters[2].display_label(true),
        "NVIDIA GeForce RTX 4060 Laptop GPU #2"
    );
    assert_eq!(
        adapters[0].display_label(false),
        "Intel(R) Iris(R) Xe Graphics"
    );
}

#[test]
fn match_adapter_relaxes_subsys_and_falls_back_when_offline() {
    let adapters = sample_adapters();
    let relaxed = AdapterSelector {
        vendor_id: 0x10DE,
        device_id: 0x28E0,
        sub_sys_id: 0x9999,
        revision: 0,
        description: "NVIDIA GeForce RTX 4060 Laptop GPU".to_string(),
        ordinal: 0,
    };
    assert_eq!(
        match_adapter_index(&adapters, Some(&relaxed)),
        (Some(1), false)
    );

    let missing = AdapterSelector {
        vendor_id: 0x1002,
        device_id: 0x744C,
        sub_sys_id: 0,
        revision: 0,
        description: "AMD Radeon RX 7900 XTX".to_string(),
        ordinal: 0,
    };
    assert_eq!(
        match_adapter_index(&adapters, Some(&missing)),
        (Some(0), true)
    );
}

fn raw_candidate(
    vendor_id: u32,
    device_id: u32,
    luid: u64,
    description: &str,
    has_outputs: bool,
    dxgi_flags: u32,
    d3dkmt_adapter_type: Option<u32>,
) -> RawAdapterCandidate {
    RawAdapterCandidate {
        vendor_id,
        device_id,
        sub_sys_id: 0x8A1A_103C,
        revision: 0x0C,
        luid,
        description: description.to_string(),
        dedicated_video_memory_bytes: 128 * 1024 * 1024,
        has_outputs,
        dxgi_flags,
        d3dkmt_adapter_type,
    }
}

#[test]
fn adapter_type_filter_rejects_iddcx_software_display_only_and_compute_only() {
    use crate::adapter_filter::{
        is_render_hardware_adapter_type, should_include_hardware_adapter,
        ADAPTER_TYPE_INDIRECT_DISPLAY_DEVICE, ADAPTER_TYPE_RENDER_SUPPORTED,
        ADAPTER_TYPE_SOFTWARE_DEVICE,
    };

    // 真机实测位掩码：IddCx 虚拟显示（USB Mobile Monitor / GameViewer）与 Microsoft Basic Render
    assert!(!is_render_hardware_adapter_type(0x0342));
    assert!(!is_render_hardware_adapter_type(0x0105));
    // 真机实测位掩码：Intel UHD Graphics 物理核显与 RTX 3080 Ti 物理独显
    assert!(is_render_hardware_adapter_type(0x232B));
    assert!(is_render_hardware_adapter_type(0x2313));

    // 边界位掩码：声称支持渲染的 IddCx、仅显示驱动、MCDM ComputeOnly、纯软件设备均须剔除
    assert!(!is_render_hardware_adapter_type(
        ADAPTER_TYPE_RENDER_SUPPORTED | ADAPTER_TYPE_INDIRECT_DISPLAY_DEVICE
    ));
    assert!(!is_render_hardware_adapter_type(
        ADAPTER_TYPE_RENDER_SUPPORTED | ADAPTER_TYPE_SOFTWARE_DEVICE
    ));
    assert!(!is_render_hardware_adapter_type(0x0002)); // DisplaySupported only
    assert!(!is_render_hardware_adapter_type(0x0800)); // ComputeOnly (MCDM)

    // 无头纯渲染物理卡（DisplaySupported=0）与 Hyper-V GPU-PV（Paravirtualized=1）须保留
    assert!(is_render_hardware_adapter_type(
        ADAPTER_TYPE_RENDER_SUPPORTED
    ));
    assert!(is_render_hardware_adapter_type(
        ADAPTER_TYPE_RENDER_SUPPORTED | (1 << 7)
    ));

    // DXGI 软件标志短路优先生效；内核查询不可用（None）时 fail-open 保留
    let sw_flag = DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32;
    assert!(!should_include_hardware_adapter(sw_flag, None));
    assert!(!should_include_hardware_adapter(sw_flag, Some(0x232B)));
    assert!(should_include_hardware_adapter(0, None));
    assert!(!should_include_hardware_adapter(0, Some(0x0342)));
    assert!(should_include_hardware_adapter(0, Some(0x232B)));
}

#[test]
fn build_hardware_adapter_descs_filters_iddcx_even_when_iddcx_is_first_with_output() {
    // 复现测试机 5 适配器拓扑，并把两条 IddCx 虚拟屏放在最前且带输出，验证不会被误选为主卡或产生 #1/#2/#3
    let raw = vec![
        raw_candidate(
            0x8086,
            0x4688,
            0x0001_AD4C,
            "Intel(R) UHD Graphics",
            true,
            0,
            Some(0x0342),
        ),
        raw_candidate(
            0x8086,
            0x4688,
            0x0001_A8EE,
            "Intel(R) UHD Graphics",
            true,
            0,
            Some(0x0342),
        ),
        raw_candidate(
            0x10DE,
            0x2460,
            0x0001_208E,
            "NVIDIA GeForce RTX 3080 Ti Laptop GPU",
            false,
            0,
            Some(0x2313),
        ),
        raw_candidate(
            0x8086,
            0x4688,
            0x0001_1D54,
            "Intel(R) UHD Graphics",
            true,
            0,
            Some(0x232B),
        ),
        raw_candidate(
            0x1414,
            0x008C,
            0x0001_1FFC,
            "Microsoft Basic Render Driver",
            false,
            DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32,
            Some(0x0105),
        ),
    ];

    let list = build_hardware_adapter_descs(raw);
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].luid, 0x0001_208E);
    assert!(!list[0].is_primary);
    assert_eq!(list[0].ordinal, 0);
    assert_eq!(list[1].luid, 0x0001_1D54);
    assert!(list[1].is_primary);
    assert_eq!(list[1].ordinal, 0);

    // 兼容旧版 ui-prefs.json：此前选过 "Intel(R) UHD Graphics #3" (ordinal=2) 升级后应无感落回唯一物理核显，不报离线回退
    let legacy_intel_3 = AdapterSelector {
        vendor_id: 0x8086,
        device_id: 0x4688,
        sub_sys_id: 0x8A1A_103C,
        revision: 0x0C,
        description: "Intel(R) UHD Graphics".to_string(),
        ordinal: 2,
    };
    assert_eq!(
        match_adapter_index(&list, Some(&legacy_intel_3)),
        (Some(1), false)
    );
}

#[test]
fn build_hardware_adapter_descs_preserves_dual_identical_physical_gpus_and_dedups_same_luid() {
    let raw = vec![
        raw_candidate(
            0x10DE,
            0x2684,
            0xA001,
            "NVIDIA GeForce RTX 4090",
            false,
            0,
            Some(0x2313),
        ),
        raw_candidate(
            0x10DE,
            0x2684,
            0xA002,
            "NVIDIA GeForce RTX 4090",
            false,
            0,
            Some(0x2313),
        ),
        // 模拟异常驱动重复上报同一 LUID 0xA002 且第二条携带输出：应去重并合并 has_outputs
        raw_candidate(
            0x10DE,
            0x2684,
            0xA002,
            "NVIDIA GeForce RTX 4090",
            true,
            0,
            Some(0x2313),
        ),
    ];

    let list = build_hardware_adapter_descs(raw);
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].luid, 0xA001);
    assert_eq!(list[0].ordinal, 0);
    assert!(!list[0].is_primary);
    assert_eq!(list[1].luid, 0xA002);
    assert_eq!(list[1].ordinal, 1);
    assert!(list[1].has_outputs);
    assert!(list[1].is_primary);
}

#[test]
fn build_hardware_adapter_descs_handles_headless_and_software_only_vm() {
    // 无物理显示器的无头双卡主机（仅 IddCx 虚拟屏带输出）：IddCx 过滤后首张物理卡为主卡
    let headless = build_hardware_adapter_descs(vec![
        raw_candidate(
            0x8086,
            0x4688,
            0x1AD4C,
            "Intel(R) UHD Graphics",
            true,
            0,
            Some(0x0342),
        ),
        raw_candidate(
            0x10DE,
            0x2460,
            0x1208E,
            "NVIDIA GeForce RTX 3080 Ti Laptop GPU",
            false,
            0,
            Some(0x2313),
        ),
        raw_candidate(
            0x8086,
            0x4688,
            0x11D54,
            "Intel(R) UHD Graphics",
            false,
            0,
            Some(0x232B),
        ),
    ]);
    assert_eq!(headless.len(), 2);
    assert_eq!(headless[0].luid, 0x1208E);
    assert!(headless[0].is_primary);
    assert!(!headless[1].is_primary);

    // 无物理显卡的纯软件 VM（仅 Basic Render + IddCx）：返回空表，干净回落软件模式
    let sw_vm = build_hardware_adapter_descs(vec![
        raw_candidate(
            0x1414,
            0x008C,
            0x11FFC,
            "Microsoft Basic Render Driver",
            false,
            DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32,
            Some(0x0105),
        ),
        raw_candidate(
            0x8086,
            0x4688,
            0x1AD4C,
            "Virtual Display",
            true,
            0,
            Some(0x0342),
        ),
    ]);
    assert!(sw_vm.is_empty());
}

#[test]
fn list_hardware_adapters_live_invariants() {
    use std::collections::HashSet;
    use windows::Win32::Foundation::LUID;

    let adapters = list_hardware_adapters();
    let primary = probe_primary_adapter_info();
    if adapters.is_empty() {
        assert!(primary.is_none());
        return;
    }

    assert_eq!(
        adapters.iter().filter(|a| a.is_primary).count(),
        1,
        "非空物理显卡列表必须且只能有一张主显示卡"
    );
    let primary_desc = adapters.iter().find(|a| a.is_primary).expect("primary");
    let primary_info = primary.expect("非空列表时 probe_primary_adapter_info 必须命中");
    assert_eq!(
        primary_info.luid, primary_desc.luid,
        "probe_primary_adapter_info 与 list_hardware_adapters 主卡 LUID 必须一致"
    );
    if let Ok(shared) = crate::SharedDevice::get() {
        if shared.kind() == DeviceKind::Hardware {
            assert_eq!(
                shared.adapter_info().luid,
                primary_desc.luid,
                "SharedDevice::get() 主硬件设备必须与 list_hardware_adapters 主卡 LUID 一致"
            );
        }
    }

    let mut seen = HashSet::new();
    for a in &adapters {
        eprintln!(
            "  [live gpu] {} (0x{:04x}:0x{:04x}, luid=0x{:016x}, outputs={}, primary={}, ordinal={})",
            a.description,
            a.vendor_id,
            a.device_id,
            a.luid,
            a.has_outputs,
            a.is_primary,
            a.ordinal
        );
        if a.luid != 0 {
            assert!(
                seen.insert(a.luid),
                "list_hardware_adapters 不得包含重复 LUID：0x{:016x}",
                a.luid
            );
            let luid = LUID {
                LowPart: a.luid as u32,
                HighPart: (a.luid >> 32) as u32 as i32,
            };
            if let Some(bits) = crate::adapter_filter::query_adapter_type_bits(luid) {
                assert!(
                    crate::adapter_filter::is_render_hardware_adapter_type(bits),
                    "返回适配器 {} (LUID=0x{:016x}) 类型位 0x{:04x} 必须为可渲染硬件卡",
                    a.description,
                    a.luid,
                    bits
                );
            }
        }
    }
}
