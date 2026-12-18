//! 专用无窗输入工作线程（`rc-win-input`）：有界队列 + `MouseMove` 单槽合并 + 完整 UIPI 穿透 + `SendSAS`。
//!
//! 核心不变量：
//! - **零乱序 + 零队列堆积**：高频 `MouseMove` 合并在单槽 `pending_move` 中；任意非 `MouseMove` 指令
//!   入队前必先将 `pending_move` 冲入有界 FIFO 队列（容量 64），确保「移动 → 点击」坐标 100% 严格保序；
//! - **完整 UIPI 穿透（消除首击黑洞、提权窗拖动失效与左键卡死）**：
//!   - 维护 `last_mouse` 与 `helper_held_buttons`（5-bit 掩码）；
//!   - 按下鼠标 / 滚轮时同时检 `is_secure_desktop_or_locked() || checker.point_or_foreground_is_elevated(phys_x, phys_y)`，
//!     命中时前置 `MouseMove(last_x, last_y)` 再发 `MouseButton(down)` 并置位 `helper_held_buttons`；
//!   - 抬起鼠标时只要 `(helper_held_buttons & bit) != 0 || is_secure_desktop_or_locked() || checker.foreground_is_elevated()`
//!     必经辅助器发 `up` 并清位，杜绝提权窗松键被 UIPI 吞掉导致永久卡左键；
//!   - 鼠标移动时在 `is_secure_desktop_or_locked() || helper_held_buttons != 0 || checker.foreground_is_elevated()`
//!     走辅助器（支持拖动任务管理器/框选 Admin PowerShell），普通桌面非拖动 99% 场景仍走本进程 0 ms `SendInput`；
//! - **健壮 `Ctrl+Alt+Del` → Session 0 `SendSAS`**：4-bit 左右 Ctrl/Alt 掩码匹配 `0xE053` / `0x53`，
//!   触发前先向当前活跃路径合成全部已按修饰键 `KEYUP` 并清零掩码，再异步通知 Session 0 `daemon_ipc::send_sas()`；
//! - **干净析构**：[`InputWorkerHandle`] 在 `Drop` 时发停机信号并 `join()` 工作线程，零线程泄漏。

#![allow(unsafe_code)] // SendInput / GetCursorPos / GetSystemMetrics / GetKeyState FFI 边界

use std::collections::VecDeque;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rc_appcore::desktop_ipc::HelperInputEvent;
use rc_input::{InputEvent, KeyboardLockState, MouseButton};
use rc_types::{Error, Result};
use rc_win32core::is_secure_desktop_or_locked;
use rc_win32core::token::ElevatedWindowChecker;
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY, VK_CAPITAL, VK_NUMLOCK, VK_SCROLL,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

use crate::build_unicode_inputs;
use crate::display_probe::{
    map_to_physical, map_to_virtual, query_primary_bounds, Bounds, BoundsTracker,
};
use crate::held_state::HeldInputState;
use crate::helper_client::{
    mouse_button_code, to_helper_event, HelperInputClient, HelperScreenBounds,
};
use crate::wheel_axis::WheelAxisFilter;

/// 滚轮一格的 Windows 单位（`WHEEL_DELTA`）。
pub(crate) const WHEEL_DELTA: i32 = 120;
/// 有界指令队列容量（防对端卡顿导致内存无界增长）。
const QUEUE_CAPACITY: usize = 64;
/// 受保护松键/边界事件在极端背压下的软溢出上限（永不驱逐松键，同时保持内存严格有界）。
const SOFT_OVERFLOW_CAPACITY: usize = QUEUE_CAPACITY * 2;
/// 同步回执指令（`sync_lock_state` / `inject_unicode_text`）的等待超时。
const SYNC_REPLY_TIMEOUT: Duration = Duration::from_millis(500);
/// 同步 `release_all_held` 的等待超时（覆盖最坏情况下一次紧急 helper 断连重连 4 阶段往返：250+150+250+250=900 ms）。
const SYNC_RELEASE_TIMEOUT: Duration = Duration::from_millis(1_000);
/// 本地 `Ctrl+Alt+Del` 防连发冷却窗口（配合服务端 2s 限流双保险）。
const LOCAL_SAS_COOLDOWN: Duration = Duration::from_millis(2_000);

/// 4-bit 左右 Ctrl / Alt 修饰键位掩码。
const MASK_LCTRL: u8 = 0b0001;
const MASK_RCTRL: u8 = 0b0010;
const MASK_LALT: u8 = 0b0100;
const MASK_RALT: u8 = 0b1000;

/// Set-1 扫描码常量（左/右 Ctrl、左/右 Alt、Delete / 小键盘 Delete）。
const SCAN_LCTRL: u16 = 0x001D;
const SCAN_RCTRL: u16 = 0xE01D;
const SCAN_LALT: u16 = 0x0038;
const SCAN_RALT: u16 = 0xE038;
const SCAN_DELETE_EXT: u16 = 0xE053;
const SCAN_DELETE_NUMPAD: u16 = 0x0053;

pub(crate) enum WorkerCmd {
    Inject(InputEvent),
    SetScreenBounds {
        origin_x: f64,
        origin_y: f64,
        width: u32,
        height: u32,
    },
    InjectUnicode {
        text: String,
        reply: mpsc::SyncSender<Result<()>>,
    },
    SyncLockState {
        caps: Option<bool>,
        num: Option<bool>,
        scroll: Option<bool>,
        reply: mpsc::SyncSender<Result<Option<KeyboardLockState>>>,
    },
    ReleaseAllHeld {
        waiters: Vec<mpsc::SyncSender<Result<()>>>,
    },
}

/// 轻量按键按下表（固定 8 槽、零堆分配），仅用于识别 OS 按键自动连发，
/// 避免长按 `Space`/方向键同时滚动时反复重置像素滚轮主轴；绝不拦截或改写任何按键注入。
#[derive(Default)]
struct HeldKeyTracker {
    scancodes: [u16; 8],
    len: usize,
}

