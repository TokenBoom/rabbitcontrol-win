//! WASAPI 按进程树音频回环采集（Win10 2004+ `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`）。
//!
//! 支持单应用多根进程与 `app_ids` 补充解析：
//! - 合并 `filter.pids` 与按 `filter.app_ids`（规范化可执行路径或进程名）匹配到的活跃进程；
//! - 利用进程父子快照裁剪同一进程树内的子孙 PID，避免 `INCLUDE_TARGET_PROCESS_TREE` 重复采集导致音量翻倍；
//! - 上限 8 路并发根进程（`MAX_LOOPBACK_PIDS`），单路零开销直出、多路经 20ms 相位对齐混音器饱和混音；
//! - `RawActivationHandler` 独占激活事件 `HANDLE` 所有权并在最后一个 COM 引用释放时 `CloseHandle`，
//!   彻底杜绝激活超时后的 `SetEvent` Use-After-Close；
//! - 绝不在此模块触碰整机静音状态（静音所有权严格归属 core `host_bridge`）。

#![allow(unsafe_code)] // WASAPI / Win32 进程枚举 FFI 边界

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rc_audio::{AppAudioFilter, AudioCapture, PcmFrame};
use windows::core::{IUnknown, IUnknown_Vtbl, Interface, GUID, HRESULT, PROPVARIANT, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, E_NOINTERFACE, E_POINTER, HANDLE, INVALID_HANDLE_VALUE, S_OK, WAIT_OBJECT_0,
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
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    CreateEventW, OpenProcess, QueryFullProcessImageNameW, SetEvent, WaitForSingleObject,
    PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
};

const READY_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LOOPBACK_PIDS: usize = 8;
const MAX_ANCESTOR_DEPTH: usize = 32;
/// 多路进程音频 20ms 块跨线程相位对齐等待宽限：
/// 必须严格大于半帧（10ms WASAPI 引擎半周期）且小于整帧（20ms），取 16ms 可保证
/// 2–4 路任意相偏（含 10ms 精确反相）100% 锁定合并为 50Hz 单帧，同时单路活跃不积压。
const MIX_SKEW_GRACE: Duration = Duration::from_millis(16);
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

/// 独占 `event: HANDLE` 的 COM 激活回调对象：仅当全部 COM 引用（含 WASAPI 异步回调侧）
/// 释放使 `ref_count` 归零后，才在 `Drop` 中调用 `CloseHandle(event)`，杜绝超时后 Use-After-Close。
#[repr(C)]
struct RawActivationHandler {
    vtbl: *const IActivateAudioInterfaceCompletionHandler_Vtbl,
    ref_count: AtomicU32,
    event: HANDLE,
}

impl Drop for RawActivationHandler {
    fn drop(&mut self) {
        if !self.event.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.event);
            }
        }
    }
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

/// 归一化路径/应用标识（全小写、`\` 分隔）。
pub(crate) fn normalize_app_id(raw: &str) -> String {
    raw.trim().replace('/', "\\").to_lowercase()
}

/// 判断进程可执行路径是否命中目标 `app_id`（完整路径精确匹配；不含路径分隔符时按文件名匹配）。
pub(crate) fn matches_app_id(exe_path: &str, app_id: &str) -> bool {
    let norm_id = normalize_app_id(app_id);
    if norm_id.is_empty() {
        return false;
    }
    let norm_exe = normalize_app_id(exe_path);
    if norm_exe.is_empty() {
        return false;
    }
    if norm_id.contains('\\') {
        norm_exe == norm_id
    } else {
        norm_exe
            .rsplit('\\')
            .next()
            .is_some_and(|fname| fname == norm_id)
    }
}

