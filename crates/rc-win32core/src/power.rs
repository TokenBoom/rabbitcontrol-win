//! 电源与桌面状态（FFI 边界模块）。
//!
//! 被控端会话依赖三件事，主界面 / 后台进程 / 诊断命令行共用这一份实现：
//!
//! - [`PowerRequest`]：RAII 电源请求。会话期间阻止系统休眠（`SystemRequired`），
//!   交互会话再追加显示器常亮（`DisplayRequired`）；Drop 时 `PowerClearRequest`。
//! - [`display_is_asleep`] / [`wake_display_if_asleep`]：显示器熄屏状态与唤醒。
//!   显示器熄屏后 DWM 停止合成，DXGI 桌面复制不再出帧，被控端必须先把它点亮；
//!   状态来自系统电源通知 `GUID_CONSOLE_DISPLAY_STATE`，由专用线程接收
//!   （回调经该线程的消息队列派发，所以线程里跑着消息循环）。
//! - [`screen_is_locked`]：当前会话是否处于锁屏（UAC 安全桌面同样算）。
//!   用 WTS 会话标志而不是 `OpenInputDesktop`：部分 Windows 11 版本在锁屏时
//!   仍向后者的调用方返回 `Default` 桌面（本机 26300 实测），会误判成未锁。
//! - [`lock_workstation`]：控制端要求「锁定远端屏幕」时锁定本机桌面。
//!
//! 安全性：`unsafe` 仅限 windows-rs 投影调用点。通知线程不持有任何窗口或 COM
//! 资源，状态经原子变量发布；`REASON_CONTEXT` 引用的理由字符串随
//! [`PowerRequest`] 存活。

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_SUCCESS, HANDLE, LUID};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
    SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::Power::{
    PowerClearRequest, PowerCreateRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired,
    PowerSetRequest, PowerSettingRegisterNotification, SetThreadExecutionState,
    UnregisterPowerSettingNotification, DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, ES_DISPLAY_REQUIRED,
    EXECUTION_STATE, HPOWERNOTIFY, POWERBROADCAST_SETTING, POWER_REQUEST_TYPE,
};
use windows::Win32::System::RemoteDesktop::{
    WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW,
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK,
};
use windows::Win32::System::Shutdown::{
    InitiateSystemShutdownExW, LockWorkStation, SHTDN_REASON_FLAG_PLANNED,
    SHTDN_REASON_MAJOR_APPLICATION, SHTDN_REASON_MINOR_MAINTENANCE,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcessToken, ProcessPowerThrottling, SetProcessInformation,
    POWER_REQUEST_CONTEXT_SIMPLE_STRING, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, REASON_CONTEXT, REASON_CONTEXT_0,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, TranslateMessage, DEVICE_NOTIFY_CALLBACK, PBT_POWERSETTINGCHANGE,
};

/// 显示器电源状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayPower {
    /// 尚未收到系统通知（或通知线程起不来）。
    Unknown,
    /// 熄屏：DWM 停止合成，桌面复制不出帧。
    Off,
    /// 亮屏。
    On,
    /// 变暗（省电调光，仍在合成、仍能出帧，不算熄屏）。
    Dimmed,
}

impl DisplayPower {
    fn code(self) -> u8 {
        match self {
            DisplayPower::Unknown => 0,
            DisplayPower::Off => 1,
            DisplayPower::On => 2,
            DisplayPower::Dimmed => 3,
        }
    }

    fn from_code(code: u8) -> Self {
        match code {
            1 => DisplayPower::Off,
            2 => DisplayPower::On,
            3 => DisplayPower::Dimmed,
            _ => DisplayPower::Unknown,
        }
    }
}

/// `GUID_CONSOLE_DISPLAY_STATE`：显示器电源状态通知（数据字节 0 熄屏 / 1 亮屏 / 2 变暗）。
const GUID_CONSOLE_DISPLAY_STATE: GUID = GUID::from_u128(0x6FE69556_704A_47A0_8F24_C28D936FDA47);