impl HeldKeyTracker {
    /// 观察一条按键事件：仅当 `pressed == true` 且该扫描码此前未按下时返回 `true`（新键按下边沿）。
    fn observe(&mut self, scancode: u16, pressed: bool) -> bool {
        if pressed {
            if self.scancodes[..self.len].contains(&scancode) {
                return false;
            }
            if self.len < self.scancodes.len() {
                self.scancodes[self.len] = scancode;
                self.len += 1;
            } else {
                self.scancodes.copy_within(1.., 0);
                self.scancodes[self.scancodes.len() - 1] = scancode;
            }
            true
        } else {
            if let Some(pos) = self.scancodes[..self.len]
                .iter()
                .position(|&s| s == scancode)
            {
                self.scancodes.copy_within(pos + 1..self.len, pos);
                self.len -= 1;
            }
            false
        }
    }

    fn remove(&mut self, scancode: u16) {
        if let Some(pos) = self.scancodes[..self.len]
            .iter()
            .position(|&s| s == scancode)
        {
            self.scancodes.copy_within(pos + 1..self.len, pos);
            self.len -= 1;
        }
    }

    fn clear(&mut self) {
        self.len = 0;
    }
}

#[derive(Default)]
pub(crate) struct InputQueue {
    events: VecDeque<WorkerCmd>,
    pending_move: Option<(u16, u16)>,
    last_enqueued_bounds: Option<(u64, u64, u32, u32)>,
    wheel_axis: WheelAxisFilter,
    held_keys: HeldKeyTracker,
    release_requested: bool,
    release_waiters: Vec<mpsc::SyncSender<Result<()>>>,
    shutdown: bool,
}

impl InputQueue {
    /// 推入 `MouseMove`：永远覆写单槽 `pending_move`（高频 1,000 Hz 移动零积压）。
    pub(crate) fn push_move(&mut self, x: u16, y: u16) {
        self.pending_move = Some((x, y));
    }

    /// 显式重置像素滚轮动态主轴判定状态（如单应用窗口模式切换不同窗口但矩形相同时）。
    pub(crate) fn reset_wheel_axis(&mut self) {
        self.wheel_axis.reset();
    }

    /// 去重推入 `SetScreenBounds`：窗口模式每事件前都会重复调用，边界未变化时直接跳过，
    /// 避免打断 `pending_move` 单槽合并或灌满队列；返回 `true` 表示确实入了新边界并重置滚轮态。
    pub(crate) fn push_screen_bounds(
        &mut self,
        origin_x: f64,
        origin_y: f64,
        width: u32,
        height: u32,
    ) -> bool {
        if width == 0 || height == 0 {
            return false;
        }
        let key = (origin_x.to_bits(), origin_y.to_bits(), width, height);
        if self.last_enqueued_bounds == Some(key) {
            return false;
        }
        let pushed = self.push_ordered(WorkerCmd::SetScreenBounds {
            origin_x,
            origin_y,
            width,
            height,
        });
        if pushed {
            self.last_enqueued_bounds = Some(key);
            self.wheel_axis.reset();
        }
        pushed
    }

    /// 按到达顺序将一批输入事件入队：高频移动合并单槽，`MouseWheelPixel` 单点动态主轴过滤后保序入队。
    /// 返回 `true` 表示队列或 `pending_move` 收到新待执行项，需要唤醒工作线程。
    pub(crate) fn enqueue_batch(
        &mut self,
        events: &[InputEvent],
        wheel_now: Option<Instant>,
    ) -> bool {
        if self.shutdown {
            return false;
        }
        let mut woke = false;
        for event in events {
            match *event {
                InputEvent::Sync => {}
                InputEvent::MouseMove { x, y } => {
                    self.push_move(x, y);
                    woke = true;
                }
                InputEvent::MouseWheelPixel { dx, dy } => {
                    let ts = wheel_now.unwrap_or_else(Instant::now);
                    if let Some((fdx, fdy)) = self.wheel_axis.filter(dx, dy, ts) {
                        if self.push_ordered(WorkerCmd::Inject(InputEvent::MouseWheelPixel {
                            dx: fdx,
                            dy: fdy,
                        })) {
                            woke = true;
                        }
                    }
                }
                ev @ InputEvent::MouseWheel { .. } | ev @ InputEvent::MouseButton { .. } => {
                    self.wheel_axis.reset();
                    if self.push_ordered(WorkerCmd::Inject(ev)) {
                        woke = true;
                    }
                }
                ev @ InputEvent::Key {
                    scancode, pressed, ..
                } => {
                    if self.push_ordered(WorkerCmd::Inject(ev)) {
                        if self.held_keys.observe(scancode, pressed) {
                            self.wheel_axis.reset();
                        }
                        woke = true;
                    }
                }
            }
        }
        woke
    }

    /// 推入 `InjectUnicode` 并重置像素滚轮方向态（输入文本属于明确的交互边界）。
    pub(crate) fn push_unicode(&mut self, text: String, reply: mpsc::SyncSender<Result<()>>) {
        self.wheel_axis.reset();
        self.push_ordered(WorkerCmd::InjectUnicode { text, reply });
    }

    /// 推入 `SyncLockState`（可能由指针移动自动触发，绝不重置像素滚轮方向态）。
    pub(crate) fn push_sync_lock_state(
        &mut self,
        caps: Option<bool>,
        num: Option<bool>,
        scroll: Option<bool>,
        reply: mpsc::SyncSender<Result<Option<KeyboardLockState>>>,
    ) {
        self.push_ordered(WorkerCmd::SyncLockState {
            caps,
            num,
            scroll,
            reply,
        });
    }