/// 裁剪候选 PID 中的子孙进程并保持优先顺序（最多返回 `cap` 个独立根进程）。
///
/// WASAPI 使用 `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`，若同时采集父进程与子进程
/// 会导致子进程音频被双重采集；本函数向上遍历父进程链（防环、限深）仅保留最顶层候选根 PID。
/// 若因 PID 复用出现父子环且环上存在多个候选，则确定性保留在入参中最靠前的那个作为根，绝不全部丢弃。
pub(crate) fn prune_descendant_pids(
    ordered_candidates: &[u32],
    parent_map: &HashMap<u32, u32>,
    cap: usize,
) -> Vec<u32> {
    let mut unique_ordered = Vec::with_capacity(ordered_candidates.len());
    let mut order_rank = HashMap::with_capacity(ordered_candidates.len());
    for &pid in ordered_candidates {
        if pid != 0 && !order_rank.contains_key(&pid) {
            order_rank.insert(pid, unique_ordered.len());
            unique_ordered.push(pid);
        }
    }

    let mut roots = Vec::with_capacity(unique_ordered.len().min(cap));
    for (self_rank, &pid) in unique_ordered.iter().enumerate() {
        let mut cursor = pid;
        let mut visited = HashSet::new();
        visited.insert(cursor);
        let mut ancestor_candidates = Vec::new();
        let mut returned_to_self = false;
        for _ in 0..MAX_ANCESTOR_DEPTH {
            let Some(&ppid) = parent_map.get(&cursor) else {
                break;
            };
            if ppid == 0 || ppid == cursor {
                break;
            }
            if ppid == pid {
                returned_to_self = true;
                break;
            }
            if !visited.insert(ppid) {
                break;
            }
            if order_rank.contains_key(&ppid) {
                ancestor_candidates.push(ppid);
            }
            cursor = ppid;
        }
        let pruned = if returned_to_self {
            // 自身位于 PID 复用环中：仅当环上存在入参顺序更靠前的候选时才让位，确保环内保留恰好一个根。
            ancestor_candidates
                .iter()
                .any(|anc| order_rank.get(anc).is_some_and(|&r| r < self_rank))
        } else {
            !ancestor_candidates.is_empty()
        };
        if !pruned {
            roots.push(pid);
            if roots.len() >= cap {
                break;
            }
        }
    }
    roots
}

/// 将多路同采样率双声道 `PcmFrame` 饱和混音为单帧（单路直出零拷贝，时间戳取回绕感知最大值）。
pub(crate) fn mix_pcm_frames(
    mut frames: Vec<PcmFrame>,
    target_rate: u32,
    target_channels: u8,
) -> Option<PcmFrame> {
    frames.retain(|f| f.sample_rate == target_rate && f.channels == target_channels);
    if frames.is_empty() {
        return None;
    }
    if frames.len() == 1 {
        return frames.pop();
    }
    let max_len = frames.iter().map(|f| f.samples.len()).max().unwrap_or(0);
    let mut acc = vec![0i32; max_len];
    let base_ts = frames[0].timestamp_us;
    let mut best_delta = 0u32;
    for frame in &frames {
        let delta = frame.timestamp_us.wrapping_sub(base_ts);
        if delta < u32::MAX / 2 && delta > best_delta {
            best_delta = delta;
        }
        for (slot, &sample) in acc.iter_mut().zip(&frame.samples) {
            *slot += i32::from(sample);
        }
    }
    let samples = acc
        .into_iter()
        .map(|v| v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16)
        .collect();
    Some(PcmFrame {
        sample_rate: target_rate,
        channels: target_channels,
        timestamp_us: base_ts.wrapping_add(best_delta),
        samples,
    })
}

/// 相位对齐的多路队列混音决策（离线纯函数，便于单测验证无 N× 帧率风暴与无延迟堆积）。
pub(crate) fn poll_mixed_queues_at(
    queues: &[(&Mutex<VecDeque<PcmFrame>>, bool)],
    next_mix_deadline: &mut Option<Instant>,
    now: Instant,
    target_rate: u32,
    target_channels: u8,
) -> Option<PcmFrame> {
    if queues.is_empty() {
        *next_mix_deadline = None;
        return None;
    }
    if queues.len() == 1 {
        *next_mix_deadline = None;
        return queues[0]
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front();
    }

    let mut live_count = 0usize;
    let mut ready_count = 0usize;
    let mut max_queue_len = 0usize;
    for &(queue, thread_running) in queues {
        let len = queue.lock().unwrap_or_else(|e| e.into_inner()).len();
        if thread_running || len > 0 {
            live_count += 1;
        }
        if len > 0 {
            ready_count += 1;
            max_queue_len = max_queue_len.max(len);
        }
    }

    if ready_count == 0 {
        *next_mix_deadline = None;
        return None;
    }

    // 全部存活路均已就绪，或任一路积压 >= 2 帧（防延迟累积），或宽限到期 → 立即弹出混音。
    let emit_now = ready_count >= live_count
        || max_queue_len >= 2
        || next_mix_deadline.is_some_and(|deadline| now >= deadline);

    if !emit_now {
        if next_mix_deadline.is_none() {
            *next_mix_deadline = Some(now + MIX_SKEW_GRACE);
        }
        return None;
    }

    *next_mix_deadline = None;
    let mut ready = Vec::with_capacity(ready_count);
    for &(queue, _) in queues {
        if let Some(frame) = queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front() {
            ready.push(frame);
        }
    }
    mix_pcm_frames(ready, target_rate, target_channels)
}

