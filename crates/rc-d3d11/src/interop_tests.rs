use std::time::Duration;

use windows::core::Interface;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIResource1, DXGI_SHARED_RESOURCE_READ};

use super::*;

#[test]
fn open_shared_nt_texture_rejects_invalid_handle() {
    let shared = SharedDevice::get().expect("获取共享 D3D11 设备");
    assert!(shared.open_shared_nt_texture(HANDLE::default()).is_err());
    assert!(shared
        .open_shared_nt_texture(windows::Win32::Foundation::INVALID_HANDLE_VALUE)
        .is_err());
}

#[test]
fn open_isolated_device_by_luid_rejects_zero_and_unknown_luid() {
    assert!(open_isolated_device_by_luid(0).is_err());
    assert!(open_isolated_device_by_luid(0xDEAD_BEEF_CAFE_BABE).is_err());
}

#[test]
fn wait_gpu_query_completes_after_end_and_flush() {
    let shared = SharedDevice::get().expect("获取共享 D3D11 设备");
    let query = create_event_query(&shared.device()).expect("创建 D3D11_QUERY_EVENT");
    let ctx = shared.context();
    unsafe {
        ctx.End(&query);
        ctx.Flush();
    }
    wait_gpu_query(&ctx, &query, Duration::from_secs(2)).expect("GPU 事件查询应在 2 秒内完成");
}

#[test]
fn isolated_luid_device_and_shared_nt_texture_round_trip() {
    let shared = SharedDevice::get().expect("获取共享 D3D11 设备");
    let luid = shared.adapter_info().luid;
    if luid == 0 {
        return;
    }
    let (iso_dev, iso_ctx) =
        open_isolated_device_by_luid(luid).expect("按 SharedDevice 同 LUID 创建独立设备");
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 64,
        Height: 64,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE).0 as u32,
    };
    let mut src_tex = None;
    let create_res = unsafe { iso_dev.CreateTexture2D(&desc, None, Some(&mut src_tex)) };
    let Ok(()) = create_res else {
        // 部分无头 WARP/软件驱动不支持 SHARED_NTHANDLE，允许跳过实机打开
        return;
    };
    let src_tex = src_tex.expect("src_tex");
    let Ok(dxgi_res) = src_tex.cast::<IDXGIResource1>() else {
        return;
    };
    let Ok(nt_handle) = (unsafe {
        dxgi_res.CreateSharedHandle(
            None,
            DXGI_SHARED_RESOURCE_READ.0,
            windows::core::PCWSTR::null(),
        )
    }) else {
        return;
    };
    let query = create_event_query(&iso_dev).expect("iso query");
    unsafe {
        iso_ctx.End(&query);
        iso_ctx.Flush();
    }
    wait_gpu_query(&iso_ctx, &query, Duration::from_secs(2)).expect("iso wait_gpu_query");

    let opened = shared.open_shared_nt_texture(nt_handle);
    unsafe {
        let _ = CloseHandle(nt_handle);
    }
    let opened = opened.expect("SharedDevice 应能经 OpenSharedResource1 打开只读 NT 共享纹理");
    let mut out_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { opened.GetDesc(&mut out_desc) };
    assert_eq!(out_desc.Width, 64);
    assert_eq!(out_desc.Height, 64);
}