    /// 带外优先请求释放全部按住键鼠：清空所有待执行 `Inject(_)` 与 `InjectUnicode`，
    /// 保留 `SetScreenBounds`（保证 `Detached -> Resume` 坐标不失配）与 `SyncLockState`。
    pub(crate) fn request_release_all(&mut self, reply: mpsc::SyncSender<Result<()>>) {
        self.release_requested = true;
        self.release_waiters.push(reply);
        self.events.retain(|cmd| {
            matches!(
                cmd,
                WorkerCmd::SetScreenBounds { .. } | WorkerCmd::SyncLockState { .. }
            )
        });
        self.pending_move = None;
        self.wheel_axis.reset();
        self.held_keys.clear();
    }

    /// 推入非 `MouseMove` 指令：先冲出待发 `pending_move` 保持严格 FIFO 坐标对齐，再受容量 64 约束入队。
    pub(crate) fn push_ordered(&mut self, cmd: WorkerCmd) -> bool {
        let flushed_move = if let Some((x, y)) = self.pending_move.take() {
            self.push_bounded(WorkerCmd::Inject(InputEvent::MouseMove { x, y }), false)
        } else {
            false
        };
        self.push_bounded(cmd, flushed_move)
    }

    fn is_protected_cmd(cmd: &WorkerCmd) -> bool {
        matches!(
            cmd,
            WorkerCmd::SetScreenBounds { .. }
                | WorkerCmd::SyncLockState { .. }
                | WorkerCmd::InjectUnicode { .. }
                | WorkerCmd::ReleaseAllHeld { .. }
                | WorkerCmd::Inject(
                    InputEvent::Key { pressed: false, .. }
                        | InputEvent::MouseButton { pressed: false, .. }
                )
        )
    }

    fn push_bounded(&mut self, cmd: WorkerCmd, protect_tail: bool) -> bool {
        // 连续 SetScreenBounds 就地合并，避免窗口拖动/缩放时撑满队列或挤占松键空间。
        if let WorkerCmd::SetScreenBounds { .. } = cmd {
            if let Some(tail @ WorkerCmd::SetScreenBounds { .. }) = self.events.back_mut() {
                *tail = cmd;
                return true;
            }
        }
        if self.events.len() >= QUEUE_CAPACITY {
            // 若本次 push_ordered 刚把 pending_move 冲到队尾，则搜索范围排除队尾 1 槽，绝不自驱逐刚冲出的移动。
            let search_len = if protect_tail {
                self.events.len().saturating_sub(1)
            } else {
                self.events.len()
            };
            // 驱逐优先级：
            // 1) 最早可合并的 MouseMove；
            // 2) 最早的 MouseWheelPixel / MouseWheel；
            // 3) 最早的 Key(down) / MouseButton(down)；
            // 绝不驱逐松键（Key/MouseButton up）、SetScreenBounds、SyncLockState 或 InjectUnicode。
            let victim = self
                .events
                .iter()
                .take(search_len)
                .position(|c| matches!(c, WorkerCmd::Inject(InputEvent::MouseMove { .. })))
                .or_else(|| {
                    self.events.iter().take(search_len).position(|c| {
                        matches!(
                            c,
                            WorkerCmd::Inject(
                                InputEvent::MouseWheelPixel { .. } | InputEvent::MouseWheel { .. }
                            )
                        )
                    })
                })
                .or_else(|| {
                    self.events.iter().take(search_len).position(|c| {
                        matches!(
                            c,
                            WorkerCmd::Inject(
                                InputEvent::Key { pressed: true, .. }
                                    | InputEvent::MouseButton { pressed: true, .. }
                            )
                        )
                    })
                });
            if let Some(pos) = victim {
                if let Some(WorkerCmd::Inject(InputEvent::Key {
                    scancode,
                    pressed: true,
                    ..
                })) = self.events.remove(pos)
                {
                    self.held_keys.remove(scancode);
                }
            } else if Self::is_protected_cmd(&cmd) {
                if self.events.len() >= SOFT_OVERFLOW_CAPACITY {
                    // 极端饱和下，优先驱逐最旧的 SetScreenBounds 腾位给最新 SetScreenBounds 或松键，绝不丢最新边界或松键。
                    if let Some(pos) = self
                        .events
                        .iter()
                        .take(search_len)
                        .position(|c| matches!(c, WorkerCmd::SetScreenBounds { .. }))
                    {
                        self.events.remove(pos);
                        if !matches!(cmd, WorkerCmd::SetScreenBounds { .. })
                            && !self
                                .events
                                .iter()
                                .any(|c| matches!(c, WorkerCmd::SetScreenBounds { .. }))
                        {
                            self.last_enqueued_bounds = None;
                        }
                    } else {
                        return false;
                    }
                }
            } else {
                // 非受保护项在全队均为受保护项时直接丢弃，绝不破坏既有松键与边界。
                return false;
            }
        }
        self.events.push_back(cmd);
        true
    }

    /// 停机清空未执行指令（`Drop` 立即唤醒工作线程退出，不拖延停机且不注入断连后残留事件）。
    pub(crate) fn request_shutdown(&mut self) {
        self.shutdown = true;
        self.release_requested = false;
        self.release_waiters.clear();
        self.events.clear();
        self.pending_move = None;
        self.wheel_axis.reset();
        self.held_keys.clear();
    }

    /// 取出下一条待执行指令：停机优先退出，其次带外 `ReleaseAllHeld`，再有序 `events`，最后 `pending_move`。
    pub(crate) fn pop_next(&mut self) -> Option<WorkerCmd> {
        if self.shutdown {
            return None;
        }
        if self.release_requested {
            self.release_requested = false;
            let waiters = std::mem::take(&mut self.release_waiters);
            return Some(WorkerCmd::ReleaseAllHeld { waiters });
        }
        if let Some(cmd) = self.events.pop_front() {
            return Some(cmd);
        }
        self.pending_move
            .take()
            .map(|(x, y)| WorkerCmd::Inject(InputEvent::MouseMove { x, y }))
    }
}