fn query_process_image_path(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// 枚举当前进程父子关系，并按需补充命中 `app_ids` 的活跃进程 PID。
fn snapshot_process_tree_and_matches(app_ids: &[String]) -> (HashMap<u32, u32>, Vec<u32>) {
    let mut parent_map = HashMap::new();
    let mut matched_pids = Vec::new();
    let normalized_ids: Vec<String> = app_ids
        .iter()
        .map(|s| normalize_app_id(s))
        .filter(|s| !s.is_empty())
        .collect();

    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return (parent_map, matched_pids);
        };
        if snap == INVALID_HANDLE_VALUE {
            return (parent_map, matched_pids);
        }
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let pid = entry.th32ProcessID;
                let ppid = entry.th32ParentProcessID;
                if pid != 0 {
                    parent_map.insert(pid, ppid);
                    if !normalized_ids.is_empty() {
                        let exe_name = rc_win32core::wide_to_string(&entry.szExeFile);
                        let name_lower = exe_name.to_lowercase();
                        let quick_candidate = normalized_ids.iter().any(|id| {
                            if id.contains('\\') {
                                id.rsplit('\\').next().is_some_and(|f| f == name_lower)
                            } else {
                                id == &name_lower
                            }
                        });
                        if quick_candidate {
                            if let Some(full_path) = query_process_image_path(pid) {
                                if normalized_ids
                                    .iter()
                                    .any(|id| matches_app_id(&full_path, id))
                                {
                                    matched_pids.push(pid);
                                }
                            } else if normalized_ids
                                .iter()
                                .any(|id| !id.contains('\\') && id == &name_lower)
                            {
                                matched_pids.push(pid);
                            }
                        }
                    }
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    (parent_map, matched_pids)
}

fn resolve_target_pids(filter: &AppAudioFilter) -> Vec<u32> {
    let (parent_map, app_matched) = snapshot_process_tree_and_matches(&filter.app_ids);
    let mut ordered = Vec::with_capacity(filter.pids.len() + app_matched.len());
    ordered.extend(filter.pids.iter().copied().filter(|&p| p != 0));
    ordered.extend(app_matched);
    prune_descendant_pids(&ordered, &parent_map, MAX_LOOPBACK_PIDS)
}

struct PidLoopbackWorker {
    queue: Arc<Mutex<VecDeque<PcmFrame>>>,
    stop_flag: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct PendingLoopbackWorker {
    pid: u32,
    queue: Arc<Mutex<VecDeque<PcmFrame>>>,
    stop_flag: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
    ready_rx: mpsc::Receiver<Result<(u32, u8), String>>,
}

/// 按目标进程树过滤的 WASAPI 音频回环采集（支持多根进程与 `app_ids` 20ms 相位对齐混音）。
pub struct ProcessLoopbackCapture {
    workers: Vec<PidLoopbackWorker>,
    next_mix_deadline: Option<Instant>,
    stopped: bool,
    sample_rate: u32,
    channels: u8,
}

impl ProcessLoopbackCapture {
    /// 启动针对目标应用 PID / `app_ids` 的进程音频回环。
    pub fn new(filter: &AppAudioFilter) -> std::result::Result<Self, String> {
        let target_pids = resolve_target_pids(filter);
        if target_pids.is_empty() {
            return Err(
                "未提供有效的目标进程 PID 或可匹配的应用进程，无法创建按进程音频回环".into(),
            );
        }

        let mut pending: Vec<PendingLoopbackWorker> = Vec::with_capacity(target_pids.len());
        for pid in target_pids {
            let queue = Arc::new(Mutex::new(VecDeque::new()));
            let stop_flag = Arc::new(AtomicBool::new(false));
            let (ready_tx, ready_rx) = mpsc::channel::<Result<(u32, u8), String>>();
            let q_c = Arc::clone(&queue);
            let s_c = Arc::clone(&stop_flag);
            match std::thread::Builder::new()
                .name(format!("rc-audio-proc-{pid}"))
                .spawn(move || {
                    pump_and_run(pid, &q_c, &s_c, &ready_tx);
                }) {
                Ok(thread) => pending.push(PendingLoopbackWorker {
                    pid,
                    queue,
                    stop_flag,
                    thread,
                    ready_rx,
                }),
                Err(e) => {
                    // 清理已拉起的早期线程，防后台孤儿泵线程永久泄漏。
                    for w in &pending {
                        w.stop_flag.store(true, Ordering::SeqCst);
                    }
                    for w in pending {
                        let _ = w.thread.join();
                    }
                    return Err(format!("进程音频线程启动失败：{e}"));
                }
            }
        }

        let deadline = Instant::now() + READY_TIMEOUT;
        let mut active_workers = Vec::with_capacity(pending.len());
        let mut primary_format: Option<(u32, u8)> = None;
        let mut last_err: Option<String> = None;

        for PendingLoopbackWorker {
            pid,
            queue,
            stop_flag,
            thread,
            ready_rx,
        } in pending
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match ready_rx.recv_timeout(remaining) {
                Ok(Ok((rate, ch))) => {
                    if let Some((prim_rate, prim_ch)) = primary_format {
                        if rate != prim_rate || ch != prim_ch {
                            tracing::warn!(
                                pid,
                                rate,
                                ch,
                                prim_rate,
                                prim_ch,
                                "[audio] 进程音频回环格式与主路不一致，跳过该路"
                            );
                            stop_flag.store(true, Ordering::SeqCst);
                            let _ = thread.join();
                            continue;
                        }
                    } else {
                        primary_format = Some((rate, ch));
                    }
                    active_workers.push(PidLoopbackWorker {
                        queue,
                        stop_flag,
                        thread: Some(thread),
                    });
                }
                Ok(Err(err)) => {
                    tracing::debug!(pid, error = %err, "[audio] 单路进程音频回环激活失败");
                    last_err = Some(err);
                    stop_flag.store(true, Ordering::SeqCst);
                    let _ = thread.join();
                }
                Err(_) => {
                    tracing::warn!(pid, "[audio] 单路进程音频回环激活超时");
                    last_err = Some("进程音频回环激活超时".into());
                    stop_flag.store(true, Ordering::SeqCst);
                    // 超时线程内部 WaitForSingleObject(4500ms) 会自行退出，不在主线程串行阻塞 join。
                    drop(thread);
                }
            }
        }

        let Some((sample_rate, channels)) = primary_format else {
            return Err(last_err.unwrap_or_else(|| "所有目标进程音频回环均激活失败".into()));
        };

        Ok(Self {
            workers: active_workers,
            next_mix_deadline: None,
            stopped: false,
            sample_rate,
            channels,
        })
    }
}

impl Drop for ProcessLoopbackCapture {
    fn drop(&mut self) {
        self.stop();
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

    // 将 `event` 所有权立即移交 `RawActivationHandler`：仅当 COM/WASAPI 与本地引用全部释放时
    // 在 `Drop` 中关闭，彻底消除激活超时后 `SetEvent` 命中已关闭/复用句柄的风险。
    let handler = new_activation_handler(event);
    let wait_handle = event;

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

    let op = ActivateAudioInterfaceAsync(
        VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        &IAudioClient::IID,
        Some((&raw const raw_prop).cast::<PROPVARIANT>()),
        &handler,
    )
    .map_err(|e| format!("ActivateAudioInterfaceAsync 失败：{e}"))?;

    // `handler` 在当前栈帧存活，故 `wait_handle` 在 `WaitForSingleObject` 期间必然有效。
    let wait = WaitForSingleObject(wait_handle, 4500);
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
    if stop.load(Ordering::SeqCst) {
        return Ok(());
    }
    let client = activate_process_loopback_client(pid)?;
    if stop.load(Ordering::SeqCst) {
        return Ok(());
    }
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

    if ready.send(Ok((rate, 2))).is_err() {
        let _ = client.Stop();
        let _ = client.Reset();
        return Ok(());
    }
    crate::capture::pump_loop(&capture, queue, stop, rate, src_channels, is_float);
    let _ = client.Stop();
    let _ = client.Reset();
    Ok(())
}

impl AudioCapture for ProcessLoopbackCapture {
    fn try_recv_frame(&mut self) -> Option<PcmFrame> {
        if self.stopped {
            return None;
        }
        let views: Vec<(&Mutex<VecDeque<PcmFrame>>, bool)> = self
            .workers
            .iter()
            .map(|w| {
                let running = !w.stop_flag.load(Ordering::SeqCst)
                    && w.thread.as_ref().is_some_and(|t| !t.is_finished());
                (w.queue.as_ref(), running)
            })
            .collect();
        poll_mixed_queues_at(
            &views,
            &mut self.next_mix_deadline,
            Instant::now(),
            self.sample_rate,
            self.channels,
        )
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u8 {
        self.channels
    }

    fn stop(&mut self) {
        self.stopped = true;
        self.next_mix_deadline = None;
        for worker in &self.workers {
            worker.stop_flag.store(true, Ordering::SeqCst);
        }
        for worker in &mut self.workers {
            if let Some(thread) = worker.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn is_stopped(&self) -> bool {
        if self.stopped || self.workers.is_empty() {
            return true;
        }
        let any_running = self.workers.iter().any(|w| {
            !w.stop_flag.load(Ordering::SeqCst)
                && w.thread.as_ref().is_some_and(|t| !t.is_finished())
        });
        !any_running
    }

    fn is_hardware_tap_muting(&self) -> bool {
        false
    }
}

#[cfg(test)]
#[path = "process_loopback_tests.rs"]
mod tests;
