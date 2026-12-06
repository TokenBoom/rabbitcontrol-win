//! 基于 FFmpeg 8.1 (D3D11VA) 的硬件/软件回退解码器。
//!
//! 优先绑定共享 D3D11 设备走零拷贝硬件解码，在不支持硬解的设备或分辨率上自动回落软件输出。

use std::ffi::{c_int, c_void};
use std::ptr;

use rc_d3d11::{DeviceKind, SharedDevice};
use rc_decode::{DecodeOutput, DecodedFrame};
use rc_encode::Codec;
use rc_types::{Error, FrameKind, Resolution, Result, Timestamp};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

use crate::ffmpeg_ffi::{
    self, FfmpegApi, AVERROR_EAGAIN, AVERROR_EOF, AV_CODEC_FLAG_LOW_DELAY, AV_CODEC_ID_AV1,
    AV_CODEC_ID_H264, AV_CODEC_ID_HEVC, AV_HWDEVICE_TYPE_D3D11VA, AV_PIX_FMT_D3D11,
    AV_PIX_FMT_NONE, AV_PIX_FMT_NV12, AV_PIX_FMT_YUV420P,
};
use crate::ring::TextureRing;
use crate::{dxva_profiles, DecoderInfo, MfDecoderConfig};

/// FFmpeg 输入包尾部要求的零填充长度，防止位流读取越界。
const AV_INPUT_BUFFER_PADDING_SIZE: usize = 64;
/// 硬件首帧连续失败达到该次数后自动切为纯软件解码。
const HW_FALLBACK_ERROR_THRESHOLD: u32 = 3;
/// 单解码器错误诊断日志上限，避免异常流刷爆日志文件。
const MAX_ERROR_LOGS: u32 = 10;

/// 协商像素格式：优先使用 D3D11 硬件表面，否则选取首个可用的软件平面格式。
unsafe extern "C" fn select_pixel_format(_ctx: *mut c_void, pix_fmts: *const c_int) -> c_int {
    if pix_fmts.is_null() {
        return AV_PIX_FMT_NONE;
    }
    let mut candidates = Vec::new();
    let mut fallback = AV_PIX_FMT_NONE;
    let mut chosen = AV_PIX_FMT_NONE;
    let mut idx = 0usize;
    loop {
        let fmt = *pix_fmts.add(idx);
        if fmt == AV_PIX_FMT_NONE {
            break;
        }
        candidates.push(fmt);
        if fmt == AV_PIX_FMT_D3D11 && chosen == AV_PIX_FMT_NONE {
            chosen = fmt;
        } else if fallback == AV_PIX_FMT_NONE || fmt == AV_PIX_FMT_NV12 || fmt == AV_PIX_FMT_YUV420P
        {
            // 优先选 NV12/YUV420P 作为软件兜底，避免无意义的格式转换
            if fallback != AV_PIX_FMT_NV12 {
                fallback = fmt;
            }
        }
        idx += 1;
    }
    if chosen == AV_PIX_FMT_NONE {
        chosen = fallback;
    }
    tracing::info!(
        "[decoder] FFmpeg 像素格式协商：候选 {:?} → 选用 {}",
        candidates,
        chosen
    );
    chosen
}