/// 专用输入工作线程控制句柄（`Drop` 时发停机信号并 `join()` 回收线程，零泄漏）。
pub(crate) struct InputWorkerHandle {
    shared: Arc<(Mutex<InputQueue>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl InputWorkerHandle {
    /// 启动专用无窗线程 `rc-win-input`。
    pub(crate) fn spawn() -> Result<Self> {
        let shared = Arc::new((Mutex::new(InputQueue::default()), Condvar::new()));
        let shared_bg = Arc::clone(&shared);
        let worker = std::thread::Builder::new()
            .name("rc-win-input".to_string())
            .spawn(move || worker_loop(shared_bg))
            .map_err(|e| Error::InvalidConfig(format!("启动 rc-win-input 线程失败：{e}")))?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    /// 投递一批输入事件（高频移动合并单槽，其余严格保序，绝不阻塞会话线程）。
    pub(crate) fn enqueue_events(&self, events: &[InputEvent]) {
        // 仅在批内实际含像素滚轮时锁外取一次单调时间，纯移动路径零额外开销。
        let wheel_now = events
            .iter()
            .any(|e| matches!(e, InputEvent::MouseWheelPixel { .. }))
            .then(Instant::now);
        let (lock, cv) = &*self.shared;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        if q.enqueue_batch(events, wheel_now) {
            cv.notify_one();
        }
    }

    /// 显式重置像素滚轮动态主轴判定状态（不入队新指令、不唤醒工作线程）。
    pub(crate) fn reset_wheel_axis(&self) {
        let (lock, _) = &*self.shared;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        q.reset_wheel_axis();
    }

    /// 有序更新目标显示器物理边界（与后续鼠标事件严格 FIFO；重复相同边界零开销跳过）。
    pub(crate) fn set_screen_bounds(&self, origin_x: f64, origin_y: f64, width: u32, height: u32) {
        let (lock, cv) = &*self.shared;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        if q.shutdown {
            return;
        }
        if q.push_screen_bounds(origin_x, origin_y, width, height) {
            cv.notify_one();
        }
    }

    /// 同步注入 Unicode 文本（最多等待 500 ms 回执，防卡死调用线程）。
    pub(crate) fn inject_unicode_text(&self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let (lock, cv) = &*self.shared;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            if q.shutdown {
                return Err(Error::InvalidConfig("输入工作线程已停机".into()));
            }
            q.push_unicode(text.to_string(), reply_tx);
            cv.notify_one();
        }
        match reply_rx.recv_timeout(SYNC_REPLY_TIMEOUT) {
            Ok(res) => res,
            Err(_) => Err(Error::InvalidConfig(
                "Unicode 文本注入回执超时（500 ms）".into(),
            )),
        }
    }

    /// 同步对齐键盘锁定键状态并返回最新硬件快照（最多等待 500 ms 回执）。
    /// 注意：`sync_lock_state` 可能在指针移动时自动触发，绝不重置像素滚轮方向态。
    pub(crate) fn sync_lock_state(
        &self,
        caps: Option<bool>,
        num: Option<bool>,
        scroll: Option<bool>,
    ) -> Result<Option<KeyboardLockState>> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let (lock, cv) = &*self.shared;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            if q.shutdown {
                return Err(Error::InvalidConfig("输入工作线程已停机".into()));
            }
            q.push_sync_lock_state(caps, num, scroll, reply_tx);
            cv.notify_one();
        }
        match reply_rx.recv_timeout(SYNC_REPLY_TIMEOUT) {
            Ok(res) => res,
            Err(_) => Err(Error::InvalidConfig("锁定键同步回执超时（500 ms）".into())),
        }
    }

    /// 同步释放全部当前按住的鼠标键、普通键与修饰键（带外高优，绝不被队列背压驱逐）。
    pub(crate) fn release_all_held(&self) -> Result<()> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let (lock, cv) = &*self.shared;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            if q.shutdown {
                return Ok(());
            }
            q.request_release_all(reply_tx);
            cv.notify_one();
        }
        match reply_rx.recv_timeout(SYNC_RELEASE_TIMEOUT) {
            Ok(res) => res,
            Err(mpsc::RecvTimeoutError::Disconnected) => Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(Error::InvalidConfig(format!(
                "释放残留按压态回执超时（{} ms）",
                SYNC_RELEASE_TIMEOUT.as_millis()
            ))),
        }
    }
}

impl Drop for InputWorkerHandle {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.shared;
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            q.request_shutdown();
            cv.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// 4-bit 左右 Ctrl/Alt 状态追踪 + `Ctrl+Alt+Del` 匹配器（纯逻辑，独立单测验证）。
#[derive(Debug, Default)]
pub(crate) struct SasKeyTracker {
    mask: u8,
    last_sas_at: Option<Instant>,
}

impl SasKeyTracker {
    /// 清空当前修饰键按压掩码（供 `release_all_held` 同步复位，防重连后按单键 `Delete` 误触 SAS）。
    pub(crate) fn reset(&mut self) {
        self.mask = 0;
    }

