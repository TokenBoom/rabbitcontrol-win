//! DXGI 采集后端诊断自检（静止快照读回、BGRA → NV12 耗时、指针叠加与跨设备中转自检）。
//!
//! 本文件作为 [`super`] 的子模块组织，保持 `dxgi.rs` 聚焦生产采集热路径与三态状态机。

use super::*;

/// 诊断：验证「抓静止快照」这条路径——桌面经视频处理器缩到一半、输出成 BGRA、读回。纯灰 128
/// 的 320×180 桌面正中有一块 64×64 的白方块；缩成 160×90 之后四角该还是 128、正中该是 255。
/// 不依赖桌面内容，锁屏时也能跑。
pub fn still_snapshot_self_check() -> std::result::Result<[[u8; 3]; 2], String> {
    const WIDTH: u32 = 320;
    const HEIGHT: u32 = 180;
    const GRAY: u8 = 128;
    let (out_width, out_height) = (WIDTH / 2, HEIGHT / 2);

    let shared = SharedDevice::get().map_err(|e| e.to_string())?;
    let device = shared.device();
    let video_context: ID3D11VideoContext1 = shared
        .context()
        .cast()
        .map_err(|e| format!("上下文无视频接口：{e}"))?;
    let desktop = create_bgra_texture(&device, WIDTH, HEIGHT, 0).map_err(|e| e.to_string())?;
    // 桌面像素：灰底，正中 64×64 白
    let mut pixels: Vec<u8> = Vec::with_capacity((WIDTH * HEIGHT * 4) as usize);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let white = (128..192).contains(&x) && (58..122).contains(&y);
            pixels.extend_from_slice(&[if white { 255 } else { GRAY }; 3]);
            pixels.push(255);
        }
    }
    let desktop_resource: ID3D11Resource = desktop.cast().map_err(|e| e.to_string())?;
    unsafe {
        shared.context().UpdateSubresource(
            &desktop_resource,
            0,
            None,
            pixels.as_ptr().cast(),
            WIDTH * 4,
            0,
        )
    };
    let frame_rate = DXGI_RATIONAL {
        Numerator: 60,
        Denominator: 1,
    };
    let converter = unsafe {
        create_converter(
            &device,
            &video_context,
            &desktop,
            &[],
            &D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputWidth: WIDTH,
                InputHeight: HEIGHT,
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: frame_rate,
                OutputFrameRate: frame_rate,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                OutputWidth: out_width,
                OutputHeight: out_height,
            },
        )
    }
    .map_err(|e| e.to_string())?;
    let output =
        create_bgra_texture(&device, out_width, out_height, 0).map_err(|e| e.to_string())?;
    let view = create_output_view(&converter, &output).map_err(|e| e.to_string())?;
    let mut staging = None;
    unsafe {
        device.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: out_width,
                Height: out_height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            },
            None,
            Some(&mut staging),
        )
    }
    .map_err(|e| format!("创建读回纹理失败：{e}"))?;
    let staging = staging.ok_or("读回纹理未返回")?;
    unsafe {
        converter.context.VideoProcessorSetOutputColorSpace1(
            &converter.processor,
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        );
    }
    blt_into(&converter, &view, None).map_err(|e| e.to_string())?;
    let frame = unsafe {
        read_back_bgra(
            &shared.context(),
            &output,
            &staging,
            (out_width, out_height),
        )
    }
    .map_err(|e| e.to_string())?;
    let pixel = |x: usize, y: usize| -> [u8; 3] {
        let at = (y * out_width as usize + x) * 4;
        frame.data[at..at + 3].try_into().unwrap()
    };
    Ok([
        pixel(4, 4),
        pixel(out_width as usize / 2, out_height as usize / 2),
    ])
}

