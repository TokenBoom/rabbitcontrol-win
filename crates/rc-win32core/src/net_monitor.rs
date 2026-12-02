//! 系统网络接口变化监听（FFI 边界模块）：`NotifyIpInterfaceChange`。
//!
//! Windows 上网卡插入拔出、地址变化、路由变化都会触发一次通知。主界面与后台被控
//! 进程各挂一个（[`NetworkChangeMonitor::spawn`]），收到变化后：
//!
//! - 信令客户端快重连（core 自己的心跳要等几十秒才放弃旧连接，切网后主动触发秒级恢复）；
//! - 活跃会话调 [`rc_client_core::session_bridge::SessionHandle::notify_network_changed`]
//!   复位路径监控的退避并预约快速直连复探（对齐 macOS v0.2.26）。
//!
//! 实现要点：系统回调线程只做一件事——`SetEvent` 唤醒自有工作线程；工作线程轮询
//! 停止标志，被唤醒就 `ResetEvent` 并调用用户回调。回调里别做重活，去抖与后续动作
//! 都交给消费方（见 `rc_appcore::net_debounce`）。
//!
//! 安全性：`unsafe` 仅限 windows-rs 投影调用点。事件句柄作为注册上下文传给系统回调，
//! 活到 `Drop` 里反注册为止；反注册（`CancelMibChangeNotify2`）之后系统不再调用回调，
//! 工作线程由停止标志 + 事件唤醒收尾，全部句柄关闭前 join。

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, WAIT_OBJECT_0};
use windows::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, NotifyIpInterfaceChange, MIB_NOTIFICATION_TYPE,
};
use windows::Win32::Networking::WinSock::AF_UNSPEC;
use windows::Win32::System::Threading::{
    CreateEventW, ResetEvent, SetEvent, WaitForSingleObject, INFINITE,
};

/// 一个网络接口变化监听器。`Drop` 时反注册并收线程，不留悬挂的系统回调。
pub struct NetworkChangeMonitor {
    /// 工作线程的停止标志（监听器被丢弃时置位）。
    stop: Arc<AtomicBool>,
    /// 自动重置事件：系统回调 `SetEvent` 唤醒工作线程，`Drop` 时也用它唤醒收尾。
    event: HANDLE,
    /// 系统注册句柄（`CancelMibChangeNotify2` 反注册用）。
    notification: HANDLE,
    /// 工作线程句柄。
    worker: Option<std::thread::JoinHandle<()>>,
}

// SAFETY: HANDLE 是进程内核对象句柄，注册与反注册不挑线程；工作线程由 JoinHandle 收尾。
unsafe impl Send for NetworkChangeMonitor {}

impl NetworkChangeMonitor {
    /// 开始监听全部地址族的网络接口 / 路由变化；每次变化在专用线程回调一次 `on_change`。
    ///
    /// 注册成功的瞬间起就可能有通知（不含一次初始通知）；同一轮变化系统常连发几条，
    /// 消费方按 `rc_appcore::net_debounce` 的 3 秒冷却窗合并即可。
    pub fn spawn(on_change: impl Fn() + Send + 'static) -> Result<Self, String> {
        // SAFETY: 回调签名按 `PIF_CALLBACK` 约定；上下文是事件句柄的裸值，活到 Drop 反注册。
        unsafe extern "system" fn wake_worker(
            context: *const c_void,
            _row: *const windows::Win32::NetworkManagement::IpHelper::MIB_IPINTERFACE_ROW,
            _kind: MIB_NOTIFICATION_TYPE,
        ) {
            // SAFETY: context 是注册时传入的事件句柄裸值，监听器活着期间一直有效。
            let _ = SetEvent(HANDLE(context.cast_mut()));
        }

        // 自动重置事件：一次 SetEvent 只放行一个等待者，不用手动清
        let event = unsafe { CreateEventW(None, false, false, None) }
            .map_err(|e| format!("创建网络变化事件失败：{e}"))?;
        let mut notification = HANDLE::default();
        // SAFETY: 事件句柄与输出指针都有效；AF_UNSPEC 监听全部地址族，
        // 不要初始通知（启动时的那一次没有意义）。
        let registered = unsafe {
            NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(wake_worker),
                Some(event.0 as *const c_void),
                false,
                &mut notification,
            )
        };
        if registered != ERROR_SUCCESS {
            // SAFETY: 事件句柄是刚创建的，还没有任何系统注册引用它。
            unsafe {
                let _ = CloseHandle(event);
            }
            return Err(format!("注册网络变化监听失败：{registered:?}"));
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        // windows-rs 的 HANDLE 不实现 Send：线程里只传裸值，用的时候再包回去
        let event_raw = event.0 as isize;
        let worker = std::thread::Builder::new()
            .name("rc-net-monitor".to_string())
            .spawn(move || {
                let event = HANDLE(event_raw as *mut c_void);
                loop {
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    // SAFETY: 事件句柄在监听器存活期间有效（Drop 先停线程再关句柄）。
                    let wait = unsafe { WaitForSingleObject(event, INFINITE) };
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    if wait == WAIT_OBJECT_0 {
                        // SAFETY: 同上。
                        unsafe {
                            let _ = ResetEvent(event);
                        }
                        on_change();
                    }
                }
            })
            .map_err(|err| format!("启动网络监听线程失败：{err}"))?;
        Ok(Self {
            stop,
            event,
            notification,
            worker: Some(worker),
        })
    }
}