    /// 处理一条键盘扫描码事件：
    /// - 返回 `Some((release_scancodes, should_trigger))` 表示命中 `Ctrl+Alt+Del`：
    ///   `release_scancodes` 为待释放修饰键列表（掩码已清零），`should_trigger` 受 2s 本地冷却门控；
    /// - 返回 `None` 表示普通按键事件（已更新 4-bit 掩码）。
    pub(crate) fn take_sas_trigger(
        &mut self,
        scancode: u16,
        pressed: bool,
        now: Instant,
    ) -> Option<(Vec<u16>, bool)> {
        let bit = match scancode {
            SCAN_LCTRL => MASK_LCTRL,
            SCAN_RCTRL => MASK_RCTRL,
            SCAN_LALT => MASK_LALT,
            SCAN_RALT => MASK_RALT,
            _ => 0,
        };
        if bit != 0 {
            if pressed {
                self.mask |= bit;
            } else {
                self.mask &= !bit;
            }
            return None;
        }
        let is_delete = scancode == SCAN_DELETE_EXT || scancode == SCAN_DELETE_NUMPAD;
        let ctrl_held = (self.mask & (MASK_LCTRL | MASK_RCTRL)) != 0;
        let alt_held = (self.mask & (MASK_LALT | MASK_RALT)) != 0;
        if pressed && is_delete && ctrl_held && alt_held {
            let held = self.held_scancodes();
            self.mask = 0;
            let trigger = self
                .last_sas_at
                .is_none_or(|t| now.saturating_duration_since(t) >= LOCAL_SAS_COOLDOWN);
            if trigger {
                self.last_sas_at = Some(now);
            }
            return Some((held, trigger));
        }
        None
    }

    fn held_scancodes(&self) -> Vec<u16> {
        let mut out = Vec::with_capacity(4);
        if (self.mask & MASK_LCTRL) != 0 {
            out.push(SCAN_LCTRL);
        }
        if (self.mask & MASK_RCTRL) != 0 {
            out.push(SCAN_RCTRL);
        }
        if (self.mask & MASK_LALT) != 0 {
            out.push(SCAN_LALT);
        }
        if (self.mask & MASK_RALT) != 0 {
            out.push(SCAN_RALT);
        }
        out
    }
}

struct WorkerState {
    bounds: BoundsTracker,
    checker: ElevatedWindowChecker,
    helper: HelperInputClient,
    last_mouse: Option<(u16, u16, i32, i32)>,
    held: HeldInputState,
    sas_tracker: SasKeyTracker,
}

impl WorkerState {
    fn new() -> Self {
        let probed = query_primary_bounds();
        let bounds = BoundsTracker::new(probed, Instant::now());
        let mut helper = HelperInputClient::new();
        // 惰性客户端此时未建连：仅记录边界，建连后自动重放（零 I/O）
        helper.set_screen_bounds(helper_bounds(bounds.current()));
        tracing::info!(
            "[input] 注入目标屏幕初始边界 {}x{} @({},{})（{}）",
            bounds.current().width,
            bounds.current().height,
            bounds.current().origin_x,
            bounds.current().origin_y,
            if probed.is_some() {
                "主显示器探测"
            } else {
                "探测失败，回退默认"
            }
        );
        Self {
            bounds,
            checker: ElevatedWindowChecker::new(),
            helper,
            last_mouse: None,
            held: HeldInputState::default(),
            sas_tracker: SasKeyTracker::default(),
        }
    }

    fn to_physical(&self, x: u16, y: u16) -> (i32, i32) {
        map_to_physical(self.bounds.current(), x, y)
    }

    /// core 未显式下发边界时按 1 s 节流重新探测主屏物理边界（显示模式 / 缩放变化后自愈）。
    fn refresh_implicit_bounds(&mut self) {
        let Some(new_bounds) = self
            .bounds
            .maybe_refresh(Instant::now(), query_primary_bounds)
        else {
            return;
        };
        tracing::info!(
            "[input] 注入目标屏幕边界变化 → {}x{} @({},{})",
            new_bounds.width,
            new_bounds.height,
            new_bounds.origin_x,
            new_bounds.origin_y
        );
        self.apply_bounds_side_effects(new_bounds);
    }

    /// 边界变化后的联动：同步辅助器客户端并按新边界重算最近一次鼠标物理坐标。
    fn apply_bounds_side_effects(&mut self, bounds: Bounds) {
        self.helper.set_screen_bounds(helper_bounds(bounds));
        if let Some((x, y, _, _)) = self.last_mouse {
            let (px, py) = map_to_physical(bounds, x, y);
            self.last_mouse = Some((x, y, px, py));
        }
    }

    fn to_virtual(&self, x: u16, y: u16) -> (i32, i32) {
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        map_to_virtual(self.bounds.current(), x, y, (vx, vy, vw, vh))
    }

    fn current_pointer_physical(&self) -> (i32, i32) {
        if let Some((_, _, px, py)) = self.last_mouse {
            return (px, py);
        }
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_ok() {
            (pt.x, pt.y)
        } else {
            (0, 0)
        }
    }