/// 唤醒显示器最长等待（与 macOS 参考实现一致）。
const MAX_WAKE_WAIT: Duration = Duration::from_secs(5);
/// 唤醒后每 50 ms 轮询一次是否已亮屏。
const WAKE_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// 唤醒后若超过 150 ms 仍处于熄屏态，则补发一次零净位移鼠标微移打破 Modern Standby / 驱动抑制。
const WAKE_NUDGE_DELAY: Duration = Duration::from_millis(150);
/// `is_secure_desktop_or_locked()` 进程内无锁微缓存窗口（微秒，50 ms）。
const SECURE_DESKTOP_CACHE_US: u64 = 50_000;
/// 62 位时间戳掩码（留出低 2 位存 `valid_bit` 与 `locked_bit`）。
const SECURE_DESKTOP_TS_MASK: u64 = (1u64 << 62) - 1;

static DISPLAY_STATE: AtomicU8 = AtomicU8::new(0);
static STATE_KNOWN: AtomicBool = AtomicBool::new(false);
static STATE_WAITED: AtomicBool = AtomicBool::new(false);
static KNOWN: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
static START: OnceLock<()> = OnceLock::new();
/// 无锁打包缓存：`(ts_us << 2) | (valid_bit << 1) | locked_bit`。
static SECURE_DESKTOP_CACHE: AtomicU64 = AtomicU64::new(0);
/// 可选的跨进程唤醒微移钩子（由平台层注册，委托 Session N `desktop-helper` 在锁屏桌面唤醒屏幕）。
static WAKE_DISPLAY_NUDGE: OnceLock<fn() -> bool> = OnceLock::new();

/// 注册熄屏唤醒微移回调（幂等；仅首次注册生效）。
pub fn register_wake_display_nudge(callback: fn() -> bool) -> bool {
    WAKE_DISPLAY_NUDGE.set(callback).is_ok()
}

/// 发送一次零净位移相对鼠标移动（`+1, 0` 紧跟 `-1, 0`）唤醒休眠显示器。
///
/// 在 Win11 部分显卡驱动 / Modern Standby 下，`(0, 0)` 移动会被 `win32k` 优化丢弃，
/// 采用 `(+1, 0) + (-1, 0)` 可稳定触发点亮且指针净位移为 0。
pub fn send_local_wake_mouse_nudge() {
    let inputs = [
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 1,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: -1,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
    ];
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

/// 发布最新显示器电源状态并唤醒等待首个状态的调用方。
fn publish(state: DisplayPower) {
    DISPLAY_STATE.store(state.code(), Ordering::Release);
    STATE_KNOWN.store(true, Ordering::Release);
    let (lock, signal) = &KNOWN;
    if let Ok(mut known) = lock.lock() {
        *known = true;
        signal.notify_all();
    }
}

/// 电源设置回调：只认显示器电源状态通知。
unsafe extern "system" fn on_power_setting(
    _context: *const c_void,
    kind: u32,
    setting: *const c_void,
) -> u32 {
    if kind == PBT_POWERSETTINGCHANGE {
        let setting = setting as *const POWERBROADCAST_SETTING;
        if !setting.is_null()
            && (*setting).PowerSetting == GUID_CONSOLE_DISPLAY_STATE
            && (*setting).DataLength >= 1
        {
            publish(state_from_notification((*setting).Data[0]));
        }
    }
    ERROR_SUCCESS.0
}

/// 通知线程：注册电源通知 + 消息循环（回调经本线程的消息队列派发），进程存续期间常驻。
fn notify_thread() {
    // 订阅参数放在本线程的栈上：系统只记下回调指针与上下文，栈帧在整个消息循环期间不退出。
    let subscribe = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
        Callback: Some(on_power_setting),
        Context: std::ptr::null_mut(),
    };
    unsafe {
        let mut registration: *mut c_void = std::ptr::null_mut();
        let status = PowerSettingRegisterNotification(
            &GUID_CONSOLE_DISPLAY_STATE,
            DEVICE_NOTIFY_CALLBACK,
            HANDLE(&subscribe as *const _ as *mut c_void),
            &mut registration,
        );
        if status != ERROR_SUCCESS {
            // 通知拿不到：按「状态未知」处理——不算熄屏（宁可多试一次采集，
            // 也不把会话永久挂起）。
            tracing::warn!(
                "[power] 注册显示器电源通知失败：{}",
                windows::core::Error::new(
                    windows::core::HRESULT::from_win32(status.0),
                    "PowerSettingRegisterNotification",
                )
            );
            publish(DisplayPower::Unknown);
        }
        let mut message = Default::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        if !registration.is_null() {
            // HPOWERNOTIFY 在 SDK 里是裸指针，windows-rs 投影成 isize。
            let _ = UnregisterPowerSettingNotification(HPOWERNOTIFY(registration as isize));
        }
    }
}

