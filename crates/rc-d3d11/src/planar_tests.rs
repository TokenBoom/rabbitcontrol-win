use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use super::*;

#[test]
fn registry_register_lookup_unregister() {
    let r: Registry<u32> = Registry::new();
    assert_eq!(r.get(1), None);
    assert_eq!(r.register(1, 10), None);
    assert_eq!(r.get(1), Some(10));
    assert_eq!(r.unregister(1), Some(10));
    assert_eq!(r.get(1), None);
    assert_eq!(r.unregister(1), None);
}

#[test]
fn registry_duplicate_register_overwrites() {
    let r: Registry<u32> = Registry::new();
    r.register(7, 1);
    assert_eq!(r.register(7, 2), Some(1));
    assert_eq!(r.get(7), Some(2));
    assert_eq!(r.len(), 1);
}

#[test]
fn registry_concurrent_register_unregister() {
    let r: Arc<Registry<usize>> = Arc::new(Registry::new());
    let handles: Vec<_> = (0..8usize)
        .map(|t| {
            let r = Arc::clone(&r);
            std::thread::spawn(move || {
                for i in 0..500usize {
                    let key = t * 1000 + i;
                    r.register(key, key);
                    assert_eq!(r.get(key), Some(key));
                    if i % 2 == 0 {
                        assert_eq!(r.unregister(key), Some(key));
                    }
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(r.len(), 8 * 250);
}

#[test]
fn ring_hook_timing_register_and_unregister() {
    let Ok(shared) = SharedDevice::get() else {
        eprintln!("无可用 D3D11 设备，跳过");
        return;
    };
    let mut ring = PlanarTextureRing::new(shared);
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(AtomicUsize::new(0));
    let (c, s) = (Arc::clone(&calls), Arc::clone(&seen));
    ring.set_before_rebuild(Box::new(move |old| {
        // 钩子触发时旧纹理对仍已登记（注销发生在钩子之后）。
        for p in old {
            assert!(planar_uv_of(p.y_raw()).is_some());
        }
        c.fetch_add(1, Ordering::SeqCst);
        s.store(old.len(), Ordering::SeqCst);
    }));

    let first = ring.next_target(64, 64).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "首次建环不触发钩子");
    let uv = planar_uv_of(first.y_raw()).expect("已登记");
    assert_eq!(uv.as_raw(), first.uv.as_raw());
    for _ in 0..PLANAR_RING_LEN {
        ring.next_target(64, 64).unwrap();
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0, "同尺寸不重建");

    let old_y = first.y_raw();
    let second = ring.next_target(128, 64).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(seen.load(Ordering::SeqCst), PLANAR_RING_LEN);
    // 旧登记已注销（`first` 仍持有 Y 纹理，指针不会被复用）。
    assert!(planar_uv_of(old_y).is_none());
    assert!(planar_uv_of(second.y_raw()).is_some());

    let live = second.y_raw();
    drop(ring);
    assert!(planar_uv_of(live).is_none(), "Drop 注销全部登记");
}

#[test]
fn pair_sizes_and_odd_rejected() {
    let Ok(shared) = SharedDevice::get() else {
        eprintln!("无可用 D3D11 设备，跳过");
        return;
    };
    let p = create_planar_pair(&shared, 64, 32).unwrap();
    let mut d = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `p.y` 是有效纹理，`d` 为有效输出槽。
    unsafe { p.y.GetDesc(&mut d) };
    assert_eq!(
        (d.Width, d.Height, d.Format),
        (64, 32, DXGI_FORMAT_R8_UNORM)
    );
    // SAFETY: 同上。
    unsafe { p.uv.GetDesc(&mut d) };
    assert_eq!(
        (d.Width, d.Height, d.Format),
        (32, 16, DXGI_FORMAT_R8G8_UNORM)
    );
    assert!(create_planar_pair(&shared, 63, 32).is_err());
}
