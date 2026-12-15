use std::sync::Arc;

use super::{DecodePinSlot, EncodePinSlot};

#[test]
fn decode_pin_slot_prevents_stale_drop_from_clobbering_new_session() {
    let slot = DecodePinSlot::new();
    let dev_a = Arc::new("gpu-a");
    let dev_b = Arc::new("gpu-b");

    let (gen_a, prev) = slot.pin(Arc::clone(&dev_a));
    assert!(prev.is_none());
    assert_eq!(slot.current().as_deref(), Some(&"gpu-a"));

    // 新会话在旧会话析构前接管
    let (gen_b, replaced) = slot.pin(Arc::clone(&dev_b));
    assert_ne!(gen_a, gen_b);
    assert_eq!(replaced.as_deref(), Some(&"gpu-a"));
    assert_eq!(slot.current().as_deref(), Some(&"gpu-b"));

    // 旧会话延迟 Drop 不得误清 gen_b
    assert!(slot.unpin(gen_a).is_none());
    assert_eq!(slot.current().as_deref(), Some(&"gpu-b"));

    // 新会话正常退出才释放
    let removed = slot.unpin(gen_b);
    assert_eq!(removed.as_deref(), Some(&"gpu-b"));
    assert!(slot.current().is_none());
}

#[test]
fn encode_pin_slot_shares_device_across_concurrent_streams_and_releases_on_zero() {
    let slot = EncodePinSlot::new();
    let dev_a = Arc::new("enc-a");
    let dev_b = Arc::new("enc-b");

    assert!(slot.try_acquire_existing().is_none());
    let (gen1, chosen1, redundant1) = slot.install_or_join(Arc::clone(&dev_a));
    assert!(redundant1.is_none());
    assert_eq!(*chosen1, "enc-a");

    // 并发竞争 install_or_join 必须复用已有设备并返回多余候选供锁外释放
    let (gen2, chosen2, redundant2) = slot.install_or_join(Arc::clone(&dev_b));
    assert_eq!(gen2, gen1);
    assert_eq!(*chosen2, "enc-a");
    assert_eq!(redundant2.as_deref(), Some(&"enc-b"));

    // 第三路窗口采集直接复用
    let (gen3, chosen3) = slot.try_acquire_existing().expect("existing");
    assert_eq!(gen3, gen1);
    assert_eq!(*chosen3, "enc-a");

    // 前两路释放后槽位仍保持活跃
    assert!(slot.release(gen1).is_none());
    assert!(slot.release(gen2).is_none());
    assert_eq!(slot.current().as_deref(), Some(&"enc-a"));

    // 错代际释放不生效
    assert!(slot.release(gen1 + 999).is_none());
    assert_eq!(slot.current().as_deref(), Some(&"enc-a"));

    // 最后一路归零后清空槽位
    let removed = slot.release(gen3);
    assert_eq!(removed.as_deref(), Some(&"enc-a"));
    assert!(slot.current().is_none());

    // 下一轮新会话可以切到新设备
    let (gen_next, chosen_next, redundant_next) = slot.install_or_join(Arc::clone(&dev_b));
    assert_ne!(gen_next, gen1);
    assert!(redundant_next.is_none());
    assert_eq!(*chosen_next, "enc-b");
    assert!(slot.release(gen_next).is_some());
}
