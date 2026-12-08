//! WASAPI 环回采集（M5a.5）：默认渲染端点 LOOPBACK，独立泵线程。
//!
//! - 格式：设备 mix 格式（float32 交错）就地转 16-bit 立体声，按 20ms 块
//!   打包为 [`PcmFrame`] 推入有界队列（drop-oldest，容量 20 帧）；
//! - 泵线程：10ms 轮询 `GetNextPacketSize`（LOOPBACK + EVENTCALLBACK 有
//!   静音不触发的已知问题，故不用事件回调）；线程内自防御 `CoInitializeEx(MTA)`，
//!   WASAPI 对象全部在线程内创建（COM 接口不跨线程传递）；
//! - [`LoopbackCapture::stop`] 置停止标志，泵线程退出前 Stop/Reset 客户端。

#![allow(unsafe_code)] // WASAPI FFI 边界

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rc_audio::{AudioCapture, PcmFrame};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    WAVEFORMATEX,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

/// 泵线程轮询间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// 出队块大小（帧）：20ms @48k。
const CHUNK_FRAMES: usize = 960;
/// 队列容量（帧数）。
const QUEUE_CAP: usize = 20;
/// 泵线程就绪等待上限。
const READY_TIMEOUT: Duration = Duration::from_secs(5);

/// 读取 mix 格式三元组 `(采样率, 声道, 是否 float32)`。
///
/// # Safety
/// `fmt` 必须指向有效的 `WAVEFORMATEX`。
pub(crate) unsafe fn probe_mix_format(fmt: *const WAVEFORMATEX) -> (u32, u16, bool) {
    let f = unsafe { &*fmt };
    let float = f.wFormatTag == WAVE_FORMAT_IEEE_FLOAT as u16
        // WAVE_FORMAT_EXTENSIBLE(0xFFFE)：常量在 KernelStreaming 模块，内联使用
        || (f.wFormatTag == 0xFFFE && f.wBitsPerSample == 32);
    (f.nSamplesPerSec, f.nChannels, float)
}

/// 环回采集运行时（泵线程持全部 WASAPI 对象，结构体本身无 COM 引用）。
pub struct LoopbackCapture {
    queue: Arc<Mutex<VecDeque<PcmFrame>>>,
    stop_flag: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    sample_rate: u32,
    channels: u8,
}

impl LoopbackCapture {
    /// 在默认渲染端点上创建 LOOPBACK 采集并启动泵线程。
    ///
    /// 阻塞等待泵线程就绪（≤5s）；无音频端点的环境优雅失败。
    pub fn new() -> std::result::Result<Self, String> {
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(u32, u8), String>>();

        let thread = {
            let queue = Arc::clone(&queue);
            let stop_flag = Arc::clone(&stop_flag);
            std::thread::Builder::new()
                .name("rc-audio-loopback".into())
                .spawn(move || {
                    // Start 成功后立即发就绪；退出码经 before 通道尾部（无人接收，忽略）
                    pump_and_run(&queue, &stop_flag, &ready_tx);
                })
                .map_err(|e| format!("泵线程启动失败：{e}"))?
        };

        let (rate, channels) = match ready_rx.recv_timeout(READY_TIMEOUT) {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => {
                stop_flag.store(true, Ordering::SeqCst);
                let _ = thread.join();
                return Err(err);
            }
            Err(_) => {
                stop_flag.store(true, Ordering::SeqCst);
                let _ = thread.join();
                return Err("泵线程就绪超时".into());
            }
        };

        Ok(Self {
            queue,
            stop_flag,
            thread: Some(thread),
            sample_rate: rate,
            channels,
        })
    }
}

/// 泵线程主体：COM → 激活 → Start → 轮询循环；停止时 Stop/Reset。
/// 向调用方（经 ready 通道，见 [`LoopbackCapture::new`]）上报 `(采样率, 声道)` 或错误。
fn pump_and_run(
    queue: &Mutex<VecDeque<PcmFrame>>,
    stop: &AtomicBool,
    ready: &mpsc::Sender<Result<(u32, u8), String>>,
) {
    rc_win32core::promote_current_thread_audio();
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let owns = hr.is_ok();
        if let Err(err) = pump_inner(queue, stop, ready) {
            let _ = ready.send(Err(err));
        }
        if owns {
            CoUninitialize();
        }
    }
}