    fn handle_event(&mut self, event: InputEvent) {
        if matches!(
            event,
            InputEvent::MouseMove { .. }
                | InputEvent::MouseButton { .. }
                | InputEvent::MouseWheel { .. }
                | InputEvent::MouseWheelPixel { .. }
        ) {
            self.refresh_implicit_bounds();
        }
        match event {
            InputEvent::Sync => {}
            InputEvent::MouseMove { x, y } => {
                let (px, py) = self.to_physical(x, y);
                self.last_mouse = Some((x, y, px, py));
                let locked = is_secure_desktop_or_locked();
                if locked && crate::lock_screen_unlock::is_lock_screen_unlock_active() {
                    return;
                }
                let use_helper = locked
                    || self.held.has_helper_held_buttons()
                    || self.checker.foreground_is_elevated();
                if use_helper {
                    match self
                        .helper
                        .inject_events(&[HelperInputEvent::MouseMove { x, y }])
                    {
                        Ok(()) => return,
                        Err(err) => {
                            tracing::debug!("[input] helper MouseMove 失败：{err}");
                            if locked {
                                return;
                            }
                            let (nx, ny) = self.to_virtual(x, y);
                            let input = [mouse_input(
                                (MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)
                                    .0,
                                0,
                                nx,
                                ny,
                            )];
                            let _ = send_local_inputs(&input);
                            return;
                        }
                    }
                }
                let (nx, ny) = self.to_virtual(x, y);
                let input = [mouse_input(
                    (MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK).0,
                    0,
                    nx,
                    ny,
                )];
                if !send_local_inputs(&input) {
                    let _ = self
                        .helper
                        .inject_events(&[HelperInputEvent::MouseMove { x, y }]);
                }
            }
            InputEvent::MouseButton { button, pressed } => {
                let locked = is_secure_desktop_or_locked();
                if pressed {
                    if locked && crate::lock_screen_unlock::is_lock_screen_unlock_active() {
                        return;
                    }
                    let (px, py) = self.current_pointer_physical();
                    let use_helper = locked || self.checker.point_or_foreground_is_elevated(px, py);
                    let mut helper_batch = Vec::with_capacity(2);
                    if let Some((lx, ly, _, _)) = self.last_mouse {
                        helper_batch.push(HelperInputEvent::MouseMove { x: lx, y: ly });
                    }
                    helper_batch.push(HelperInputEvent::MouseButton {
                        button: mouse_button_code(button),
                        pressed: true,
                    });
                    if use_helper {
                        if self.helper.inject_events(&helper_batch).is_ok() {
                            self.held.record_button_down(button, true);
                            return;
                        }
                        if !locked && send_local_inputs(&[mouse_button_input(button, true)]) {
                            self.held.record_button_down(button, false);
                        }
                        return;
                    }
                    let input = [mouse_button_input(button, true)];
                    if send_local_inputs(&input) {
                        self.held.record_button_down(button, false);
                    } else if self.helper.inject_events(&helper_batch).is_ok() {
                        self.held.record_button_down(button, true);
                    }
                } else {
                    let was_helper_held = self.held.take_button_up(button);
                    let use_helper =
                        was_helper_held || locked || self.checker.foreground_is_elevated();
                    if use_helper {
                        let res = self.helper.inject_events(&[HelperInputEvent::MouseButton {
                            button: mouse_button_code(button),
                            pressed: false,
                        }]);
                        if res.is_err() && !locked {
                            let _ = send_local_inputs(&[mouse_button_input(button, false)]);
                        }
                        return;
                    }
                    let input = [mouse_button_input(button, false)];
                    if !send_local_inputs(&input) {
                        let _ = self.helper.inject_events(&[HelperInputEvent::MouseButton {
                            button: mouse_button_code(button),
                            pressed: false,
                        }]);
                    }
                }
            }
            InputEvent::MouseWheel { delta, horizontal } => {
                let (px, py) = self.current_pointer_physical();
                let locked = is_secure_desktop_or_locked();
                if locked && crate::lock_screen_unlock::is_lock_screen_unlock_active() {
                    return;
                }
                let use_helper = locked || self.checker.point_or_foreground_is_elevated(px, py);
                let flag = if horizontal {
                    MOUSEEVENTF_HWHEEL.0
                } else {
                    MOUSEEVENTF_WHEEL.0
                };
                let input = [mouse_input(flag, i32::from(delta) * WHEEL_DELTA, 0, 0)];
                if use_helper {
                    if self
                        .helper
                        .inject_events(&[HelperInputEvent::MouseWheel { delta, horizontal }])
                        .is_err()
                        && !locked
                    {
                        let _ = send_local_inputs(&input);
                    }
                    return;
                }
                if !send_local_inputs(&input) {
                    let _ = self
                        .helper
                        .inject_events(&[HelperInputEvent::MouseWheel { delta, horizontal }]);
                }
            }
            InputEvent::MouseWheelPixel { dx, dy } => {
                if dx == 0 && dy == 0 {
                    return;
                }
                let (px, py) = self.current_pointer_physical();
                let locked = is_secure_desktop_or_locked();
                if locked && crate::lock_screen_unlock::is_lock_screen_unlock_active() {
                    return;
                }
                let use_helper = locked || self.checker.point_or_foreground_is_elevated(px, py);
                let mut inputs = Vec::with_capacity(2);
                if dy != 0 {
                    inputs.push(mouse_input(MOUSEEVENTF_WHEEL.0, i32::from(dy), 0, 0));
                }
                if dx != 0 {
                    inputs.push(mouse_input(MOUSEEVENTF_HWHEEL.0, -i32::from(dx), 0, 0));
                }
                if use_helper {
                    if self
                        .helper
                        .inject_events(&[HelperInputEvent::MouseWheelPixel { dx, dy }])
                        .is_err()
                        && !locked
                        && !inputs.is_empty()
                    {
                        let _ = send_local_inputs(&inputs);
                    }
                    return;
                }
                if !inputs.is_empty() && !send_local_inputs(&inputs) {
                    let _ = self
                        .helper
                        .inject_events(&[HelperInputEvent::MouseWheelPixel { dx, dy }]);
                }
            }
            InputEvent::Key {
                scancode,
                pressed,
                modifiers: _,
            } => {
                let locked = is_secure_desktop_or_locked();
                // 锁屏密码自动注入进行中：优先抑制一切实时键按下（含 Ctrl+Alt+Del），
                // 避免干扰 Winlogon 密码焦点或消耗 2s SendSAS 冷却；键抬起仍放行以防粘键。
                if pressed && locked && crate::lock_screen_unlock::is_lock_screen_unlock_active() {
                    return;
                }
                // 检测 Ctrl+Alt+Del：先向当前活跃路径释放已按下修饰键，再通知 Session 0 SendSAS
                if let Some((held_mods, should_trigger)) =
                    self.sas_tracker
                        .take_sas_trigger(scancode, pressed, Instant::now())
                {
                    let any_mod_helper = self.held.remove_keys_returning_any_helper(&held_mods);
                    let use_helper =
                        any_mod_helper || locked || self.checker.foreground_is_elevated();
                    if !held_mods.is_empty() {
                        let up_events: Vec<HelperInputEvent> = held_mods
                            .iter()
                            .map(|&sc| HelperInputEvent::Key {
                                scancode: sc,
                                pressed: false,
                            })
                            .collect();
                        let up_inputs: Vec<INPUT> =
                            held_mods.iter().map(|&sc| key_input(sc, false)).collect();
                        if use_helper {
                            if self.helper.inject_events(&up_events).is_err() && !locked {
                                let _ = send_local_inputs(&up_inputs);
                            }
                        } else if !send_local_inputs(&up_inputs) {
                            let _ = self.helper.inject_events(&up_events);
                        }
                    }
                    if should_trigger {
                        let _ = std::thread::Builder::new()
                            .name("rc-send-sas".to_string())
                            .spawn(|| match rc_appcore::daemon_ipc::send_sas() {
                                Ok(triggered) => {
                                    tracing::info!(
                                        "[input] Ctrl+Alt+Del 已转发 Session 0 SendSAS（triggered={triggered}）"
                                    );
                                }
                                Err(err) => {
                                    tracing::warn!("[input] 触发 Session 0 SendSAS 失败：{err}");
                                }
                            });
                    }
                    return;
                }

                let input = [key_input(scancode, pressed)];
                if pressed {
                    let use_helper = locked || self.checker.foreground_is_elevated();
                    if use_helper {
                        if self
                            .helper
                            .inject_events(&[HelperInputEvent::Key {
                                scancode,
                                pressed: true,
                            }])
                            .is_ok()
                        {
                            self.held.record_key_down(scancode, true);
                            return;
                        }
                        if !locked && send_local_inputs(&input) {
                            self.held.record_key_down(scancode, false);
                        }
                        return;
                    }
                    if send_local_inputs(&input) {
                        self.held.record_key_down(scancode, false);
                    } else if self
                        .helper
                        .inject_events(&[HelperInputEvent::Key {
                            scancode,
                            pressed: true,
                        }])
                        .is_ok()
                    {
                        self.held.record_key_down(scancode, true);
                    }
                } else {
                    let was_helper_held = self.held.take_key_up(scancode);
                    let use_helper =
                        was_helper_held || locked || self.checker.foreground_is_elevated();
                    if use_helper {
                        if self
                            .helper
                            .inject_events(&[HelperInputEvent::Key {
                                scancode,
                                pressed: false,
                            }])
                            .is_err()
                            && !locked
                        {
                            let _ = send_local_inputs(&input);
                        }
                        return;
                    }
                    if !send_local_inputs(&input) {
                        let _ = self.helper.inject_events(&[HelperInputEvent::Key {
                            scancode,
                            pressed: false,
                        }]);
                    }
                }
            }
        }
    }