/// 确保通知线程已启动（进程内只起一次）。
fn ensure_tracker() {
    START.get_or_init(|| {
        let spawned = std::thread::Builder::new()
            .name("rc-power-notify".into())
            .spawn(notify_thread);
        if spawned.is_err() {
            publish(DisplayPower::Unknown);
        }
    });
}

/// 当前显示器电源状态。
pub fn display_power() -> DisplayPower {
    ensure_tracker();
    if !STATE_KNOWN.load(Ordering::Acquire) && !STATE_WAITED.swap(true, Ordering::AcqRel) {
        // 注册后系统会立刻推送一次当前状态；只让第一个调用方短暂等它，
        // 免得通知迟迟不来时每次查询都卡一下。
        let deadline = Instant::now() + Duration::from_millis(200);
        let (lock, signal) = &KNOWN;
        let mut known = lock.lock().unwrap_or_else(|error| error.into_inner());
        while !*known {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (updated, _) = signal
                .wait_timeout(known, remaining)
                .unwrap_or_else(|error| error.into_inner());
            known = updated;
        }
    }
    DisplayPower::from_code(DISPLAY_STATE.load(Ordering::Acquire))
}

/// 主显示器是否处于熄屏/休眠状态。
pub fn display_is_asleep() -> bool {
    display_power() == DisplayPower::Off
}

/// 若显示器处于熄屏状态则唤醒亮屏并有界等待生效。
///
/// 唤醒分两步，缺一不可：`SetThreadExecutionState(ES_DISPLAY_REQUIRED)`（一次性）重置
/// 显示器空闲计时、把已熄灭的屏幕点亮——`PowerRequestDisplayRequired` 只能阻止
/// 「到时自动熄屏」，点不亮已经熄了的屏（本机 26300 实测）；随后用电源请求守卫
/// 维持常亮，不再依赖某个线程的执行状态。
///
/// - 已亮屏：零延迟返回 `Ok(None)`；
/// - 已触发唤醒：返回 `Ok(Some(guard))`，调用方在会话结束或不再需要时 Drop 释放，
///   持有期间显示器不会再次自动熄屏；
/// - 等待超时返回 `Err`（守卫一并释放，不影响系统原有熄屏策略）。
pub fn wake_display_if_asleep(
    reason: &str,
    max_wait: Duration,
) -> Result<Option<PowerRequest>, String> {
    let never_cancel = std::sync::atomic::AtomicBool::new(false);
    wake_display_if_asleep_cancellable(reason, max_wait, &never_cancel)
}

