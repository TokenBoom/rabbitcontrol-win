use super::*;

#[test]
fn sas_generation_bitmask_preserves_existing_bits_and_sets_services_bit() {
    assert_eq!(compute_sas_generation_mask(None), 1);
    assert_eq!(compute_sas_generation_mask(Some(0)), 1);
    assert_eq!(compute_sas_generation_mask(Some(1)), 1);
    // 原值为 2（仅 EaseOfAccess）时必须写 3，绝不覆盖成 1
    assert_eq!(compute_sas_generation_mask(Some(2)), 3);
    assert_eq!(compute_sas_generation_mask(Some(3)), 3);
}

#[test]
fn programdata_logs_dir_points_to_rabbitcontrol_logs() {
    let dir = programdata_logs_dir();
    assert!(dir.ends_with(Path::new("RabbitControl").join("logs")));
}
