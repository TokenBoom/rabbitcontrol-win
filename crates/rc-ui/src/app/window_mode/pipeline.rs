//! 控制端单应用窗口多流解码与 D3D11 渲染后台管线。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_d3d11::SharedDevice;
use rc_decode::{DecodeOutput, Decoder};
use rc_encode::Codec;
use rc_render::Renderer;
use rc_render_win::{D3d11Renderer, D3d11RendererConfig};
use rc_session::{WindowEncodedFrame, WindowFrameSink};
use rc_types::{FrameKind, Resolution};

#[derive(Debug, Clone)]
pub(crate) enum PipelineFeedback {
    RequestIdr { stream_id: u8, reason: u8 },
    IdrDecoded { stream_id: u8, frame_seq: u64 },
}

enum StreamCmd {
    BindWindow {
        stream_id: u8,
        hwnd: usize,
        width: u32,
        height: u32,
    },
    UnbindStream(u8),
    ResizeWindow {
        stream_id: u8,
        width: u32,
        height: u32,
    },
    Frame(WindowEncodedFrame),
    Clear,
    Shutdown,
}

/// 单窗口流连续硬解码失败熔断阈值（防运行期兜底同样失败后的死循环 IDR 风暴）。
const MAX_CONSECUTIVE_DECODE_ERRORS: u8 = 3;

struct StreamSlot {
    hwnd: usize,
    size: (u32, u32),
    codec: Option<Codec>,
    decoder: Option<Box<dyn Decoder>>,
    renderer: Option<D3d11Renderer>,
    /// 本窗口流锁定使用的 D3D11 解码/渲染设备（置于 decoder/renderer 之后，确保最后释放）。
    device: Option<Arc<SharedDevice>>,
    awaiting_idr: bool,
    pending_idr_seq: Option<u64>,
    consecutive_decode_errors: u8,
    last_idr_req: Option<Instant>,
}

impl StreamSlot {
    fn new(hwnd: usize, width: u32, height: u32) -> Self {
        let device = SharedDevice::for_decode().ok();
        let renderer = device.as_ref().and_then(|dev| {
            D3d11Renderer::from_hwnd_on(
                hwnd,
                D3d11RendererConfig {
                    size: (width.max(1), height.max(1)),
                    vsync: false,
                    session_start: None,
                    cursor_compositing: false,
                },
                Arc::clone(dev),
            )
            .ok()
        });
        Self {
            hwnd,
            size: (width.max(1), height.max(1)),
            device,
            codec: None,
            decoder: None,
            renderer,
            awaiting_idr: true,
            pending_idr_seq: None,
            consecutive_decode_errors: 0,
            last_idr_req: None,
        }
    }

    fn request_idr(&mut self, stream_id: u8, reason: u8, fb_tx: &Sender<PipelineFeedback>) {
        let now = Instant::now();
        if self
            .last_idr_req
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(400))
        {
            return;
        }
        self.last_idr_req = Some(now);
        let _ = fb_tx.send(PipelineFeedback::RequestIdr { stream_id, reason });
    }
}

