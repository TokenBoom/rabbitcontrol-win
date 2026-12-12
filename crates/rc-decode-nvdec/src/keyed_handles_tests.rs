use super::*;

#[test]
fn keyed_handles_register_lazily_once_and_drain_all() {
    let mut h: KeyedHandles<u32> = KeyedHandles::new();
    let mut made = 0;
    for _ in 0..3 {
        let v = h
            .get_or_insert_with::<()>(0xA, || {
                made += 1;
                Ok(11)
            })
            .unwrap();
        assert_eq!(*v, 11);
    }
    assert_eq!(made, 1, "同一指针只注册一次");
    h.get_or_insert_with::<()>(0xB, || Ok(22)).unwrap();
    assert_eq!(h.len(), 2);
    // 失败不入表
    assert!(h.get_or_insert_with(0xC, || Err("x")).is_err());
    assert_eq!(h.len(), 2);
    let mut drained = h.drain();
    drained.sort();
    assert_eq!(drained, vec![11, 22]);
    assert!(h.is_empty());
    // 重建后同地址重新注册（不会命中旧句柄）
    let v = h.get_or_insert_with::<()>(0xA, || Ok(33)).unwrap();
    assert_eq!(*v, 33);
}