/// 诊断：实测一次 BGRA → NV12 视频处理器转换（含缩放）的 GPU 耗时，单位毫秒。
///
/// 连做 `iterations` 次后用事件查询等 GPU 做完，返回（连做时每次耗时，逐次等待时每次耗时，
/// 空载基线）。被控端帧率上不去时用它判断是不是固定功能视频处理器成了瓶颈。
pub fn conversion_gpu_ms(
    input: (u32, u32),
    output: (u32, u32),
    iterations: u32,
) -> Result<(f32, f32, f32)> {
    let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
    let device = shared.device();
    let context = shared.context();
    let video_context: ID3D11VideoContext1 = shared
        .context()
        .cast()
        .map_err(|e| Error::InvalidConfig(format!("上下文无视频接口：{e}")))?;
    let mut bgra = None;
    unsafe {
        device.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: input.0,
                Height: input.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            },
            None,
            Some(&mut bgra),
        )
    }
    .map_err(|e| Error::InvalidConfig(format!("创建输入纹理失败：{e}")))?;
    let bgra = bgra.ok_or_else(|| Error::InvalidConfig("输入纹理未返回".into()))?;
    let nv12_ring = (0..NV12_RING)
        .map(|_| shared.create_nv12_texture(output.0, output.1))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Error::InvalidConfig)?;
    let frame_rate = DXGI_RATIONAL {
        Numerator: 60,
        Denominator: 1,
    };
    let converter = unsafe {
        create_converter(
            &device,
            &video_context,
            &bgra,
            &nv12_ring,
            &D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputWidth: input.0,
                InputHeight: input.1,
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: frame_rate,
                OutputFrameRate: frame_rate,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                OutputWidth: output.0,
                OutputHeight: output.1,
            },
        )?
    };
    let query = rc_d3d11::create_event_query(&device).map_err(Error::InvalidConfig)?;
    let wait_gpu = || -> Result<()> {
        unsafe {
            context.End(&query);
            context.Flush();
        }
        rc_d3d11::wait_gpu_query(&context, &query, Duration::from_secs(2))
            .map_err(Error::InvalidConfig)
    };
    // 与采集后端一样轮转使用帧纹理环
    let mut ring_next = 0;
    let mut convert = || {
        let index = ring_next;
        ring_next = (index + 1) % converter.output_views.len();
        blt_to(&converter, index, None)
    };
    convert()?;
    wait_gpu()?;
    let started = std::time::Instant::now();
    for _ in 0..iterations.max(1) {
        convert()?;
    }
    wait_gpu()?;
    let batched_ms = started.elapsed().as_secs_f32() * 1000.0 / iterations.max(1) as f32;
    // 逐次等待：每次转换后都等 GPU 做完再开始下一次（看单次的真实时延）
    let singles = iterations.div_ceil(4).clamp(1, 30);
    let started = std::time::Instant::now();
    for _ in 0..singles {
        convert()?;
        wait_gpu()?;
    }
    let single_ms = started.elapsed().as_secs_f32() * 1000.0 / singles as f32;
    let started = std::time::Instant::now();
    wait_gpu()?;
    Ok((
        batched_ms,
        single_ms,
        started.elapsed().as_secs_f32() * 1000.0,
    ))
}

