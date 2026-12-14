use super::*;

#[test]
fn round_robin_and_reuse_after_lease_drop() {
    let mut ring = SlotRing::<4>::new();
    let (i0, g0) = ring.acquire_free(|_| false).expect("slot 0");
    let (i1, g1) = ring.acquire_free(|_| false).expect("slot 1");
    assert_eq!((i0, i1), (0, 1));
    drop(g0);
    let (i2, _g2) = ring.acquire_free(|_| false).expect("slot 2");
    let (i3, _g3) = ring.acquire_free(|_| false).expect("slot 3");
    let (i4, _g4) = ring.acquire_free(|_| false).expect("reuses slot 0");
    assert_eq!((i2, i3, i4), (2, 3, 0));
    drop(g1);
}

#[test]
fn skips_queued_lease_and_encoder_in_flight_slots() {
    let mut ring = SlotRing::<4>::new();
    let (i0, _g0) = ring.acquire_free(|_| false).expect("slot 0 queued");
    assert_eq!(i0, 0);
    // 模拟槽位 1 已被编码器登记在途（即便它的 SlotLease 已 Drop）
    let (i2, _g2) = ring.acquire_free(|i| i == 1).expect("skips slot 1");
    assert_eq!(i2, 2);
}

#[test]
fn returns_none_when_all_slots_busy_and_recovers_on_drop() {
    let mut ring = SlotRing::<3>::new();
    let (i0, g0) = ring.acquire_free(|_| false).expect("0");
    let (i1, _g1) = ring.acquire_free(|_| false).expect("1");
    assert_eq!((i0, i1), (0, 1));
    // 槽位 2 被编码器占用 → 全部 3 槽均忙，绝不覆写活跃槽位
    assert!(ring.acquire_free(|i| i == 2).is_none());
    assert_eq!(ring.exhausted_drops(), 1);
    assert!(ring.acquire_free(|i| i == 2).is_none());
    assert_eq!(ring.exhausted_drops(), 2);

    // 释放槽位 0 后立即可重新获取且计数归零
    drop(g0);
    let (reused, _g_reused) = ring.acquire_free(|i| i == 2).expect("slot 0 freed");
    assert_eq!(reused, 0);
    assert_eq!(ring.exhausted_drops(), 0);
}

#[test]
fn ring_replacement_isolates_old_lease_drops_from_new_ring() {
    let mut old_ring = SlotRing::<4>::new();
    let (old_idx, old_lease) = old_ring.acquire_free(|_| false).expect("old slot 0");
    assert_eq!(old_idx, 0);

    // 模拟 ensure_pools 重建新环
    let mut new_ring = SlotRing::<4>::new();
    let (new_idx, _new_lease) = new_ring.acquire_free(|_| false).expect("new slot 0");
    assert_eq!(new_idx, 0);

    // 旧帧延迟 Drop 不得清除新环的 slot 0 占位
    drop(old_lease);
    let (next_idx, _next_lease) = new_ring.acquire_free(|_| false).expect("new slot 1");
    assert_eq!(next_idx, 1);
}

#[test]
fn checks_lease_before_in_flight_predicate() {
    let mut ring = SlotRing::<2>::new();
    let (_, _g0) = ring.acquire_free(|_| false).expect("slot 0");
    let mut probed = Vec::new();
    let (idx, _g1) = ring
        .acquire_free(|i| {
            probed.push(i);
            false
        })
        .expect("slot 1");
    assert_eq!(idx, 1);
    // 槽位 0 的 in_use 为 true 时不得冗余查询 in_flight，严格保证先 Acquire(in_use) 再查 in_flight
    assert_eq!(probed, vec![1]);
}