unsafe fn pump_inner(
    queue: &Mutex<VecDeque<PcmFrame>>,
    stop: &AtomicBool,
    ready: &mpsc::Sender<Result<(u32, u8), String>>,
) -> Result<(u32, u8), String> {
    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.to_string())?;
    let device = enumerator
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .map_err(|e| format!("默认渲染端点缺失：{e}"))?;
    let client: IAudioClient = device
        .Activate(CLSCTX_ALL, None)
        .map_err(|e| format!("激活 AudioClient 失败：{e}"))?;
    let mix = client
        .GetMixFormat()
        .map_err(|e| format!("GetMixFormat 失败：{e}"))?;
    let (rate, raw_channels, is_float) = probe_mix_format(mix);
    let src_channels = raw_channels.max(1);

    let init_res = client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_LOOPBACK,
        1_000_000,
        0,
        mix,
        None,
    );
    CoTaskMemFree(Some(mix.cast()));
    init_res.map_err(|e| format!("LOOPBACK 初始化失败：{e}"))?;
    let capture: IAudioCaptureClient = client
        .GetService()
        .map_err(|e| format!("获取 CaptureClient 失败：{e}"))?;
    client.Start().map_err(|e| format!("Start 失败：{e}"))?;

    // 输出固定打包为双声道立体声
    let _ = ready.send(Ok((rate, 2)));

    pump_loop(&capture, queue, stop, rate, src_channels, is_float);
    let _ = client.Stop();
    let _ = client.Reset();
    Ok((rate, 2))
}

/// 将采集缓冲区的原始采样按原始声道步进下混为交错立体声并追加到暂存队列。
pub(crate) fn append_capture_samples(
    staging: &mut Vec<i16>,
    raw: &[u8],
    frames: usize,
    src_channels: usize,
    is_float: bool,
) {
    let ch = src_channels.max(1);
    if is_float {
        let sample_count = frames.saturating_mul(ch);
        let needed_bytes = sample_count.saturating_mul(4);
        if raw.len() < needed_bytes {
            return;
        }
        staging.reserve(frames.saturating_mul(2));
        for frame_idx in 0..frames {
            let base = frame_idx * ch * 4;
            let l = f32::from_le_bytes([raw[base], raw[base + 1], raw[base + 2], raw[base + 3]]);
            let r = if ch >= 2 {
                let r_off = base + 4;
                f32::from_le_bytes([raw[r_off], raw[r_off + 1], raw[r_off + 2], raw[r_off + 3]])
            } else {
                l
            };
            staging.push((l.clamp(-1.0, 1.0) * 32767.0) as i16);
            staging.push((r.clamp(-1.0, 1.0) * 32767.0) as i16);
        }
    } else {
        let sample_count = frames.saturating_mul(ch);
        let needed_bytes = sample_count.saturating_mul(2);
        if raw.len() < needed_bytes {
            return;
        }
        staging.reserve(frames.saturating_mul(2));
        for frame_idx in 0..frames {
            let base = frame_idx * ch * 2;
            let l = i16::from_le_bytes([raw[base], raw[base + 1]]);
            let r = if ch >= 2 {
                let r_off = base + 2;
                i16::from_le_bytes([raw[r_off], raw[r_off + 1]])
            } else {
                l
            };
            staging.push(l);
            staging.push(r);
        }
    }
}

/// 按当前采样率的 20ms 块切分出队，不足一块的余数保留给下一轮拼接。
pub(crate) fn drain_staging_chunks(
    staging: &mut Vec<i16>,
    queue: &Mutex<VecDeque<PcmFrame>>,
    rate: u32,
    timestamp_us: u32,
) {
    let chunk_frames = ((rate as usize) * 20 / 1000).max(1);
    let chunk_samples = chunk_frames * 2;
    while staging.len() >= chunk_samples {
        let chunk: Vec<i16> = staging.drain(..chunk_samples).collect();
        let mut guard = queue.lock().expect("audio queue 锁");
        if guard.len() >= QUEUE_CAP {
            guard.pop_front();
        }
        guard.push_back(PcmFrame {
            sample_rate: rate,
            channels: 2,
            timestamp_us,
            samples: chunk,
        });
    }
}

