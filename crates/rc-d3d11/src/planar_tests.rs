use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use super::*;

/// 观察 COM 引用计数：AddRef 后立刻 Release，返回 Release 后的计数。
fn refcount(t: &ID3D11Texture2D) -> u32 {
    let raw = t.as_raw();
    // SAFETY: `t` 存活；AddRef/Release 成对调用，净引用计数不变。
    unsafe {
        let vtbl = &*(*(raw as *mut *const windows::core::IUnknown_Vtbl));
        (vtbl.AddRef)(raw);
        (vtbl.Release)(raw)
    }
}

fn device() -> Option<Arc<SharedDevice>> {
    let d = SharedDevice::get().ok();
    if d.is_none() {
        eprintln!("无可用 D3D11 设备，跳过");
    }
    d
}

#[test]
fn guid_is_stable() {
    assert_eq!(
        PLANAR_UV_GUID,
        GUID::from_u128(0x6f3a1c52_9d47_4b8e_a1c3_5e7d20b94f86)
    );
}

#[test]
fn attach_get_roundtrip_and_raw_borrow() {
    let Some(shared) = device() else { return };
    let p = create_planar_pair(&shared, 64, 32).unwrap();
    let uv = planar_uv_of(&p.y).expect("已挂接");
    assert_eq!(uv.as_raw(), p.uv.as_raw());
    drop(uv);
    let before = refcount(&p.y);
    // SAFETY: `p.y` 在调用期间存活。
    let uv2 = unsafe { planar_uv_of_raw(p.y.as_raw()) }.expect("裸指针借用");
    assert_eq!(uv2.as_raw(), p.uv.as_raw());
    drop(uv2);
    assert_eq!(refcount(&p.y), before, "裸指针借用不得改 Y 的引用计数");
    // SAFETY: 空指针被显式拒绝。
    assert!(unsafe { planar_uv_of_raw(std::ptr::null_mut()) }.is_none());
}

#[test]
fn plain_r8_texture_has_no_companion() {
    let Some(shared) = device() else { return };
    let y = create_plane(&shared, 16, 16, DXGI_FORMAT_R8_UNORM, "Y").unwrap();
    assert!(planar_uv_of(&y).is_none());
}

#[test]
fn attach_holds_and_releases_uv_reference() {
    let Some(shared) = device() else { return };
    let y = create_plane(&shared, 16, 16, DXGI_FORMAT_R8_UNORM, "Y").unwrap();
    let uv = create_plane(&shared, 8, 8, DXGI_FORMAT_R8G8_UNORM, "UV").unwrap();
    let base = refcount(&uv);
    attach_planar_uv(&y, &uv).unwrap();
    assert_eq!(refcount(&uv), base + 1, "挂接持一份强引用");
    let got = planar_uv_of(&y).unwrap();
    assert_eq!(refcount(&uv), base + 2, "取出得到一份独立引用");
    drop(got);
    assert_eq!(refcount(&uv), base + 1);
    drop(y);
    // D3D11 可能把资源的最终销毁推迟到命令上下文 Flush 之后：有界重试，避免驱动/调试层差异导致偶发失败。
    let mut settled = refcount(&uv);
    for _ in 0..64 {
        if settled == base {
            break;
        }
        // SAFETY: 共享设备的即时上下文有效；Flush 只提交命令，让延迟销毁的资源得以释放。
        unsafe { shared.context().Flush() };
        std::thread::yield_now();
        settled = refcount(&uv);
    }
    assert_eq!(settled, base, "Y 销毁后挂接引用自动释放");
}

#[test]
fn ring_hook_timing_and_old_frames_keep_uv() {
    let Some(shared) = device() else { return };
    let mut ring = PlanarTextureRing::new(shared);
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(AtomicUsize::new(0));
    let (c, s) = (Arc::clone(&calls), Arc::clone(&seen));
    ring.set_before_rebuild(Box::new(move |old| {
        for p in old {
            assert!(planar_uv_of(&p.y).is_some());
        }
        c.fetch_add(1, Ordering::SeqCst);
        s.store(old.len(), Ordering::SeqCst);
    }));

    let first = ring.next_target(64, 64).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0, "首次建环不触发钩子");
    let uv = planar_uv_of(&first.y).expect("已挂接");
    assert_eq!(uv.as_raw(), first.uv.as_raw());
    for _ in 0..PLANAR_RING_LEN {
        ring.next_target(64, 64).unwrap();
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0, "同尺寸不重建");

    let second = ring.next_target(128, 64).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(seen.load(Ordering::SeqCst), PLANAR_RING_LEN);
    // 旧帧只要 Y 还活着就仍能取到 UV（不因环重建而 Stale）。
    assert!(planar_uv_of(&first.y).is_some());
    assert!(planar_uv_of(&second.y).is_some());
    drop(ring);
    assert!(
        planar_uv_of(&second.y).is_some(),
        "环 Drop 后帧持有者的 Y 仍带 UV"
    );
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