/// 可取消版 [`wake_display_if_asleep`]：等待亮屏期间每拍检查 `cancel`，取消时立即释放电源请求守卫返回 `Err`。
pub fn wake_display_if_asleep_cancellable(
    reason: &str,
    max_wait: Duration,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Option<PowerRequest>, String> {
    if cancel.load(Ordering::Acquire) {
        return Err("显示器唤醒已取消".to_string());
    }
    if !display_is_asleep() {
        return Ok(None);
    }
    let guard = PowerRequest::create(reason, false, true)?;
    // 返回 0 才是失败（返回上一次的执行状态）。
    if unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED) } == EXECUTION_STATE(0) {
        return Err(format!(
            "SetThreadExecutionState 失败：{}",
            windows::core::Error::from_win32()
        ));
    }
    let bounded_wait = max_wait.min(MAX_WAKE_WAIT);
    let start = Instant::now();
    let mut nudged = false;
    while display_is_asleep() {
        if cancel.load(Ordering::Acquire) {
            return Err("显示器唤醒已取消".to_string());
        }
        let elapsed = start.elapsed();
        if !nudged && elapsed >= WAKE_NUDGE_DELAY {
            nudged = true;
            let handled_by_hook = WAKE_DISPLAY_NUDGE.get().is_some_and(|cb| cb());
            if !handled_by_hook {
                send_local_wake_mouse_nudge();
            }
        }
        let remaining = bounded_wait.saturating_sub(elapsed);
        if remaining.is_zero() {
            return Err(format!("显示器唤醒超时（{} ms）", bounded_wait.as_millis()));
        }
        std::thread::sleep(remaining.min(WAKE_POLL_INTERVAL));
    }
    Ok(Some(guard))
}

/// 仅查询 WTS 会话锁屏标志（兼容部分 Win11 锁屏仍允许打开 `Default` 桌面的场景）。
fn wts_session_locked() -> bool {
    unsafe {
        let mut buffer = PWSTR::null();
        let mut bytes = 0u32;
        let queried = WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut bytes,
        );
        if queried.is_err() || buffer.is_null() {
            return false;
        }
        let locked = bytes as usize >= std::mem::size_of::<WTSINFOEXW>()
            && (*buffer.0.cast::<WTSINFOEXW>())
                .Data
                .WTSInfoExLevel1
                .SessionFlags
                == WTS_SESSIONSTATE_LOCK as i32;
        WTSFreeMemory(buffer.0.cast());
        locked
    }
}

/// 读取微秒级锁屏微缓存；仅当缓存有效且未超过 50 ms 窗口时返回 `Some(locked)`。
pub(crate) fn read_secure_desktop_cache(cache: &AtomicU64, now_us: u64) -> Option<bool> {
    let now_us = now_us & SECURE_DESKTOP_TS_MASK;
    let packed = cache.load(Ordering::Acquire);
    let valid = (packed & 0b10) != 0;
    if valid {
        let ts_us = packed >> 2;
        if now_us.saturating_sub(ts_us) < SECURE_DESKTOP_CACHE_US {
            return Some((packed & 0b01) != 0);
        }
    }
    None
}

/// 单调时间戳 CAS 写入微缓存：仅当缓存无效或 `now_us > prev_ts_us` 时更新，
/// 杜绝被抢占的慢线程或同微秒并发将旧观测值回写污染缓存；返回是否写入成功。
pub(crate) fn try_update_secure_desktop_cache(
    cache: &AtomicU64,
    now_us: u64,
    locked: bool,
) -> bool {
    let now_us = now_us & SECURE_DESKTOP_TS_MASK;
    let next = (now_us << 2) | 0b10 | u64::from(locked);
    let mut prev = cache.load(Ordering::Acquire);
    loop {
        let prev_valid = (prev & 0b10) != 0;
        let prev_ts_us = prev >> 2;
        if prev_valid && now_us <= prev_ts_us {
            return false;
        }
        match cache.compare_exchange_weak(prev, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(actual) => prev = actual,
        }
    }
}

/// 实时查询锁屏/安全桌面状态并通过微秒单调 CAS 刷新微缓存。
fn query_and_cache_secure_desktop_or_locked(now_us: u64) -> bool {
    let locked = wts_session_locked() || crate::desktop::input_desktop_is_not_default();
    let _ = try_update_secure_desktop_cache(&SECURE_DESKTOP_CACHE, now_us, locked);
    locked
}