fn format_hex_prefix(data: &[u8]) -> String {
    data.iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// FFmpeg D3D11VA 视频解码器。
pub(crate) struct FfmpegDecoder {
    api: &'static FfmpegApi,
    cfg: MfDecoderConfig,
    info: DecoderInfo,
    ctx: *mut c_void,
    pkt: *mut c_void,
    frame: *mut c_void,
    packet_buf: Vec<u8>,
    ring: TextureRing,
    waiting_keyframe: bool,
    used_hw_surface: bool,
    logged_first_format: bool,
    logged_first_input: bool,
    err_log_count: u32,
    consecutive_hw_errors: u32,
    eagain_streak: u32,
}

// 解码器实例由管线单线程独占驱动，Send 用于跨线程移交所有权。
unsafe impl Send for FfmpegDecoder {}

impl Drop for FfmpegDecoder {
    fn drop(&mut self) {
        unsafe {
            if !self.frame.is_null() {
                (self.api.av_frame_free)(&mut self.frame);
            }
            if !self.pkt.is_null() {
                (self.api.av_packet_free)(&mut self.pkt);
            }
            if !self.ctx.is_null() {
                (self.api.avcodec_free_context)(&mut self.ctx);
            }
        }
    }
}

impl FfmpegDecoder {
    /// 构造 FFmpeg 解码器；当共享设备支持对应 DXVA 档位时挂载 D3D11VA 硬解。
    pub(crate) fn new(cfg: MfDecoderConfig) -> Result<Self> {
        let api = ffmpeg_ffi::load().map_err(Error::InvalidConfig)?;
        let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
        let (ctx, info) = open_decoder(api, cfg, &shared, true)?;

        let pkt = unsafe { (api.av_packet_alloc)() };
        if pkt.is_null() {
            let mut ctx_ptr = ctx;
            unsafe { (api.avcodec_free_context)(&mut ctx_ptr) };
            return Err(Error::InvalidConfig("分配 FFmpeg 数据包失败".into()));
        }
        let frame = unsafe { (api.av_frame_alloc)() };
        if frame.is_null() {
            unsafe {
                let mut pkt_ptr = pkt;
                (api.av_packet_free)(&mut pkt_ptr);
                let mut ctx_ptr = ctx;
                (api.avcodec_free_context)(&mut ctx_ptr);
            }
            return Err(Error::InvalidConfig("分配 FFmpeg 帧缓冲失败".into()));
        }

        tracing::info!(
            "[decoder] 选用 FFmpeg 解码器：{}（{} · 同步）",
            info.mft,
            if info.hardware { "硬件" } else { "软件" }
        );

        Ok(Self {
            api,
            cfg,
            info,
            ctx,
            pkt,
            frame,
            packet_buf: Vec::new(),
            ring: TextureRing::new(shared),
            waiting_keyframe: true,
            used_hw_surface: false,
            logged_first_format: false,
            logged_first_input: false,
            err_log_count: 0,
            consecutive_hw_errors: 0,
            eagain_streak: 0,
        })
    }

    pub(crate) fn info(&self) -> &DecoderInfo {
        &self.info
    }

    pub(crate) fn used_hw_surface(&self) -> bool {
        self.used_hw_surface
    }

    pub(crate) fn needs_keyframe(&self) -> bool {
        self.waiting_keyframe
    }

    pub(crate) fn flush(&mut self) -> Result<()> {
        unsafe {
            (self.api.avcodec_flush_buffers)(self.ctx);
        }
        self.waiting_keyframe = true;
        self.eagain_streak = 0;
        Ok(())
    }

    pub(crate) fn decode(&mut self, data: &[u8], kind: FrameKind) -> Result<DecodeOutput> {
        if data.is_empty() {
            return Ok(self.no_output());
        }
        if !self.logged_first_input {
            self.logged_first_input = true;
            tracing::info!(
                "[decoder] {} 收到首包：kind={:?} len={} waiting_keyframe={} head=[{}]",
                self.info.mft,
                kind,
                data.len(),
                self.waiting_keyframe,
                format_hex_prefix(data)
            );
        }
        if kind == FrameKind::Idr {
            self.waiting_keyframe = false;
        } else if self.waiting_keyframe {
            return Ok(DecodeOutput::NeedKeyframe);
        }

        match self.decode_once(data, kind) {
            Ok(out) => Ok(out),
            Err(_err)
                if self.info.hardware
                    && !self.logged_first_format
                    && self.consecutive_hw_errors >= HW_FALLBACK_ERROR_THRESHOLD =>
            {
                tracing::warn!(
                    "[decoder] {} 硬解首帧连续失败，自动切换为软件解码",
                    self.info.mft
                );
                self.fallback_to_software()?;
                if kind == FrameKind::Idr {
                    self.waiting_keyframe = false;
                    self.decode_once(data, kind)
                } else {
                    Ok(DecodeOutput::NeedKeyframe)
                }
            }
            Err(err) => Err(err),
        }
    }

    fn decode_once(&mut self, data: &[u8], kind: FrameKind) -> Result<DecodeOutput> {
        let size = i32::try_from(data.len())
            .map_err(|_| Error::InvalidConfig("输入码流包超过 i32 上限".into()))?;

        // 保留尾部 64 字节零填充，避免解码器按字宽预读越界
        self.packet_buf.clear();
        self.packet_buf
            .reserve(data.len() + AV_INPUT_BUFFER_PADDING_SIZE);
        self.packet_buf.extend_from_slice(data);
        self.packet_buf
            .resize(data.len() + AV_INPUT_BUFFER_PADDING_SIZE, 0);

        unsafe {
            ffmpeg_ffi::set_packet_slice(self.pkt, self.packet_buf.as_ptr(), size);
            let mut send_ret = (self.api.avcodec_send_packet)(self.ctx, self.pkt);
            if send_ret == AVERROR_EAGAIN {
                let _ = self.drain_latest_frame(data, kind)?;
                send_ret = (self.api.avcodec_send_packet)(self.ctx, self.pkt);
            }
            if send_ret < 0 {
                self.record_decode_error("送解失败", send_ret, data, kind);
                return Err(Error::InvalidConfig(format!(
                    "FFmpeg 送解失败（错误码 {send_ret}）"
                )));
            }
        }

        match self.drain_latest_frame(data, kind)? {
            Some(frame) => {
                self.eagain_streak = 0;
                self.consecutive_hw_errors = 0;
                Ok(DecodeOutput::Frame(frame))
            }
            None => {
                if !self.waiting_keyframe {
                    self.eagain_streak = self.eagain_streak.saturating_add(1);
                    if matches!(self.eagain_streak, 1 | 5 | 30) {
                        tracing::warn!(
                            "[decoder] {} 连续 {} 次未产出解码帧（EAGAIN）：kind={:?} len={}",
                            self.info.mft,
                            self.eagain_streak,
                            kind,
                            data.len()
                        );
                    }
                }
                Ok(self.no_output())
            }
        }
    }

    fn fallback_to_software(&mut self) -> Result<()> {
        let shared = SharedDevice::get().map_err(Error::InvalidConfig)?;
        let (new_ctx, new_info) = open_decoder(self.api, self.cfg, &shared, false)?;
        unsafe {
            if !self.ctx.is_null() {
                (self.api.avcodec_free_context)(&mut self.ctx);
            }
        }
        self.ctx = new_ctx;
        self.info = new_info;
        self.consecutive_hw_errors = 0;
        self.eagain_streak = 0;
        self.waiting_keyframe = true;
        tracing::info!("[decoder] 已切换至纯软件解码：{}", self.info.mft);
        Ok(())
    }

    fn record_decode_error(&mut self, stage: &str, code: c_int, data: &[u8], kind: FrameKind) {
        if self.info.hardware && !self.logged_first_format {
            self.consecutive_hw_errors = self.consecutive_hw_errors.saturating_add(1);
        }
        if self.err_log_count < MAX_ERROR_LOGS {
            self.err_log_count += 1;
            tracing::warn!(
                "[decoder] {} {stage}（错误码 {code}）：kind={:?} len={} head=[{}]",
                self.info.mft,
                kind,
                data.len(),
                format_hex_prefix(data)
            );
        }
    }

    fn no_output(&self) -> DecodeOutput {
        if self.waiting_keyframe {
            DecodeOutput::NeedKeyframe
        } else {
            DecodeOutput::Nothing
        }
    }

    /// 持续拉取可用帧直到 `EAGAIN`，仅将最后一帧输出至纹理环，并立刻 `unref` 归还表面池槽位。
    fn drain_latest_frame(&mut self, data: &[u8], kind: FrameKind) -> Result<Option<DecodedFrame>> {
        let mut latest: Option<(ID3D11Texture2D, u32, u32)> = None;
        loop {
            let ret = unsafe { (self.api.avcodec_receive_frame)(self.ctx, self.frame) };
            if ret == AVERROR_EAGAIN || ret == AVERROR_EOF {
                break;
            }
            if ret < 0 {
                unsafe { (self.api.av_frame_unref)(self.frame) };
                self.record_decode_error("取帧失败", ret, data, kind);
                return Err(Error::InvalidConfig(format!(
                    "FFmpeg 取帧失败（错误码 {ret}）"
                )));
            }

            let copy_res = unsafe { self.copy_current_frame_to_ring() };
            // 无论拷贝是否成功都必须立即归还引用，防止耗尽 D3D11VA 解码纹理池
            unsafe { (self.api.av_frame_unref)(self.frame) };
            let copied = match copy_res {
                Ok(copied) => copied,
                Err(err) => {
                    if self.err_log_count < MAX_ERROR_LOGS {
                        self.err_log_count += 1;
                        tracing::warn!(
                            "[decoder] {} 帧落地纹理环失败：{err}（kind={:?} len={}）",
                            self.info.mft,
                            kind,
                            data.len()
                        );
                    }
                    return Err(err);
                }
            };
            if copied.1 > 0 && copied.2 > 0 {
                latest = Some(copied);
            }
        }

        let Some((texture, width, height)) = latest else {
            return Ok(None);
        };
        self.waiting_keyframe = false;
        Ok(Some(DecodedFrame {
            texture: rc_capture::FrameTexture::D3D11(Interface::as_raw(&texture)),
            decode_done_ts: Timestamp(rc_win32core::host_time_us() as u32),
            width,
            height,
        }))
    }

    unsafe fn copy_current_frame_to_ring(&mut self) -> Result<(ID3D11Texture2D, u32, u32)> {
        let fields = ffmpeg_ffi::read_frame_fields(self.frame);
        let width = u32::try_from(fields.width)
            .map_err(|_| Error::InvalidConfig(format!("非法帧宽度：{}", fields.width)))?;
        let height = u32::try_from(fields.height)
            .map_err(|_| Error::InvalidConfig(format!("非法帧高度：{}", fields.height)))?;
        if width == 0 || height == 0 {
            return Err(Error::InvalidConfig("解码帧尺寸为 0".into()));
        }

        if !self.logged_first_format {
            self.logged_first_format = true;
            let desc = match fields.format {
                AV_PIX_FMT_D3D11 => "D3D11 硬件表面",
                AV_PIX_FMT_NV12 => "NV12 软件表面",
                AV_PIX_FMT_YUV420P => "YUV420P 软件表面",
                _ => "其它像素格式",
            };
            tracing::info!(
                "[decoder] {} 首帧像素格式：{}（{desc}）",
                self.info.mft,
                fields.format
            );
        }

        if fields.format == AV_PIX_FMT_D3D11 {
            let raw_tex = fields.data[0].cast::<c_void>();
            let Some(source) = ID3D11Texture2D::from_raw_borrowed(&raw_tex) else {
                return Err(Error::InvalidConfig("D3D11 解码帧纹理指针为空".into()));
            };
            let subresource = fields.data[1] as usize as u32;
            let (tex_w, tex_h) = TextureRing::texture_size(source);
            let copy_w = width.min(tex_w);
            let copy_h = height.min(tex_h);
            let target = self
                .ring
                .copy_subresource(source, subresource, copy_w, copy_h)?;
            self.used_hw_surface = true;
            return Ok((target, copy_w, copy_h));
        }

        if fields.format == AV_PIX_FMT_NV12 {
            let y_stride = positive_stride(fields.linesize[0], width)?;
            let uv_stride = positive_stride(fields.linesize[1], width)?;
            if fields.data[0].is_null() || fields.data[1].is_null() {
                return Err(Error::InvalidConfig("NV12 解码帧平面指针为空".into()));
            }
            let target = self.ring.upload_nv12_planes(
                fields.data[0],
                y_stride,
                fields.data[1],
                uv_stride,
                width,
                height,
            )?;
            return Ok((target, width, height));
        }

        if fields.format == AV_PIX_FMT_YUV420P {
            let y_stride = positive_stride(fields.linesize[0], width)?;
            let u_stride = positive_stride(fields.linesize[1], width / 2)?;
            let v_stride = positive_stride(fields.linesize[2], width / 2)?;
            if fields.data[0].is_null() || fields.data[1].is_null() || fields.data[2].is_null() {
                return Err(Error::InvalidConfig("YUV420P 解码帧平面指针为空".into()));
            }
            let target = self.ring.upload_yuv420p_planes(
                [fields.data[0], fields.data[1], fields.data[2]],
                [y_stride, u_stride, v_stride],
                width,
                height,
            )?;
            return Ok((target, width, height));
        }

        Err(Error::InvalidConfig(format!(
            "暂不支持的 FFmpeg 像素格式：{}",
            fields.format
        )))
    }
}

fn open_decoder(
    api: &'static FfmpegApi,
    cfg: MfDecoderConfig,
    shared: &SharedDevice,
    allow_hw: bool,
) -> Result<(*mut c_void, DecoderInfo)> {
    let codec_id = match cfg.codec {
        Codec::H264 => AV_CODEC_ID_H264,
        Codec::Hevc => AV_CODEC_ID_HEVC,
        Codec::Av1 => AV_CODEC_ID_AV1,
    };
    let codec = unsafe { (api.avcodec_find_decoder)(codec_id) };
    if codec.is_null() {
        return Err(Error::InvalidConfig(format!(
            "FFmpeg 未内置 {:?} 解码器",
            cfg.codec
        )));
    }

    let ctx_raw = unsafe { (api.avcodec_alloc_context3)(codec) };
    if ctx_raw.is_null() {
        return Err(Error::InvalidConfig("分配 FFmpeg 解码上下文失败".into()));
    }
    let ctx_guard = ContextCleanup::new(api, ctx_raw);

    let hw_bound = if allow_hw && supports_d3d11va_decode(cfg.codec, shared) {
        unsafe { bind_d3d11va(api, ctx_guard.ptr(), shared) }
    } else {
        false
    };

    unsafe {
        ffmpeg_ffi::set_ctx_flags(ctx_guard.ptr(), AV_CODEC_FLAG_LOW_DELAY);
        // D3D11VA 硬解与探测单线程模式均固定单线程，避免帧级多线程引入缓冲延迟
        let threads = if hw_bound || cfg.single_thread { 1 } else { 0 };
        ffmpeg_ffi::set_ctx_thread_count(ctx_guard.ptr(), threads);
        let open_ret = (api.avcodec_open2)(ctx_guard.ptr(), codec, ptr::null_mut());
        if open_ret < 0 {
            return Err(Error::InvalidConfig(format!(
                "打开 FFmpeg {:?} 解码器失败（错误码 {open_ret}）",
                cfg.codec
            )));
        }
    }

    let codec_name = match cfg.codec {
        Codec::H264 => "H.264",
        Codec::Hevc => "HEVC",
        Codec::Av1 => "AV1",
    };
    let info = DecoderInfo {
        codec: cfg.codec,
        mft: if hw_bound {
            format!("FFmpeg {codec_name} (D3D11VA)")
        } else {
            format!("FFmpeg {codec_name} (软件)")
        },
        hardware: hw_bound,
        asynchronous: false,
        d3d11_aware: hw_bound,
    };
    Ok((ctx_guard.take(), info))
}

fn positive_stride(stride: c_int, min_bytes: u32) -> Result<usize> {
    if stride <= 0 || (stride as u32) < min_bytes {
        return Err(Error::InvalidConfig(format!(
            "解码帧行距 {stride} 小于所需字节数 {min_bytes}"
        )));
    }
    Ok(stride as usize)
}

/// 校验硬件设备至少在常规分辨率（1080p）具备该 codec 的 DXVA 硬解能力。
///
/// 探测阶段会从 5K 向下试探；即使本次配置尺寸高于显卡极限，仍应允许挂载 D3D11VA，
/// 具体分辨率上限由能力探测阶段单独向显卡核对后截断。
fn supports_d3d11va_decode(codec: Codec, shared: &SharedDevice) -> bool {
    if shared.kind() != DeviceKind::Hardware {
        return false;
    }
    let supported = shared.video_decoder_profiles();
    let probe_base = Resolution::new(1920, 1080);
    dxva_profiles(codec).iter().any(|profile| {
        supported.contains(profile)
            && shared.can_create_video_decoder(profile, probe_base.width, probe_base.height)
    })
}

unsafe fn bind_d3d11va(api: &FfmpegApi, ctx: *mut c_void, shared: &SharedDevice) -> bool {
    let mut hw_ref = (api.av_hwdevice_ctx_alloc)(AV_HWDEVICE_TYPE_D3D11VA);
    if hw_ref.is_null() {
        tracing::warn!("[decoder] 分配 D3D11VA 设备上下文失败，回落软件解码");
        return false;
    }

    // 显式交出一次 COM 引用计数，FFmpeg 销毁硬件上下文时会配对 Release
    let device_clone = shared.device().clone();
    let raw_device = Interface::as_raw(&device_clone);
    std::mem::forget(device_clone);
    ffmpeg_ffi::set_d3d11va_device(hw_ref, raw_device);

    let init_ret = (api.av_hwdevice_ctx_init)(hw_ref);
    if init_ret < 0 {
        tracing::warn!(
            "[decoder] 初始化 D3D11VA 设备上下文失败（错误码 {init_ret}），回落软件解码"
        );
        (api.av_buffer_unref)(&mut hw_ref);
        return false;
    }

    let ctx_ref = (api.av_buffer_ref)(hw_ref);
    (api.av_buffer_unref)(&mut hw_ref);
    if ctx_ref.is_null() {
        tracing::warn!("[decoder] 复制 D3D11VA 设备引用失败，回落软件解码");
        return false;
    }

    ffmpeg_ffi::set_ctx_hw_device_ctx(ctx, ctx_ref);
    ffmpeg_ffi::set_ctx_get_format(ctx, select_pixel_format);
    true
}

struct ContextCleanup(&'static FfmpegApi, *mut c_void);

impl ContextCleanup {
    fn new(api: &'static FfmpegApi, ctx: *mut c_void) -> Self {
        Self(api, ctx)
    }

    fn ptr(&self) -> *mut c_void {
        self.1
    }

    fn take(mut self) -> *mut c_void {
        std::mem::replace(&mut self.1, ptr::null_mut())
    }
}

impl Drop for ContextCleanup {
    fn drop(&mut self) {
        if !self.1.is_null() {
            unsafe {
                (self.0.avcodec_free_context)(&mut self.1);
            }
        }
    }
}
