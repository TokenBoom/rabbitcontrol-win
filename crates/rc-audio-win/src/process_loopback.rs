//! WASAPI 按进程树音频回环采集（Win10 2004+ `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`）。

#![allow(unsafe_code)] // WASAPI 进程回环 FFI 边界

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rc_audio::{AppAudioFilter, AudioCapture, PcmFrame};
use windows::core::{IUnknown, IUnknown_Vtbl, Interface, GUID, HRESULT, PROPVARIANT};
use windows::Win32::Foundation::{
    CloseHandle, E_NOINTERFACE, E_POINTER, HANDLE, S_OK, WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::{
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Vtbl, IAudioCaptureClient, IAudioClient,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

const READY_TIMEOUT: Duration = Duration::from_secs(5);
const VT_BLOB: u16 = 65;
const IID_IAGILEOBJECT: GUID = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);

#[repr(C)]
struct RawPropVariantBlob {
    vt: u16,
    w_reserved1: u16,
    w_reserved2: u16,
    w_reserved3: u16,
    cb_size: u32,
    #[cfg(target_pointer_width = "64")]
    _pad: u32,
    p_blob_data: *mut u8,
}

const _: () = {
    assert!(size_of::<RawPropVariantBlob>() == size_of::<PROPVARIANT>());
};

#[repr(C)]
struct RawActivationHandler {
    vtbl: *const IActivateAudioInterfaceCompletionHandler_Vtbl,
    ref_count: AtomicU32,
    event: HANDLE,
}

static HANDLER_VTBL: IActivateAudioInterfaceCompletionHandler_Vtbl =
    IActivateAudioInterfaceCompletionHandler_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: raw_query_interface,
            AddRef: raw_add_ref,
            Release: raw_release,
        },
        ActivateCompleted: raw_activate_completed,
    };