/// 权威判定当前会话是否处于锁屏或 UAC 安全桌面（`Winlogon` / 屏保）。
///
/// 结合 `WTSSessionInfoEx(WTS_SESSIONSTATE_LOCK)` 与 [`crate::desktop::input_desktop_is_not_default`]，
/// 同时覆盖 Win11 26300 WTS 锁屏与 UAC 安全桌面（普通用户态与 `LocalSystem` 均可用，绝不调
/// `WTSQueryUserToken`），并内置 50 ms 无锁原子微缓存降低多模块轮询 RPC 开销。
pub fn is_secure_desktop_or_locked() -> bool {
    if crate::is_prelogin_mode() {
        return true;
    }
    let now_us = crate::host_time_us();
    if let Some(cached) = read_secure_desktop_cache(&SECURE_DESKTOP_CACHE, now_us) {
        return cached;
    }
    query_and_cache_secure_desktop_or_locked(now_us)
}

/// 绕过 50 ms 原子微缓存实时判定当前会话是否处于锁屏或 UAC 安全桌面，并同步刷新缓存。
///
/// 专供低频错误兜底、隐私幕布延迟激活与 DXGI 重建竞态复检使用，避免锁屏/解锁 `< 50 ms`
/// 切换窗口内读到陈旧缓存。
pub fn is_secure_desktop_or_locked_fresh() -> bool {
    if crate::is_prelogin_mode() {
        return true;
    }
    let now_us = crate::host_time_us();
    query_and_cache_secure_desktop_or_locked(now_us)
}

/// 当前会话是否处于 WTS 锁屏态（`WTS_SESSIONSTATE_LOCK`，不含普通桌面上的 UAC 提权弹窗）。
///
/// 专供远程密码解锁等需要严格区分「真实锁屏」与「UAC 安全桌面」的路径使用：
/// - 登录前受限模式（`--prelogin`）统一返回 `false`（该阶段为 `LoginWindow`，禁止盲注密码）；
/// - 普通桌面上弹出 UAC 提权框时返回 `false`，防止把 UAC 弹窗误判为锁屏而注入登录密码。
pub fn is_wts_session_locked() -> bool {
    if crate::is_prelogin_mode() {
        return false;
    }
    wts_session_locked()
}

/// 当前会话是否处于锁屏或 UAC 安全桌面（统一委托至 [`is_secure_desktop_or_locked`]）。
pub fn screen_is_locked() -> bool {
    is_secure_desktop_or_locked()
}

/// 锁定当前会话的桌面（控制端「锁定远端屏幕」）。
///
/// `LockWorkStation` 只是把锁屏请求交给系统，立即返回；真正锁上要等 Winlogon 切到
/// 锁屏桌面，随后 [`screen_is_locked`] 才会变成 `true`（core 每 250 ms 巡检一次，
/// 据此通知控制端「远端已锁屏，画面已暂停」）。已经在锁屏桌面时再调也成功，
/// 结果都一样是锁着。只在登录用户的交互会话里有效：服务（Session 0）里调用会失败，
/// 返回 `false`。
pub fn lock_workstation() -> bool {
    unsafe { LockWorkStation().is_ok() }
}

/// 把电源通知里的状态字节翻译成显示器电源状态（纯逻辑，可单测）。
fn state_from_notification(value: u8) -> DisplayPower {
    match value {
        0 => DisplayPower::Off,
        1 => DisplayPower::On,
        2 => DisplayPower::Dimmed,
        _ => DisplayPower::Unknown,
    }
}

/// 电源请求守卫：阻止会话期间系统休眠 / 显示器关闭，Drop 时自动撤销。
///
/// 理由字符串出现在 `powercfg /requests` 输出里；`REASON_CONTEXT` 只记指针，
/// 所以字符串随守卫存活到请求撤销为止。
pub struct PowerRequest {
    handle: HANDLE,
    /// 本守卫生效的请求类型（Drop 时逐项撤销）。
    active: Vec<POWER_REQUEST_TYPE>,
    /// `REASON_CONTEXT` 引用的理由字符串（必须活到请求撤销）。
    _reason: Vec<u16>,
}