/// 泵主循环：轮询数据包 → 转为 i16 立体声 → 20ms 块入队。
pub(crate) fn pump_loop(
    capture: &IAudioCaptureClient,
    queue: &Mutex<VecDeque<PcmFrame>>,
    stop: &AtomicBool,
    rate: u32,
    channels: u16,
    is_float: bool,
) {
    let mut staging: Vec<i16> = Vec::with_capacity(CHUNK_FRAMES * 2);
    let src_channels = usize::from(channels.max(1));
    let sample_bytes = if is_float { 4 } else { 2 };
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        // 以下三处出错退出都是「采集流自己断了」（默认音频设备被切换 / 停用 / 驱动重置），
        // 不是有人调了 stop：线程一退出，`is_stopped` 就会变成 true，core 的 host_bridge
        // 据此自动重建采集。所以这里只记一行日志，不吞掉也不慌。
        let mut packet = match unsafe { capture.GetNextPacketSize() } {
            Ok(p) => p,
            Err(err) => {
                tracing::warn!("[audio] 环回采集中断（GetNextPacketSize）：{err}");
                return;
            }
        };
        if packet == 0 {
            std::thread::sleep(POLL_INTERVAL);
            continue;
        }
        while packet > 0 {
            let mut data = std::ptr::null_mut::<u8>();
            let mut frames = 0u32;
            let mut flags = 0u32;
            if let Err(err) =
                unsafe { capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None) }
            {
                tracing::warn!("[audio] 环回采集中断（GetBuffer）：{err}");
                return;
            }
            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
            if silent || data.is_null() {
                staging.resize(staging.len() + frames as usize * 2, 0);
            } else {
                let byte_len = frames as usize * src_channels * sample_bytes;
                let raw = unsafe { std::slice::from_raw_parts(data, byte_len) };
                append_capture_samples(&mut staging, raw, frames as usize, src_channels, is_float);
            }
            let _ = unsafe { capture.ReleaseBuffer(frames) };
            packet = match unsafe { capture.GetNextPacketSize() } {
                Ok(p) => p,
                Err(err) => {
                    tracing::warn!("[audio] 环回采集中断（GetNextPacketSize）：{err}");
                    return;
                }
            };
        }
        drain_staging_chunks(
            &mut staging,
            queue,
            rate,
            rc_win32core::host_time_us() as u32,
        );
    }
}

