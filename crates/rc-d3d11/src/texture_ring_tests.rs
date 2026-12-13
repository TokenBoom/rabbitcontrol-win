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
    // 尺寸变化：触发一次，传入 4 张旧纹理，并递增 decoder_epoch（对齐 PlanarTextureRing）。
    let epoch_before = decoder_epoch();
    ring.next_target(128, 64).expect("重建");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(seen.load(Ordering::SeqCst), TEXTURE_RING_LEN);
    assert!(
        decoder_epoch() > epoch_before,
        "重建旧环时必须递增 decoder_epoch 以通知渲染器清 srv_cache"
    );
    // A→B→A 切回原尺寸：再次触发并递增 epoch。
    let epoch_mid = decoder_epoch();
    ring.next_target(64, 64).expect("切回原尺寸");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(decoder_epoch() > epoch_mid);
}

#[test]
fn failed_rebuild_clears_old_ring_and_bumps_epoch() {
    let Ok(shared) = SharedDevice::get() else {
        eprintln!("无可用 D3D11 设备，跳过");
        return;
    };
    let mut ring = TextureRing::new(shared);
    let calls = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&calls);
    ring.set_before_rebuild(Box::new(move |_| {
        c.fetch_add(1, Ordering::SeqCst);
    }));
    ring.next_target(64, 64).expect("首次建环");
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // 0x0 纹理创建必失败：旧环已在创建前清空并 bump epoch，不得残留已被钩子处理过的旧纹理。
    let epoch_before = decoder_epoch();
    assert!(ring.next_target(0, 0).is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(ring.ring.is_empty(), "重建失败后不得残留旧纹理");
    assert!(decoder_epoch() > epoch_before);

    // 随后恢复建环：因旧环已空，不再重复触发钩子。
    let t = ring.next_target(64, 64).expect("恢复建环");
    assert_eq!(TextureRing::texture_size(&t), (64, 64));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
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