// SAFETY: 守卫要跨线程移交（core 把唤醒守卫放进会话级的共享槽位，由会话线程之外的
// 线程 Drop）。内核句柄与线程无关，PowerClearRequest/CloseHandle 在任意线程调用都安全；
// 守卫独占句柄所有权，没有别名访问。
unsafe impl Send for PowerRequest {}

impl PowerRequest {
    /// 开始一个电源请求：阻止系统休眠；`interactive` 时再让显示器保持常亮。
    /// `reason` 出现在 `powercfg /requests` 输出中。
    pub fn begin(reason: &str, interactive: bool) -> Result<Self, String> {
        Self::create(reason, true, interactive)
    }

    fn create(reason: &str, system: bool, display: bool) -> Result<Self, String> {
        let reason_wide: Vec<u16> = reason.encode_utf16().chain(std::iter::once(0)).collect();
        let context = REASON_CONTEXT {
            Version: 0,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: PWSTR(reason_wide.as_ptr() as *mut u16),
            },
        };
        let handle = match unsafe { PowerCreateRequest(&context) } {
            Ok(handle) if !handle.is_invalid() => handle,
            Ok(_) => return Err("PowerCreateRequest 失败：返回了无效句柄".to_string()),
            Err(error) => return Err(format!("PowerCreateRequest 失败：{error}")),
        };
        let mut request = Self {
            handle,
            active: Vec::new(),
            _reason: reason_wide,
        };
        for request_type in [
            system.then_some(PowerRequestSystemRequired),
            display.then_some(PowerRequestDisplayRequired),
        ]
        .into_iter()
        .flatten()
        {
            unsafe { PowerSetRequest(request.handle, request_type) }
                .map_err(|error| format!("PowerSetRequest 失败：{error}"))?;
            request.active.push(request_type);
        }
        Ok(request)
    }

    /// 是否包含显示器保持唤醒。
    pub fn keeps_display_on(&self) -> bool {
        self.active.contains(&PowerRequestDisplayRequired)
    }
}

impl Drop for PowerRequest {
    fn drop(&mut self) {
        for request_type in &self.active {
            let _ = unsafe { PowerClearRequest(self.handle, *request_type) };
        }
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

/// 进程级电源节流豁免引用计数，保证并发会话交错退出时不提前恢复节流。
static THROTTLING_OPT_OUT_REFS: Mutex<usize> = Mutex::new(0);

/// 进程级电源节流退出守卫，析构时按引用计数归还默认调度策略。
pub struct PowerThrottlingGuard {
    _private: (),
}

unsafe impl Send for PowerThrottlingGuard {}

fn apply_power_throttling(control_mask: u32, state_mask: u32) -> windows::core::Result<()> {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: control_mask,
        StateMask: state_mask,
    };
    unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&state as *const PROCESS_POWER_THROTTLING_STATE).cast(),
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    }
}

impl PowerThrottlingGuard {
    /// 退出 Win11 后台执行降速（EcoQoS）与隐藏窗口定时器分辨率降频，失败时静默降级。
    pub fn opt_out() -> Self {
        if let Ok(mut refs) = THROTTLING_OPT_OUT_REFS.lock() {
            if *refs == 0 {
                let both = PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                    | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION;
                if let Err(err) = apply_power_throttling(both, 0) {
                    // 旧版 Windows 10 不识别 IGNORE_TIMER_RESOLUTION，回退为仅退出执行降速。
                    if let Err(fallback_err) =
                        apply_power_throttling(PROCESS_POWER_THROTTLING_EXECUTION_SPEED, 0)
                    {
                        tracing::debug!(
                            "[power] 退出后台电源节流失败（{err} / 回退 {fallback_err}）"
                        );
                    }
                }
            }
            *refs += 1;
        }
        Self { _private: () }
    }
}

