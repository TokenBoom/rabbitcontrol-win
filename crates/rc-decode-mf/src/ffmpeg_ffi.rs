//! FFmpeg 8.1 运行时动态加载与 Windows x64 ABI 封装。
//!
//! 查找顺序：环境变量 `RC_FFMPEG_DIR`、当前可执行文件所在目录、系统默认搜索路径。
//! 加载后强制校验主版本号（avcodec 62 / avutil 60），防止与不兼容版本混用导致内存越界。

use std::ffi::{c_int, c_void, CStr};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows::core::{PCSTR, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{GetModuleFileNameW, GetProcAddress, LoadLibraryW};

/// 期望的 avcodec 主版本号（对应 FFmpeg 8.1 的 `avcodec-62.dll`）。
const EXPECTED_AVCODEC_MAJOR: u32 = 62;
/// 期望的 avutil 主版本号（对应 FFmpeg 8.1 的 `avutil-60.dll`）。
const EXPECTED_AVUTIL_MAJOR: u32 = 60;

const DLL_AVUTIL: &str = "avutil-60.dll";
const DLL_SWRESAMPLE: &str = "swresample-6.dll";
const DLL_AVCODEC: &str = "avcodec-62.dll";

/// 编码器 ID（与 FFmpeg 8.1 `AVCodecID` 一致）。
pub(crate) const AV_CODEC_ID_H264: c_int = 27;
pub(crate) const AV_CODEC_ID_HEVC: c_int = 173;
pub(crate) const AV_CODEC_ID_AV1: c_int = 225;

/// 硬件设备类型：`AV_HWDEVICE_TYPE_D3D11VA`。
pub(crate) const AV_HWDEVICE_TYPE_D3D11VA: c_int = 7;

/// 像素格式常量（与 FFmpeg 8.1 `AVPixelFormat` 一致）。
pub(crate) const AV_PIX_FMT_NONE: c_int = -1;
pub(crate) const AV_PIX_FMT_YUV420P: c_int = 0;
pub(crate) const AV_PIX_FMT_NV12: c_int = 23;
pub(crate) const AV_PIX_FMT_D3D11: c_int = 171;

/// 低延迟解码标志：`AV_CODEC_FLAG_LOW_DELAY`。
pub(crate) const AV_CODEC_FLAG_LOW_DELAY: c_int = 0x8_0000;

/// 常见返回值常量（Windows x64 UCRT/MSVC 下 `EAGAIN = 11`）。
pub(crate) const AVERROR_EAGAIN: c_int = -11;
pub(crate) const AVERROR_EOF: c_int = -541_478_725;

// FFmpeg 8.1 (avcodec 62 / avutil 60) Windows x64 结构体精确字节偏移。
const OFF_AVBUFFERREF_DATA: usize = 8;
const OFF_AVHWDEVICECONTEXT_HWCTX: usize = 16;
const OFF_AVD3D11VA_DEVICE: usize = 0;

const OFF_AVCODECCONTEXT_FLAGS: usize = 64;
const OFF_AVCODECCONTEXT_GET_FORMAT: usize = 192;
const OFF_AVCODECCONTEXT_HW_DEVICE_CTX: usize = 560;
const OFF_AVCODECCONTEXT_THREAD_COUNT: usize = 656;

const OFF_AVPACKET_DATA: usize = 24;
const OFF_AVPACKET_SIZE: usize = 32;

const OFF_AVFRAME_DATA: usize = 0;
const OFF_AVFRAME_LINESIZE: usize = 64;
const OFF_AVFRAME_WIDTH: usize = 104;
const OFF_AVFRAME_HEIGHT: usize = 108;
const OFF_AVFRAME_FORMAT: usize = 116;

/// `get_format` 回调函数签名。
pub(crate) type GetFormatFn = unsafe extern "C" fn(*mut c_void, *const c_int) -> c_int;

/// FFmpeg 8.1 必需函数表；一旦校验成功常驻进程直至退出。
pub(crate) struct FfmpegApi {
    _avutil: HMODULE,
    _swresample: HMODULE,
    _avcodec: HMODULE,
    pub avcodec_find_decoder: unsafe extern "C" fn(c_int) -> *const c_void,
    pub avcodec_alloc_context3: unsafe extern "C" fn(*const c_void) -> *mut c_void,
    pub avcodec_open2: unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut c_void) -> c_int,
    pub avcodec_free_context: unsafe extern "C" fn(*mut *mut c_void),
    pub avcodec_send_packet: unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int,
    pub avcodec_receive_frame: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
    pub avcodec_flush_buffers: unsafe extern "C" fn(*mut c_void),
    pub av_packet_alloc: unsafe extern "C" fn() -> *mut c_void,
    pub av_packet_free: unsafe extern "C" fn(*mut *mut c_void),
    pub av_frame_alloc: unsafe extern "C" fn() -> *mut c_void,
    pub av_frame_free: unsafe extern "C" fn(*mut *mut c_void),
    pub av_frame_unref: unsafe extern "C" fn(*mut c_void),
    pub av_hwdevice_ctx_alloc: unsafe extern "C" fn(c_int) -> *mut c_void,
    pub av_hwdevice_ctx_init: unsafe extern "C" fn(*mut c_void) -> c_int,
    pub av_buffer_ref: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
    pub av_buffer_unref: unsafe extern "C" fn(*mut *mut c_void),
}

