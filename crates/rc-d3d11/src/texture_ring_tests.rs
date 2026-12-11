use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use super::*;
use crate::{bump_decoder_epoch, decoder_epoch};

#[test]
fn decoder_epoch_is_monotonic() {
    // 其它测试可能并发自增，只断言单调不减且至少 +1。
    let before = decoder_epoch();
    bump_decoder_epoch();
    let mid = decoder_epoch();
    assert!(mid > before);
    bump_decoder_epoch();
    assert!(decoder_epoch() > mid);
}

#[test]
fn before_rebuild_hook_fires_once_per_rebuild_with_old_textures() {
    // 需要真实 D3D11 设备；无 GPU 环境按本仓惯例跳过。
    let Ok(shared) = SharedDevice::get() else {
        eprintln!("无可用 D3D11 设备，跳过");
        return;
    };
    let mut ring = TextureRing::new(shared);
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(AtomicUsize::new(0));
    let (c, s) = (Arc::clone(&calls), Arc::clone(&seen));
    ring.set_before_rebuild(Box::new(move |old| {
        c.fetch_add(1, Ordering::SeqCst);
        s.store(old.len(), Ordering::SeqCst);
    }));
    // 首次建环：旧环为空，不触发。
    ring.next_target(64, 64).expect("首次建环");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    // 同尺寸复用：不触发。
    for _ in 0..5 {
        ring.next_target(64, 64).expect("复用");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    // 尺寸变化：触发一次，传入 4 张旧纹理。
    ring.next_target(128, 64).expect("重建");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(seen.load(Ordering::SeqCst), TEXTURE_RING_LEN);
}

#[test]
fn rebuild_without_hook_keeps_working() {
    let Ok(shared) = SharedDevice::get() else {
        return;
    };
    let mut ring = TextureRing::new(shared);
    ring.next_target(64, 64).expect("首次建环");
    let t = ring.next_target(32, 32).expect("无钩子重建");
    assert_eq!(TextureRing::texture_size(&t), (32, 32));
}
