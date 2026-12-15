//! 控制端单应用窗口多流解码与 D3D11 渲染后台管线。

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_d3d11::SharedDevice;
use rc_decode::{DecodeOutput, Decoder};
use rc_decode_mf::{new_decoder_on, MfDecoder, MfDecoderConfig};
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

struct StreamSlot {
    hwnd: usize,
    size: (u32, u32),
    codec: Option<Codec>,
    decoder: Option<MfDecoder>,
    renderer: Option<D3d11Renderer>,
    /// 本窗口流锁定使用的 D3D11 解码/渲染设备（置于 decoder/renderer 之后，确保最后释放）。
    device: Option<Arc<SharedDevice>>,
    awaiting_idr: bool,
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
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WindowStreamHub {
    pub(crate) fn new() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (fb_tx, fb_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("rc-window-media".into())
            .spawn(move || worker_loop(cmd_rx, fb_tx))
            .ok();
        Self {
            cmd_tx,
            fb_rx,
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
        let _ = self.cmd_tx.send(StreamCmd::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn worker_loop(cmd_rx: Receiver<StreamCmd>, fb_tx: Sender<PipelineFeedback>) {
    let mut slots: HashMap<u8, StreamSlot> = HashMap::new();
    while let Ok(cmd) = cmd_rx.recv() {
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
                slots.clear();
                break;
            }
        }
    }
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
        slot.decoder = new_decoder_on(
            MfDecoderConfig {
                codec: frame.codec,
                frame_size: Resolution::new(1280, 720),
                max_resolution: Resolution::new(4096, 4096),
                single_thread: false,
            },
            device,
        )
        .ok();
        slot.codec = Some(frame.codec);
        slot.awaiting_idr = true;
    }

    if slot.awaiting_idr && !frame.is_idr {
        slot.request_idr(frame.stream_id, 2, fb_tx);
        return;
    }

    let Some(decoder) = slot.decoder.as_mut() else {
        return;
    };
    let kind = if frame.is_idr {
        FrameKind::Idr
    } else {
        FrameKind::P
    };
    match decoder.decode(&frame.data, kind, frame.capture_ts) {
        Ok(DecodeOutput::Frame(decoded)) => {
            if frame.is_idr {
                slot.awaiting_idr = false;
                let _ = fb_tx.send(PipelineFeedback::IdrDecoded {
                    stream_id: frame.stream_id,
                    frame_seq: frame.frame_seq.0,
                });
            }
            if let Some(renderer) = slot.renderer.as_mut() {
                let _ = renderer.present(decoded);
            }
        }
        Ok(DecodeOutput::NeedKeyframe) => {
            slot.awaiting_idr = true;
            slot.request_idr(frame.stream_id, 3, fb_tx);
        }
        Ok(DecodeOutput::Nothing) => {}
        Err(err) => {
            tracing::debug!("[window-mode] stream {} 解码失败：{err}", frame.stream_id);
            slot.awaiting_idr = true;
            let _ = decoder.flush();
            slot.request_idr(frame.stream_id, 4, fb_tx);
        }
    }
}