// 模块句柄与 C 函数指针在加载并完成版本校验后全程只读共享。
unsafe impl Send for FfmpegApi {}
unsafe impl Sync for FfmpegApi {}

static FFMPEG_API: OnceLock<std::result::Result<FfmpegApi, String>> = OnceLock::new();

/// 获取已加载的 FFmpeg 接口表；首次调用按约定路径动态加载。
pub(crate) fn load() -> std::result::Result<&'static FfmpegApi, String> {
    FFMPEG_API
        .get_or_init(try_load_ffmpeg)
        .as_ref()
        .map_err(|e| e.clone())
}

fn try_load_ffmpeg() -> std::result::Result<FfmpegApi, String> {
    let mut dirs: Vec<Option<PathBuf>> = Vec::new();
    if let Ok(env_dir) = std::env::var("RC_FFMPEG_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            dirs.push(Some(PathBuf::from(trimmed)));
        }
    }
    if let Some(exe_dir) = current_exe_dir() {
        dirs.push(Some(exe_dir));
    }
    dirs.push(None);

    let mut last_err = String::from("未找到 FFmpeg 8.1 运行库");
    for dir in dirs {
        match load_from_dir(dir.as_deref()) {
            Ok(api) => return Ok(api),
            Err(err) => last_err = err,
        }
    }
    Err(last_err)
}

fn current_exe_dir() -> Option<PathBuf> {
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetModuleFileNameW(None, &mut buf) };
    if len == 0 || (len as usize) >= buf.len() {
        return None;
    }
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    Path::new(&path).parent().map(Path::to_path_buf)
}

fn load_library(dir: Option<&Path>, name: &str) -> std::result::Result<HMODULE, String> {
    let target = match dir {
        Some(base) => base.join(name),
        None => PathBuf::from(name),
    };
    if let Some(base) = dir {
        if !target.exists() {
            return Err(format!("缺少文件：{}", target.display()));
        }
        let _ = base;
    }
    let wide: Vec<u16> = target
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) }
        .map_err(|e| format!("加载 {} 失败：{e}", target.display()))
}

unsafe fn resolve_symbol<T: Copy>(module: HMODULE, name: &CStr) -> std::result::Result<T, String> {
    let proc = GetProcAddress(module, PCSTR(name.as_ptr().cast()))
        .ok_or_else(|| format!("缺少符号：{}", name.to_string_lossy()))?;
    let raw = proc as *const ();
    Ok(std::mem::transmute_copy(&raw))
}

struct ModuleGuard(Option<HMODULE>);

impl ModuleGuard {
    fn take(mut self) -> HMODULE {
        self.0.take().unwrap_or_default()
    }
}

impl Drop for ModuleGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            if !handle.is_invalid() {
                unsafe {
                    let _ = FreeLibrary(handle);
                }
            }
        }
    }
}

fn load_from_dir(dir: Option<&Path>) -> std::result::Result<FfmpegApi, String> {
    // 严格按依赖顺序加载：avutil -> swresample -> avcodec
    let avutil = ModuleGuard(Some(load_library(dir, DLL_AVUTIL)?));
    let swresample = ModuleGuard(Some(load_library(dir, DLL_SWRESAMPLE)?));
    let avcodec = ModuleGuard(Some(load_library(dir, DLL_AVCODEC)?));

    unsafe {
        let avutil_version: unsafe extern "C" fn() -> u32 =
            resolve_symbol(avutil.0.unwrap(), c"avutil_version")?;
        let avcodec_version: unsafe extern "C" fn() -> u32 =
            resolve_symbol(avcodec.0.unwrap(), c"avcodec_version")?;

        let util_major = avutil_version() >> 16;
        let codec_major = avcodec_version() >> 16;
        if util_major != EXPECTED_AVUTIL_MAJOR || codec_major != EXPECTED_AVCODEC_MAJOR {
            return Err(format!(
                "FFmpeg ABI 主版本不匹配：期望 avutil={EXPECTED_AVUTIL_MAJOR}/avcodec={EXPECTED_AVCODEC_MAJOR}，实测 {util_major}/{codec_major}"
            ));
        }

        let avutil_mod = avutil.0.unwrap();
        let avcodec_mod = avcodec.0.unwrap();

        let api = FfmpegApi {
            avcodec_find_decoder: resolve_symbol(avcodec_mod, c"avcodec_find_decoder")?,
            avcodec_alloc_context3: resolve_symbol(avcodec_mod, c"avcodec_alloc_context3")?,
            avcodec_open2: resolve_symbol(avcodec_mod, c"avcodec_open2")?,
            avcodec_free_context: resolve_symbol(avcodec_mod, c"avcodec_free_context")?,
            avcodec_send_packet: resolve_symbol(avcodec_mod, c"avcodec_send_packet")?,
            avcodec_receive_frame: resolve_symbol(avcodec_mod, c"avcodec_receive_frame")?,
            avcodec_flush_buffers: resolve_symbol(avcodec_mod, c"avcodec_flush_buffers")?,
            av_packet_alloc: resolve_symbol(avcodec_mod, c"av_packet_alloc")?,
            av_packet_free: resolve_symbol(avcodec_mod, c"av_packet_free")?,
            av_frame_alloc: resolve_symbol(avutil_mod, c"av_frame_alloc")?,
            av_frame_free: resolve_symbol(avutil_mod, c"av_frame_free")?,
            av_frame_unref: resolve_symbol(avutil_mod, c"av_frame_unref")?,
            av_hwdevice_ctx_alloc: resolve_symbol(avutil_mod, c"av_hwdevice_ctx_alloc")?,
            av_hwdevice_ctx_init: resolve_symbol(avutil_mod, c"av_hwdevice_ctx_init")?,
            av_buffer_ref: resolve_symbol(avutil_mod, c"av_buffer_ref")?,
            av_buffer_unref: resolve_symbol(avutil_mod, c"av_buffer_unref")?,
            _avutil: avutil.take(),
            _swresample: swresample.take(),
            _avcodec: avcodec.take(),
        };
        Ok(api)
    }
}