impl AudioCapture for LoopbackCapture {
    fn try_recv_frame(&mut self) -> Option<PcmFrame> {
        self.queue.lock().expect("audio queue 锁").pop_front()
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u8 {
        self.channels
    }

    fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    /// 采集流还在不在：显式 `stop` 过、泵线程已经退出（设备被切换 / 停用）都算停了。
    ///
    /// core 的 `host_bridge` 靠它发现采集掉线并自动重建，所以设备失效不能假装还在采。
    fn is_stopped(&self) -> bool {
        let running = match &self.thread {
            Some(thread) => !thread.is_finished(),
            None => false,
        };
        self.stop_flag.load(Ordering::SeqCst) || !running
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_is_graceful_without_device() {
        // 无音频端点的环境（CI/远程会话）应优雅失败而非 panic
        let _ = LoopbackCapture::new();
    }

    #[test]
    fn is_stopped_follows_the_pump_thread() {
        // 有音频设备的环境：刚创建时在采，stop 之后算停了（没有设备就跳过）
        let Ok(mut capture) = LoopbackCapture::new() else {
            return;
        };
        assert!(!capture.is_stopped(), "泵线程还在跑，不算停");
        capture.stop();
        assert!(capture.is_stopped(), "显式 stop 之后要报告已停止");
    }

    #[test]
    fn staging_accumulates_across_10ms_polls() {
        let mut staging = Vec::new();
        let queue = Mutex::new(VecDeque::new());

        let mut raw_10ms = Vec::with_capacity(480 * 2 * 4);
        for _ in 0..480 {
            raw_10ms.extend_from_slice(&0.5_f32.to_le_bytes());
            raw_10ms.extend_from_slice(&(-0.5_f32).to_le_bytes());
        }

        // 首次 10ms（480 帧）未满 20ms，不应出队，但必须保留余数
        append_capture_samples(&mut staging, &raw_10ms, 480, 2, true);
        drain_staging_chunks(&mut staging, &queue, 48_000, 1000);
        assert_eq!(queue.lock().unwrap().len(), 0);
        assert_eq!(staging.len(), 960);

        // 第二次 10ms（480 帧）拼满 20ms（1920 采样），应出队 1 帧且余数归零
        append_capture_samples(&mut staging, &raw_10ms, 480, 2, true);
        drain_staging_chunks(&mut staging, &queue, 48_000, 2000);
        assert_eq!(staging.len(), 0);
        let guard = queue.lock().unwrap();
        assert_eq!(guard.len(), 1);
        assert_eq!(guard[0].sample_rate, 48_000);
        assert_eq!(guard[0].channels, 2);
        assert_eq!(guard[0].samples.len(), 1920);
        drop(guard);

        // 第三次 10ms 应继续在 staging 中保留 960 采样等待后续拼接
        append_capture_samples(&mut staging, &raw_10ms, 480, 2, true);
        drain_staging_chunks(&mut staging, &queue, 48_000, 3000);
        assert_eq!(queue.lock().unwrap().len(), 1);
        assert_eq!(staging.len(), 960);
    }

    #[test]
    fn multichannel_and_44k1_chunking() {
        let mut staging = Vec::new();
        let queue = Mutex::new(VecDeque::new());

        // 6 声道 @ 44.1kHz，共 882 帧（20ms）
        let mut raw = Vec::with_capacity(882 * 6 * 4);
        for i in 0..882 {
            let l = if i % 2 == 0 { 0.25_f32 } else { 0.5_f32 };
            let r = -0.25_f32;
            raw.extend_from_slice(&l.to_le_bytes());
            raw.extend_from_slice(&r.to_le_bytes());
            // 其余 4 个环绕声道填干扰值，验证不会被误读为下一帧的左右声道
            for _ in 2..6 {
                raw.extend_from_slice(&0.99_f32.to_le_bytes());
            }
        }

        append_capture_samples(&mut staging, &raw, 882, 6, true);
        drain_staging_chunks(&mut staging, &queue, 44_100, 4000);
        let guard = queue.lock().unwrap();
        assert_eq!(guard.len(), 1);
        assert_eq!(guard[0].sample_rate, 44_100);
        assert_eq!(guard[0].samples.len(), 882 * 2);
        assert_eq!(guard[0].samples[0], (0.25_f32 * 32767.0) as i16);
        assert_eq!(guard[0].samples[1], (-0.25_f32 * 32767.0) as i16);
        assert_eq!(guard[0].samples[2], (0.5_f32 * 32767.0) as i16);
    }

    #[test]
    fn pcm16_capture_samples_convert_to_stereo() {
        // 单声道 i16 复制为立体声
        let mut mono_staging = Vec::new();
        let mut mono_raw = Vec::new();
        mono_raw.extend_from_slice(&1234_i16.to_le_bytes());
        mono_raw.extend_from_slice(&(-5678_i16).to_le_bytes());
        append_capture_samples(&mut mono_staging, &mono_raw, 2, 1, false);
        assert_eq!(mono_staging, vec![1234, 1234, -5678, -5678]);

        // 双声道 i16 原样提取
        let mut stereo_staging = Vec::new();
        let mut stereo_raw = Vec::new();
        stereo_raw.extend_from_slice(&100_i16.to_le_bytes());
        stereo_raw.extend_from_slice(&200_i16.to_le_bytes());
        append_capture_samples(&mut stereo_staging, &stereo_raw, 1, 2, false);
        assert_eq!(stereo_staging, vec![100, 200]);
    }
}