    /// 统一释放所有仍按住的鼠标按键、普通键与修饰键（严格单一有序批，幂等零卡死）。
    fn release_all_held(&mut self, on_drop: bool) -> Result<()> {
        self.sas_tracker.reset();
        let plan = self.held.drain_release_plan();
        if plan.events.is_empty() {
            return Ok(());
        }
        let mut local_inputs = Vec::with_capacity(plan.events.len());
        let mut helper_events = Vec::with_capacity(plan.events.len());
        for ev in &plan.events {
            match *ev {
                InputEvent::MouseButton { button, pressed } => {
                    local_inputs.push(mouse_button_input(button, pressed));
                }
                InputEvent::Key {
                    scancode, pressed, ..
                } => {
                    local_inputs.push(key_input(scancode, pressed));
                }
                _ => {}
            }
            if let Some(hev) = to_helper_event(ev) {
                helper_events.push(hev);
            }
        }
        let locked = is_secure_desktop_or_locked();
        let prelogin = rc_win32core::is_prelogin_mode();
        let prefer_helper = plan.needs_helper || locked || self.checker.foreground_is_elevated();
        if prefer_helper {
            let helper_res = if on_drop {
                self.helper.inject_events_on_existing_urgent(&helper_events)
            } else {
                self.helper.inject_events_urgent(&helper_events, !prelogin)
            };
            if helper_res.is_ok() {
                return Ok(());
            }
            if !locked && !prelogin && send_local_inputs(&local_inputs) {
                return Ok(());
            }
            if let Err(err) = helper_res {
                tracing::debug!(
                    "[input] release_all_held helper 释放未送达（on_drop={on_drop}）：{err}"
                );
            }
            return Ok(());
        }
        if send_local_inputs(&local_inputs) {
            return Ok(());
        }
        if on_drop {
            let _ = self.helper.inject_events_on_existing_urgent(&helper_events);
        } else {
            let _ = self.helper.inject_events_urgent(&helper_events, !prelogin);
        }
        Ok(())
    }