/// 管理所有独立窗口流的后台解码与 D3D11 渲染。
pub(crate) struct WindowStreamHub {
    cmd_tx: Sender<StreamCmd>,
    fb_rx: Receiver<PipelineFeedback>,
    /// 退出快速中断标记：Drop 置位后工作线程跳过积压帧/绑定命令立即退出，避免 UI 线程 join 阻塞或 DXGI 死锁。
    shutdown: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WindowStreamHub {
    pub(crate) fn new() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (fb_tx, fb_rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_worker = Arc::clone(&shutdown);
        let thread = std::thread::Builder::new()
            .name("rc-window-media".into())
            .spawn(move || worker_loop(cmd_rx, fb_tx, shutdown_worker))
            .ok();
        Self {
            cmd_tx,
            fb_rx,
            shutdown,
            thread,
        }
    }

    pub(crate) fn frame_sink(&self) -> WindowFrameSink {
        let tx = self.cmd_tx.clone();
        std::sync::Arc::new(move |frame| {
            let _ = tx.send(StreamCmd::Frame(frame));
        })
    }

    pub(crate) fn bind_window(&self, stream_id: u8, hwnd: usize, width: u32, height: u32) {
        let _ = self.cmd_tx.send(StreamCmd::BindWindow {
            stream_id,
            hwnd,
            width,
            height,
        });
    }

    pub(crate) fn unbind_stream(&self, stream_id: u8) {
        let _ = self.cmd_tx.send(StreamCmd::UnbindStream(stream_id));
    }

    pub(crate) fn resize_window(&self, stream_id: u8, width: u32, height: u32) {
        let _ = self.cmd_tx.send(StreamCmd::ResizeWindow {
            stream_id,
            width,
            height,
        });
    }

    pub(crate) fn clear(&self) {
        let _ = self.cmd_tx.send(StreamCmd::Clear);
    }

    pub(crate) fn drain_feedback(&self) -> Vec<PipelineFeedback> {
        let mut out = Vec::new();
        while let Ok(fb) = self.fb_rx.try_recv() {
            out.push(fb);
        }
        out
    }
}

impl Drop for WindowStreamHub {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(StreamCmd::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn worker_loop(
    cmd_rx: Receiver<StreamCmd>,
    fb_tx: Sender<PipelineFeedback>,
    shutdown: Arc<AtomicBool>,
) {
    let mut slots: HashMap<u8, StreamSlot> = HashMap::new();
    while let Ok(cmd) = cmd_rx.recv() {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        match cmd {
            StreamCmd::BindWindow {
                stream_id,
                hwnd,
                width,
                height,
            } => {
                let mut slot = StreamSlot::new(hwnd, width, height);
                slot.request_idr(stream_id, 1, &fb_tx);
                slots.insert(stream_id, slot);
            }
            StreamCmd::UnbindStream(stream_id) => {
                slots.remove(&stream_id);
            }
            StreamCmd::ResizeWindow {
                stream_id,
                width,
                height,
            } => {
                if let Some(slot) = slots.get_mut(&stream_id) {
                    slot.size = (width.max(1), height.max(1));
                    if let Some(renderer) = slot.renderer.as_mut() {
                        let _ = renderer.resize(slot.size);
                    }
                }
            }
            StreamCmd::Frame(frame) => {
                handle_frame(&mut slots, frame, &fb_tx);
            }
            StreamCmd::Clear => {
                slots.clear();
            }
            StreamCmd::Shutdown => {
                break;
            }
        }
    }
    slots.clear();
}

fn handle_frame(
    slots: &mut HashMap<u8, StreamSlot>,
    frame: WindowEncodedFrame,
    fb_tx: &Sender<PipelineFeedback>,
) {
    let Some(slot) = slots.get_mut(&frame.stream_id) else {
        return;
    };
    if slot.device.is_none() {
        slot.device = SharedDevice::for_decode().ok();
    }
    let Some(device) = slot.device.as_ref().map(Arc::clone) else {
        return;
    };
    if slot.renderer.is_none() {
        slot.renderer = D3d11Renderer::from_hwnd_on(
            slot.hwnd,
            D3d11RendererConfig {
                size: slot.size,
                vsync: false,
                session_start: None,
                cursor_compositing: false,
            },
            Arc::clone(&device),
        )
        .ok();
    }
    if slot.codec != Some(frame.codec) {
        // 先释放旧编码解码器（回收硬件会话并推进 decoder_epoch），再在同设备按统一原厂优先路由建新解码器。
        // 初始声明尺寸固定取 1280×720 中性值（各解码器首帧即按码流 SPS/VPS/OBU 自适应），
        // 避免本地超宽/极小窗口客户端尺寸误触发原厂能力边界拒绝。
        slot.decoder = None;
        slot.pending_idr_seq = None;
        slot.consecutive_decode_errors = 0;
        match rc_platform_win::create_decoder_on_device(
            frame.codec,
            Resolution::new(1280, 720),
            device,
        ) {
            Ok((decoder, label)) => {
                tracing::debug!(
                    stream_id = frame.stream_id,
                    codec = ?frame.codec,
                    backend = label,
                    "[window-mode] 已创建窗口流解码器"
                );
                slot.decoder = Some(decoder);
                slot.awaiting_idr = true;
            }
            Err(err) => {
                tracing::warn!(
                    stream_id = frame.stream_id,
                    codec = ?frame.codec,
                    error = %err,
                    "[window-mode] 创建窗口流解码器失败，停止本编码 IDR 请求"
                );
                slot.awaiting_idr = false;
            }
        }
        slot.codec = Some(frame.codec);
    }

    // 必须先确认解码器存在再检查 awaiting_idr，防止建解码器失败或熔断后持续发送无效 IDR 请求风暴。
    if slot.decoder.is_none() {
        return;
    }

    if slot.awaiting_idr && !frame.is_idr {
        slot.request_idr(frame.stream_id, 2, fb_tx);
        return;
    }

    let kind = if frame.is_idr {
        FrameKind::Idr
    } else {
        FrameKind::P
    };
    let (decode_res, decoder_needs_kf) = {
        let Some(decoder) = slot.decoder.as_mut() else {
            return;
        };
        let res = decoder.decode(&frame.data, kind, frame.capture_ts);
        let needs_kf = decoder.needs_keyframe();
        (res, needs_kf)
    };
    match decode_res {
        Ok(DecodeOutput::Frame(decoded)) => {
            slot.consecutive_decode_errors = 0;
            slot.awaiting_idr = false;
            if let Some(idr_seq) = frame
                .is_idr
                .then_some(frame.frame_seq.0)
                .or_else(|| slot.pending_idr_seq.take())
            {
                slot.pending_idr_seq = None;
                let _ = fb_tx.send(PipelineFeedback::IdrDecoded {
                    stream_id: frame.stream_id,
                    frame_seq: idr_seq,
                });
            }
            if let Some(renderer) = slot.renderer.as_mut() {
                let _ = renderer.present(decoded);
            }
        }
        Ok(DecodeOutput::NeedKeyframe) => {
            slot.pending_idr_seq = None;
            slot.awaiting_idr = true;
            slot.request_idr(frame.stream_id, 3, fb_tx);
        }
        Ok(DecodeOutput::Nothing) => {
            // 若解码器已接收首帧 IDR 且清除内部 waiting_keyframe（仅缓冲 1 帧待后续 P 帧推出），
            // 必须同步放行后续 P 帧，避免卡死在 awaiting_idr 反复请求关键帧。
            if frame.is_idr && !decoder_needs_kf {
                slot.awaiting_idr = false;
                slot.pending_idr_seq = Some(frame.frame_seq.0);
            }
        }
        Err(err) => {
            slot.pending_idr_seq = None;
            slot.consecutive_decode_errors = slot.consecutive_decode_errors.saturating_add(1);
            if slot.consecutive_decode_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                tracing::warn!(
                    stream_id = frame.stream_id,
                    codec = ?frame.codec,
                    consecutive_errors = slot.consecutive_decode_errors,
                    error = %err,
                    "[window-mode] 窗口流解码连续失败达到熔断上限，释放解码器并停止 IDR 请求"
                );
                slot.decoder = None;
                slot.awaiting_idr = false;
            } else {
                tracing::debug!(
                    stream_id = frame.stream_id,
                    consecutive_errors = slot.consecutive_decode_errors,
                    "[window-mode] 解码失败：{err}"
                );
                slot.awaiting_idr = true;
                if let Some(decoder) = slot.decoder.as_mut() {
                    let _ = decoder.flush();
                }
                slot.request_idr(frame.stream_id, 4, fb_tx);
            }
        }
    }
}