impl Drop for NetworkChangeMonitor {
    fn drop(&mut self) {
        // 先反注册：之后系统不再调用回调，也不会再 SetEvent
        // SAFETY: notification 是 NotifyIpInterfaceChange 返回的注册句柄，只反注册一次。
        unsafe {
            let _ = CancelMibChangeNotify2(self.notification);
        }
        self.stop.store(true, Ordering::Release);
        // SAFETY: 唤醒可能还等在事件上的工作线程。
        unsafe {
            let _ = SetEvent(self.event);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        // SAFETY: 工作线程已退出，事件句柄再无引用者。
        unsafe {
            let _ = CloseHandle(self.event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::NetworkChangeMonitor;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// 实机观测：挂着监听器跑 `RC_NET_MONITOR_SECS` 秒（默认 30），每收到一次系统
    /// 网络变化打一行时间戳。配 `--ignored --nocapture` 用：另开一个终端触发真实的
    /// 接口变化（开关热点、禁用 / 启用虚拟网卡、插拔网线），看回调到没到、隔了多久。
    #[test]
    #[ignore]
    fn monitor_live_print() {
        let secs: u64 = std::env::var("RC_NET_MONITOR_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30);
        let start = Instant::now();
        let (tx, rx) = std::sync::mpsc::channel::<Instant>();
        let monitor =
            NetworkChangeMonitor::spawn(move || tx.send(Instant::now()).expect("通道还开着"))
                .expect("注册网络变化监听");
        eprintln!(
            "[live] 监听器已挂上，观测 {secs} 秒（启动于 {:?}）",
            std::time::SystemTime::now()
        );
        let deadline = Instant::now() + Duration::from_secs(secs);
        let mut hits = 0usize;
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let Ok(at) = rx.recv_timeout(deadline - now) else {
                break;
            };
            hits += 1;
            eprintln!("[live] 第 {hits} 次系统网络变化，启动后 {:.3?}", at - start);
        }
        drop(monitor);
        eprintln!("[live] 结束：共 {hits} 次");
    }

    /// 实机：注册得出来、丢得干净。`Drop` 必须返回——反注册之后系统不再回调，
    /// 工作线程收得住；这几百毫秒里系统有没有网络变化都不影响这条断言。
    #[test]
    fn monitor_registers_and_shuts_down_cleanly() {
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let monitor = NetworkChangeMonitor::spawn(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        })
        .expect("注册网络变化监听");
        std::thread::sleep(Duration::from_millis(300));
        drop(monitor);
        // 事件句柄已经关掉：这里只是确认 Drop 之后进程还好着（没有访问已释放的上下文）
        let hits_after = hits.load(Ordering::Relaxed);
        assert!(hits_after < 1000, "回调不该风暴（{} 次）", hits_after);
    }

    /// 多个监听器并存（主界面与测试进程都可能有），各自独立反注册。
    #[test]
    fn monitors_are_independent() {
        let first = NetworkChangeMonitor::spawn(|| {}).expect("第一个监听器");
        let second = NetworkChangeMonitor::spawn(|| {}).expect("第二个监听器");
        drop(first);
        std::thread::sleep(Duration::from_millis(100));
        drop(second);
    }
}
