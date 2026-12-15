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