/// 诊断：验证「指针叠在画面上」这条合成路径，读回四个位置的亮度：指针不在的地方、指针不透明
/// 的地方、半透明的地方、全透明的地方。纯灰 128 的桌面上叠一张 8×8 的白色指针（左 4 列不
/// 透明、中 3 列 alpha 128、最右一列全透明），按 BT.709 有限范围四处的亮度该是
/// 126 / 235 / 181 / 126 上下。不依赖桌面内容，锁屏时也能跑。
///
/// 四处都对得上才算过：过不了说明这台显卡的视频处理器不按 alpha 混第二路输入，
/// 「使用被控端鼠标」时指针会画错——把它报出来，别让用户以为是自己看花了。
pub fn pointer_overlay_self_check() -> std::result::Result<[u8; 4], String> {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

    const WIDTH: u32 = 320;
    const HEIGHT: u32 = 180;
    const GRAY: u8 = 128;
    // 指针左上角落在 (100, 60)
    const AT: (i32, i32) = (100, 60);

    let shared = SharedDevice::get().map_err(|e| e.to_string())?;
    let device = shared.device();
    let context = shared.context();
    let video_context: ID3D11VideoContext1 = shared
        .context()
        .cast()
        .map_err(|e| format!("上下文无视频接口：{e}"))?;
    let desktop = create_bgra_texture(&device, WIDTH, HEIGHT, 0).map_err(|e| e.to_string())?;
    let gray: Vec<u8> = [GRAY, GRAY, GRAY, 255u8]
        .iter()
        .copied()
        .cycle()
        .take((WIDTH * HEIGHT * 4) as usize)
        .collect();
    let desktop_resource: ID3D11Resource = desktop.cast().map_err(|e| e.to_string())?;
    unsafe {
        context.UpdateSubresource(
            &desktop_resource,
            0,
            None,
            gray.as_ptr().cast(),
            WIDTH * 4,
            0,
        )
    };
    let nv12 = shared
        .create_nv12_texture(WIDTH, HEIGHT)
        .map_err(|e| e.to_string())?;
    let frame_rate = DXGI_RATIONAL {
        Numerator: 60,
        Denominator: 1,
    };
    let converter = unsafe {
        create_converter(
            &device,
            &video_context,
            &desktop,
            std::slice::from_ref(&nv12),
            &D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputWidth: WIDTH,
                InputHeight: HEIGHT,
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: frame_rate,
                OutputFrameRate: frame_rate,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                OutputWidth: WIDTH,
                OutputHeight: HEIGHT,
            },
        )
    }
    .map_err(|e| e.to_string())?;
    // 8×8 的白色指针：左边 4 列不透明、中间 3 列 alpha 128、最后一列全透明（行优先存放）
    let mut bgra = Vec::with_capacity(8 * 8 * 4);
    for _row in 0..8 {
        for col in 0..8 {
            let alpha = match col {
                0..=3 => 255,
                4..=6 => 128,
                _ => 0,
            };
            bgra.extend_from_slice(&[255, 255, 255, alpha]);
        }
    }
    let image = rc_win32core::cursor::CursorImage {
        width: 8,
        height: 8,
        hotspot_x: 0,
        hotspot_y: 0,
        bgra,
    };
    let (view, srv) = upload_pointer(&converter, &image).map_err(|e| e.to_string())?;
    let placement = pointer_placement(
        (8, 8),
        (0, 0),
        AT,
        (WIDTH as i32, HEIGHT as i32),
        (WIDTH as i32, HEIGHT as i32),
    )
    .ok_or("指针落点算不出来")?;
    let overlay = PointerOverlay {
        view,
        srv,
        cursor_size: (8, 8),
        placement,
        rect: RawRect {
            left: AT.0,
            top: AT.1,
            right: AT.0 + 8,
            bottom: AT.1 + 8,
        },
        shape_id: image.shape_id(),
    };
    blt_to(&converter, 0, Some(&overlay)).map_err(|e| e.to_string())?;

    // 读回：NV12 → 暂存纹理 → CPU
    let mut staging = None;
    unsafe {
        device.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: WIDTH,
                Height: HEIGHT,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            },
            None,
            Some(&mut staging),
        )
    }
    .map_err(|e| format!("创建读回暂存纹理失败：{e}"))?;
    let staging = staging.ok_or("读回暂存纹理未返回")?;
    let nv12_resource: ID3D11Resource = nv12.cast().map_err(|e| e.to_string())?;
    let staging_resource: ID3D11Resource = staging.cast().map_err(|e| e.to_string())?;
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    let sample = unsafe {
        context.CopyResource(&staging_resource, &nv12_resource);
        context
            .Map(&staging_resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("读回映射失败：{e}"))?;
        let base = mapped.pData as *const u8;
        let pitch = mapped.RowPitch as usize;
        let luma = |x: i32, y: i32| *base.add(y as usize * pitch + x as usize);
        // 桌面里指针不在的地方 / 指针不透明的那几列 / 半透明的那几列 / 全透明的那一列
        let samples = [
            luma(20, 20),
            luma(AT.0 + 1, AT.1 + 4),
            luma(AT.0 + 5, AT.1 + 4),
            luma(AT.0 + 7, AT.1 + 4),
        ];
        context.Unmap(&staging_resource, 0);
        samples
    };
    Ok(sample)
}