unsafe extern "system" fn raw_query_interface(
    this: *mut c_void,
    iid: *const GUID,
    interface: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || interface.is_null() {
        return E_POINTER;
    }
    let iid = *iid;
    if iid == IUnknown::IID
        || iid == IActivateAudioInterfaceCompletionHandler::IID
        || iid == IID_IAGILEOBJECT
    {
        raw_add_ref(this);
        *interface = this;
        S_OK
    } else {
        *interface = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn raw_add_ref(this: *mut c_void) -> u32 {
    let handler = &*this.cast::<RawActivationHandler>();
    handler.ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn raw_release(this: *mut c_void) -> u32 {
    let handler = &*this.cast::<RawActivationHandler>();
    let prev = handler.ref_count.fetch_sub(1, Ordering::Release);
    if prev == 1 {
        std::sync::atomic::fence(Ordering::Acquire);
        drop(Box::from_raw(this.cast::<RawActivationHandler>()));
    }
    prev.saturating_sub(1)
}

unsafe extern "system" fn raw_activate_completed(
    this: *mut c_void,
    _operation: *mut c_void,
) -> HRESULT {
    let handler = &*this.cast::<RawActivationHandler>();
    let _ = SetEvent(handler.event);
    S_OK
}

fn new_activation_handler(event: HANDLE) -> IActivateAudioInterfaceCompletionHandler {
    let boxed = Box::new(RawActivationHandler {
        vtbl: &HANDLER_VTBL,
        ref_count: AtomicU32::new(1),
        event,
    });
    let raw = Box::into_raw(boxed).cast::<c_void>();
    unsafe { IActivateAudioInterfaceCompletionHandler::from_raw(raw) }
}

/// 按目标进程树过滤的 WASAPI 音频回环采集。
pub struct ProcessLoopbackCapture {
    queue: Arc<Mutex<VecDeque<PcmFrame>>>,
    stop_flag: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    sample_rate: u32,
    channels: u8,
}

impl ProcessLoopbackCapture {
    /// 启动针对目标应用 PID 的进程音频回环。
    pub fn new(filter: &AppAudioFilter) -> std::result::Result<Self, String> {
        let Some(&pid) = filter.pids.first().filter(|&&p| p != 0) else {
            return Err("未提供有效的目标进程 PID，无法创建按进程音频回环".into());
        };
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(u32, u8), String>>();

        let thread = {
            let queue = Arc::clone(&queue);
            let stop_flag = Arc::clone(&stop_flag);
            std::thread::Builder::new()
                .name("rc-audio-proc-loopback".into())
                .spawn(move || {
                    pump_and_run(pid, &queue, &stop_flag, &ready_tx);
                })
                .map_err(|e| format!("进程音频线程启动失败：{e}"))?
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
                return Err("进程音频回环激活超时".into());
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

fn pump_and_run(
    pid: u32,
    queue: &Mutex<VecDeque<PcmFrame>>,
    stop: &AtomicBool,
    ready: &mpsc::Sender<Result<(u32, u8), String>>,
) {
    rc_win32core::promote_current_thread_audio();
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let owns = hr.is_ok();
        if let Err(err) = pump_inner(pid, queue, stop, ready) {
            let _ = ready.send(Err(err));
        }
        if owns {
            CoUninitialize();
        }
    }
}

unsafe fn activate_process_loopback_client(pid: u32) -> Result<IAudioClient, String> {
    let event =
        CreateEventW(None, false, false, None).map_err(|e| format!("创建激活等待事件失败：{e}"))?;

    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };

    let raw_prop = RawPropVariantBlob {
        vt: VT_BLOB,
        w_reserved1: 0,
        w_reserved2: 0,
        w_reserved3: 0,
        cb_size: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
        #[cfg(target_pointer_width = "64")]
        _pad: 0,
        p_blob_data: (&raw mut params).cast::<u8>(),
    };

    let handler = new_activation_handler(event);
    let op = ActivateAudioInterfaceAsync(
        VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        &IAudioClient::IID,
        Some((&raw const raw_prop).cast::<PROPVARIANT>()),
        &handler,
    )
    .map_err(|e| {
        let _ = CloseHandle(event);
        format!("ActivateAudioInterfaceAsync 失败：{e}")
    })?;

    let wait = WaitForSingleObject(event, 4500);
    let _ = CloseHandle(event);
    if wait != WAIT_OBJECT_0 {
        return Err("等待进程回环音频接口激活超时".into());
    }

    let mut activate_hr = HRESULT(0);
    let mut unk: Option<IUnknown> = None;
    op.GetActivateResult(&mut activate_hr, &mut unk)
        .map_err(|e| format!("GetActivateResult 失败：{e}"))?;
    activate_hr
        .ok()
        .map_err(|e| format!("进程音频回环激活返回失败：{e}"))?;
    let unk = unk.ok_or_else(|| "进程音频回环未返回 IAudioClient".to_string())?;
    unk.cast::<IAudioClient>()
        .map_err(|e| format!("转换 IAudioClient 失败：{e}"))
}

unsafe fn pump_inner(
    pid: u32,
    queue: &Mutex<VecDeque<PcmFrame>>,
    stop: &AtomicBool,
    ready: &mpsc::Sender<Result<(u32, u8), String>>,
) -> Result<(), String> {
    let client = activate_process_loopback_client(pid)?;
    let fallback_fmt = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: 2,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 48_000 * 8,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    };

    let mix = client.GetMixFormat().ok();
    let fmt_ptr = mix
        .map(|ptr| ptr as *const WAVEFORMATEX)
        .unwrap_or(&fallback_fmt);
    let (rate, raw_channels, is_float) = crate::capture::probe_mix_format(fmt_ptr);
    let src_channels = raw_channels.max(1);

    let init_res = client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_LOOPBACK,
        1_000_000,
        0,
        fmt_ptr,
        None,
    );
    if let Some(ptr) = mix {
        CoTaskMemFree(Some(ptr.cast()));
    }
    init_res.map_err(|e| format!("进程回环 Initialize 失败：{e}"))?;

    let capture: IAudioCaptureClient = client
        .GetService()
        .map_err(|e| format!("获取进程回环 CaptureClient 失败：{e}"))?;
    client
        .Start()
        .map_err(|e| format!("进程回环 Start 失败：{e}"))?;

    let _ = ready.send(Ok((rate, 2)));
    crate::capture::pump_loop(&capture, queue, stop, rate, src_channels, is_float);
    let _ = client.Stop();
    let _ = client.Reset();
    Ok(())
}

impl AudioCapture for ProcessLoopbackCapture {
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

    fn is_stopped(&self) -> bool {
        let running = match &self.thread {
            Some(thread) => !thread.is_finished(),
            None => false,
        };
        self.stop_flag.load(Ordering::SeqCst) || !running
    }

    fn is_hardware_tap_muting(&self) -> bool {
        false
    }
}