impl Drop for PowerThrottlingGuard {
    fn drop(&mut self) {
        if let Ok(mut refs) = THROTTLING_OPT_OUT_REFS.lock() {
            if *refs > 0 {
                *refs -= 1;
                if *refs == 0 {
                    // 控制掩码置 0 以交还给系统默认电源节流策略。
                    if let Err(err) = apply_power_throttling(0, 0) {
                        tracing::debug!("[power] 恢复默认电源节流策略失败：{err}");
                    }
                }
            }
        }
    }
}

struct OwnedTokenHandle(HANDLE);

#[deny(clippy::undocumented_unsafe_blocks)]
impl Drop for OwnedTokenHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` was opened by `OpenProcessToken` and is uniquely owned here.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// 启用当前进程的 `SE_SHUTDOWN_NAME` 特权并调用 `InitiateSystemShutdownExW` 执行本机重启或关机。
///
/// 交互式普通用户与 `LocalSystem` 服务（含登录前会话）默认均具备关机特权（默认未启用）；
/// 本函数先显式调整令牌特权并检查 `GetLastError() == ERROR_SUCCESS`（防止
/// `ERROR_NOT_ALL_ASSIGNED` 静默通过），再以计划内维护原因发起电源操作。
#[deny(clippy::undocumented_unsafe_blocks)]
pub fn initiate_system_power_action(reboot: bool, force: bool) -> Result<(), String> {
    let mut raw_token = HANDLE::default();
    // SAFETY: `GetCurrentProcess()` returns a valid pseudo-handle and `raw_token` is a valid out-pointer.
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut raw_token,
        )
    }
    .map_err(|e| format!("打开当前进程访问令牌失败：{e}"))?;
    let token = OwnedTokenHandle(raw_token);

    let mut luid = LUID::default();
    // SAFETY: `SE_SHUTDOWN_NAME` is a valid NUL-terminated static wide string and `luid` is valid.
    unsafe { LookupPrivilegeValueW(PCWSTR::null(), SE_SHUTDOWN_NAME, &mut luid) }
        .map_err(|e| format!("查询 SE_SHUTDOWN_NAME 特权失败：{e}"))?;

    let tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    // SAFETY: `token.0` is a valid handle opened with `TOKEN_ADJUST_PRIVILEGES` and `tp` is initialized.
    unsafe { AdjustTokenPrivileges(token.0, false, Some(&tp), 0, None, None) }
        .map_err(|e| format!("启用关机特权失败：{e}"))?;
    // SAFETY: `GetLastError` reads the calling thread's last Win32 error set by `AdjustTokenPrivileges`.
    let last_err = unsafe { GetLastError() };
    if last_err != ERROR_SUCCESS {
        return Err(format!(
            "当前进程缺少系统关机权限（SE_SHUTDOWN_NAME 未分配：{last_err:?}）"
        ));
    }

    let msg = if reboot {
        "RabbitControl 远程重启指令正在执行"
    } else {
        "RabbitControl 远程关机指令正在执行"
    };
    let msg_wide: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
    let reason =
        SHTDN_REASON_MAJOR_APPLICATION | SHTDN_REASON_MINOR_MAINTENANCE | SHTDN_REASON_FLAG_PLANNED;
    // SAFETY: `msg_wide` is NUL-terminated and outlives the `InitiateSystemShutdownExW` call.
    unsafe {
        InitiateSystemShutdownExW(
            PCWSTR::null(),
            PCWSTR(msg_wide.as_ptr()),
            0,
            force,
            reboot,
            reason,
        )
    }
    .map_err(|e| {
        let verb = if reboot { "重启" } else { "关机" };
        format!("调用系统{verb}接口失败：{e}")
    })
}

#[cfg(test)]
#[path = "power_tests.rs"]
mod tests;