/// 诊断：验证跨设备中转链路（采集专用设备 → 共享纹理 → 共享设备 → NV12）。
///
/// 在采集专用设备上写一张纯灰 BGRA 纹理，走与真实帧完全相同的路径搬到共享设备并转换成
/// NV12，读回中心像素，返回（亮度，U）。不依赖桌面内容，锁屏 / 熄屏时也能跑。
pub fn relay_self_check() -> std::result::Result<(u8, u8), String> {
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

    const WIDTH: u32 = 320;
    const HEIGHT: u32 = 180;
    const GRAY: u8 = 128;

    let mut source = DuplicationSource::new(0).map_err(|e| e.to_string())?;
    let src = create_bgra_texture(&source.device, WIDTH, HEIGHT, 0).map_err(|e| e.to_string())?;
    let pixels: Vec<u8> = [GRAY, GRAY, GRAY, 255u8]
        .iter()
        .copied()
        .cycle()
        .take((WIDTH * HEIGHT * 4) as usize)
        .collect();
    let src_resource: ID3D11Resource = src.cast().map_err(|e| e.to_string())?;
    unsafe {
        source.context.UpdateSubresource(
            &src_resource,
            0,
            None,
            pixels.as_ptr().cast(),
            WIDTH * 4,
            0,
        )
    };
    source
        .ensure_relay(WIDTH, HEIGHT)
        .map_err(|e| e.to_string())?;
    let writer = source
        .relay
        .as_ref()
        .ok_or("中转纹理尚未创建")?
        .writer
        .clone();
    // 与真实帧一样：在采集专用设备上拷进中转纹理，等它写完，再交给共享设备
    let writer_resource: ID3D11Resource = writer.cast().map_err(|e| e.to_string())?;
    unsafe { source.context.CopyResource(&writer_resource, &src_resource) };
    source.wait_gpu().map_err(|e| e.to_string())?;
    let reader = source.relay_reader().map_err(|e| e.to_string())?;

    let shared = SharedDevice::get().map_err(|e| e.to_string())?;
    let device = shared.device();
    let context = shared.context();
    let bgra = create_bgra_texture(&device, WIDTH, HEIGHT, 0).map_err(|e| e.to_string())?;
    let reader_resource: ID3D11Resource = reader.cast().map_err(|e| e.to_string())?;
    let bgra_resource: ID3D11Resource = bgra.cast().map_err(|e| e.to_string())?;
    unsafe { context.CopyResource(&bgra_resource, &reader_resource) };
    let nv12 = shared
        .create_nv12_texture(WIDTH, HEIGHT)
        .map_err(|e| e.to_string())?;
    let video_context: ID3D11VideoContext1 = shared
        .context()
        .cast()
        .map_err(|e| format!("上下文无视频接口：{e}"))?;
    let frame_rate = DXGI_RATIONAL {
        Numerator: 60,
        Denominator: 1,
    };
    let converter = unsafe {
        create_converter(
            &device,
            &video_context,
            &bgra,
            std::slice::from_ref(&nv12),
            &D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputWidth: WIDTH,
                InputHeight: HEIGHT,
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: frame_rate,
                OutputFrameRate: frame_rate,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                OutputWidth: WIDTH,
                OutputHeight: HEIGHT,
            },
        )
    }
    .map_err(|e| e.to_string())?;
    blt_to(&converter, 0, None).map_err(|e| e.to_string())?;

    // 读回：NV12 → 暂存纹理 → CPU
    let mut staging = None;
    unsafe {
        device.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: WIDTH,
                Height: HEIGHT,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            },
            None,
            Some(&mut staging),
        )
    }
    .map_err(|e| format!("创建读回暂存纹理失败：{e}"))?;
    let staging = staging.ok_or("读回暂存纹理未返回")?;
    let nv12_resource: ID3D11Resource = nv12.cast().map_err(|e| e.to_string())?;
    let staging_resource: ID3D11Resource = staging.cast().map_err(|e| e.to_string())?;
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    let sample = unsafe {
        context.CopyResource(&staging_resource, &nv12_resource);
        context
            .Map(&staging_resource, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| format!("读回映射失败：{e}"))?;
        let base = mapped.pData as *const u8;
        let pitch = mapped.RowPitch as usize;
        let luma = *base.add((HEIGHT / 2) as usize * pitch + (WIDTH / 2) as usize);
        let chroma = *base
            .add(HEIGHT as usize * pitch + (HEIGHT / 4) as usize * pitch + (WIDTH / 2) as usize);
        context.Unmap(&staging_resource, 0);
        (luma, chroma)
    };
    Ok(sample)
}