/// 写入编码上下文 flags。
pub(crate) unsafe fn set_ctx_flags(ctx: *mut c_void, flags: c_int) {
    let ptr = ctx
        .cast::<u8>()
        .add(OFF_AVCODECCONTEXT_FLAGS)
        .cast::<c_int>();
    *ptr |= flags;
}

/// 写入编码上下文解码线程数。
pub(crate) unsafe fn set_ctx_thread_count(ctx: *mut c_void, count: c_int) {
    let ptr = ctx
        .cast::<u8>()
        .add(OFF_AVCODECCONTEXT_THREAD_COUNT)
        .cast::<c_int>();
    *ptr = count;
}

/// 写入编码上下文像素格式协商回调。
pub(crate) unsafe fn set_ctx_get_format(ctx: *mut c_void, cb: GetFormatFn) {
    let ptr = ctx
        .cast::<u8>()
        .add(OFF_AVCODECCONTEXT_GET_FORMAT)
        .cast::<Option<GetFormatFn>>();
    *ptr = Some(cb);
}

/// 写入编码上下文硬件设备引用（会接管调用方传入的一份引用计数）。
pub(crate) unsafe fn set_ctx_hw_device_ctx(ctx: *mut c_void, hw_ref: *mut c_void) {
    let ptr = ctx
        .cast::<u8>()
        .add(OFF_AVCODECCONTEXT_HW_DEVICE_CTX)
        .cast::<*mut c_void>();
    *ptr = hw_ref;
}

/// 向刚分配的硬件设备引用注入 D3D11 设备裸指针（调用方需先递增 COM 引用计数）。
pub(crate) unsafe fn set_d3d11va_device(hw_ref: *mut c_void, d3d11_device_raw: *mut c_void) {
    let hw_dev_ctx = *(hw_ref
        .cast::<u8>()
        .add(OFF_AVBUFFERREF_DATA)
        .cast::<*mut c_void>());
    let d3d11_hwctx = *(hw_dev_ctx
        .cast::<u8>()
        .add(OFF_AVHWDEVICECONTEXT_HWCTX)
        .cast::<*mut c_void>());
    let dev_slot = d3d11_hwctx
        .cast::<u8>()
        .add(OFF_AVD3D11VA_DEVICE)
        .cast::<*mut c_void>();
    *dev_slot = d3d11_device_raw;
}

/// 设置待送解数据包的数据指针与长度。
pub(crate) unsafe fn set_packet_slice(pkt: *mut c_void, data: *const u8, size: c_int) {
    let base = pkt.cast::<u8>();
    *base.add(OFF_AVPACKET_DATA).cast::<*mut u8>() = data.cast_mut();
    *base.add(OFF_AVPACKET_SIZE).cast::<c_int>() = size;
}

/// 读取解码帧的像素格式、宽高、各平面指针与步长。
pub(crate) unsafe fn read_frame_fields(frame: *const c_void) -> FrameFields {
    let base = frame.cast::<u8>();
    let data = *(base.add(OFF_AVFRAME_DATA).cast::<[*mut u8; 8]>());
    let linesize = *(base.add(OFF_AVFRAME_LINESIZE).cast::<[c_int; 8]>());
    let width = *(base.add(OFF_AVFRAME_WIDTH).cast::<c_int>());
    let height = *(base.add(OFF_AVFRAME_HEIGHT).cast::<c_int>());
    let format = *(base.add(OFF_AVFRAME_FORMAT).cast::<c_int>());
    FrameFields {
        data,
        linesize,
        width,
        height,
        format,
    }
}

/// 从解码帧读取出的核心布局字段。
pub(crate) struct FrameFields {
    pub data: [*mut u8; 8],
    pub linesize: [c_int; 8],
    pub width: c_int,
    pub height: c_int,
    pub format: c_int,
}