    fn handle_unicode(&mut self, text: &str) -> Result<()> {
        let locked = is_secure_desktop_or_locked();
        if locked && crate::lock_screen_unlock::is_lock_screen_unlock_active() {
            return Ok(());
        }
        let use_helper = locked || self.checker.foreground_is_elevated();
        if use_helper {
            match self.helper.inject_unicode(text) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    if locked {
                        return Err(Error::InvalidConfig(err));
                    }
                    let inputs = build_unicode_inputs(text);
                    if inputs.is_empty() || send_local_inputs(&inputs) {
                        return Ok(());
                    }
                    return Err(Error::InvalidConfig(err));
                }
            }
        }
        let inputs = build_unicode_inputs(text);
        if inputs.is_empty() {
            return Ok(());
        }
        if send_local_inputs(&inputs) {
            return Ok(());
        }
        self.helper
            .inject_unicode(text)
            .map_err(Error::InvalidConfig)
    }

    fn handle_sync_lock_state(
        &mut self,
        caps: Option<bool>,
        num: Option<bool>,
        scroll: Option<bool>,
    ) -> Result<Option<KeyboardLockState>> {
        let locked = is_secure_desktop_or_locked();
        if locked && crate::lock_screen_unlock::is_lock_screen_unlock_active() {
            return Ok(None);
        }
        let use_helper = locked || self.checker.foreground_is_elevated();
        let mut helper_tried = false;
        if use_helper {
            helper_tried = true;
            match self.helper.sync_lock_state(caps, num, scroll) {
                Ok((c, n, s)) => {
                    return Ok(Some(KeyboardLockState {
                        caps_lock: c,
                        num_lock: n,
                        scroll_lock: s,
                    }));
                }
                Err(err) if locked => return Err(Error::InvalidConfig(err)),
                Err(_) => {}
            }
        }
        let keys = [
            (VK_CAPITAL.0, 0x3A, false, caps),
            (VK_NUMLOCK.0, 0x45, true, num),
            (VK_SCROLL.0, 0x46, false, scroll),
        ];
        let mut flips = Vec::new();
        for (vk, scan, extended, want) in keys {
            let Some(want) = want else {
                continue;
            };
            if want != lock_toggle_state(vk) {
                flips.push((vk, scan, extended));
            }
        }
        for (vk, scan, extended) in flips {
            let inputs = lock_flip_inputs(vk, scan, extended);
            if !send_local_inputs(&inputs) {
                if !helper_tried {
                    if let Ok((c, n, s)) = self.helper.sync_lock_state(caps, num, scroll) {
                        return Ok(Some(KeyboardLockState {
                            caps_lock: c,
                            num_lock: n,
                            scroll_lock: s,
                        }));
                    }
                }
                return Err(Error::InvalidConfig("锁定键翻转被目标上下文拦截".into()));
            }
        }
        Ok(Some(KeyboardLockState {
            caps_lock: lock_toggle_state(VK_CAPITAL.0),
            num_lock: lock_toggle_state(VK_NUMLOCK.0),
            scroll_lock: lock_toggle_state(VK_SCROLL.0),
        }))
    }
}

fn worker_loop(shared: Arc<(Mutex<InputQueue>, Condvar)>) {
    let mut state = WorkerState::new();
    let (lock, cv) = &*shared;
    loop {
        let cmd = {
            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if q.shutdown {
                    break None;
                }
                if let Some(next) = q.pop_next() {
                    break Some(next);
                }
                q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(cmd) = cmd else {
            break;
        };
        match cmd {
            WorkerCmd::Inject(event) => state.handle_event(event),
            WorkerCmd::SetScreenBounds {
                origin_x,
                origin_y,
                width,
                height,
            } => {
                let explicit = Bounds {
                    origin_x,
                    origin_y,
                    width,
                    height,
                };
                state.bounds.set_explicit(explicit);
                state.apply_bounds_side_effects(explicit);
            }
            WorkerCmd::InjectUnicode { text, reply } => {
                let res = state.handle_unicode(&text);
                let _ = reply.send(res);
            }
            WorkerCmd::SyncLockState {
                caps,
                num,
                scroll,
                reply,
            } => {
                let res = state.handle_sync_lock_state(caps, num, scroll);
                let _ = reply.send(res);
            }
            WorkerCmd::ReleaseAllHeld { waiters } => {
                let res = state.release_all_held(false);
                match res {
                    Ok(()) => {
                        for tx in waiters {
                            let _ = tx.send(Ok(()));
                        }
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        for tx in waiters {
                            let _ = tx.send(Err(Error::InvalidConfig(msg.clone())));
                        }
                    }
                }
            }
        }
    }
    // 停机退出前幂等兜底释放所有残留按压态（零重连阻塞，空集 0 ms 返回）。
    let _ = state.release_all_held(true);
}

/// 跟踪器边界 → 辅助器客户端边界（物理像素取整）。
fn helper_bounds(bounds: Bounds) -> HelperScreenBounds {
    HelperScreenBounds {
        origin_x: bounds.origin_x.round() as i32,
        origin_y: bounds.origin_y.round() as i32,
        width: bounds.width,
        height: bounds.height,
    }
}

fn send_local_inputs(inputs: &[INPUT]) -> bool {
    if inputs.is_empty() {
        return true;
    }
    // 登录前受限模式严禁走本进程直接 SendInput（必须全部经 desktop-helper 三重零泄露门禁）
    if rc_win32core::is_prelogin_mode() {
        return false;
    }
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    sent as usize == inputs.len()
}

pub(crate) fn mouse_input(flags: u32, mouse_data: i32, dx: i32, dy: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data as u32,
                dwFlags: MOUSE_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn mouse_button_input(button: MouseButton, pressed: bool) -> INPUT {
    let (down, up, data) = match button {
        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
        MouseButton::X1 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
        MouseButton::X2 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
    };
    let flag = if pressed { down.0 } else { up.0 };
    mouse_input(flag, data, 0, 0)
}

pub(crate) fn key_input(scancode: u16, pressed: bool) -> INPUT {
    let extended = (scancode & 0xE000) == 0xE000;
    let code = scancode & 0xFF;
    let mut flags = KEYEVENTF_SCANCODE.0;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY.0;
    }
    if !pressed {
        flags |= KEYEVENTF_KEYUP.0;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: code,
                dwFlags: KEYBD_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

pub(crate) fn lock_flip_inputs(vk: u16, scancode: u16, extended: bool) -> Vec<INPUT> {
    let make = |pressed: bool| {
        let mut flags = 0u32;
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY.0;
        }
        if !pressed {
            flags |= KEYEVENTF_KEYUP.0;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: scancode,
                    dwFlags: KEYBD_EVENT_FLAGS(flags),
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    };
    vec![make(true), make(false)]
}

fn lock_toggle_state(vk: u16) -> bool {
    unsafe { (GetKeyState(i32::from(vk)) & 1) != 0 }
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
