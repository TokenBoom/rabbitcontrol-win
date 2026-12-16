//! Parsec Virtual Display Driver（WHQL 微软签名 IddCx 驱动）IOCTL 通信与 100ms 心跳保活。
//!
//! 并发与内存安全不变量：
//! - 锁顺序严格单向：`op_lock`（上层控制串行）→ `handle_lock`（句柄互斥），绝不嵌套任何台账锁；
//! - `DeviceIoControl` 全部使用 `FILE_FLAG_OVERLAPPED` + 独立事件 + 有界超时（超时必先 `CancelIoEx`
//!   并等待 `GetOverlappedResult(..., TRUE)` 确认内核放弃缓冲指针后才返回，杜绝栈悬空 UB）；
//! - 心跳线程在 `active_slots == 0` 时进入 `Condvar::wait` 零开销休眠，绝不产生空转风暴；
//!   仅当 `active_slots > 0` 时按 `100ms` 节拍发送 `VDD_IOCTL_UPDATE`。

#![allow(unsafe_code)] // SetupDi / CreateFileW / DeviceIoControl / CloseHandle FFI 边界

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::core::{GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_IO_PENDING, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};

use crate::types::VddDriverState;

/// Parsec Virtual Display Adapter 官方设备接口 GUID `{00b41627-04c4-429e-a26e-0265cf50c8fa}`。
pub const PARSEC_VDD_INTERFACE_GUID: GUID = GUID::from_u128(0x00b41627_04c4_429e_a26e_0265cf50c8fa);

/// `VDD_IOCTL_ADD`：动态创建一块虚拟显示器（32B 全零输入 → 4B `i32` 槽位索引 `0..=15`）。
pub const VDD_IOCTL_ADD: u32 = 0x0022_E004;
/// `VDD_IOCTL_REMOVE`：拔除指定槽位索引的虚拟显示器（32B 输入，前 2B 为大端 `u16` 槽位号）。
pub const VDD_IOCTL_REMOVE: u32 = 0x0022_A008;
/// `VDD_IOCTL_UPDATE`：向驱动发送心跳保活（32B 全零输入；停止发送约 1s 后驱动自动拔除全部虚拟屏）。
pub const VDD_IOCTL_UPDATE: u32 = 0x0022_A00C;
/// `VDD_IOCTL_VERSION`：查询驱动版本（32B 全零输入 → 4B `u32` 版本号）。
pub const VDD_IOCTL_VERSION: u32 = 0x0022_E010;

/// Parsec VDD 心跳发送周期（100ms，远低于驱动 ~1000ms 断连自动销毁阈值）。
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(100);
/// 单次控制 `DeviceIoControl` 有界超时（毫秒）。
const IOCTL_TIMEOUT_MS: u32 = 3_000;
/// 心跳 `DeviceIoControl` 短超时（毫秒）。
const HEARTBEAT_IOCTL_TIMEOUT_MS: u32 = 800;

/// 构造 `VDD_IOCTL_REMOVE` 的 32 字节标准载荷（前 2 字节为大端 `u16` 槽位号，其余清零）。
#[must_use]
pub fn encode_remove_payload(slot: u32) -> [u8; 32] {
    let mut buf = [0u8; 32];
    let idx = u16::try_from(slot).unwrap_or(u16::MAX);
    let be = idx.to_be_bytes();
    buf[0] = be[0];
    buf[1] = be[1];
    buf
}

/// 解析 `VDD_IOCTL_VERSION` 返回的 32 位驱动版本号为 `"major.minor"` 字符串。
#[must_use]
pub fn format_vdd_version(raw: u32) -> String {
    let minor = raw & 0xFFFF;
    let major = (raw >> 16) & 0xFFFF;
    format!("{major}.{minor}")
}

/// 驱动探测结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsecProbeResult {
    /// 驱动可用状态。
    pub state: VddDriverState,
    /// 可选版本字符串（例如 `"0.45"`）。
    pub version: Option<String>,
    /// 诊断详情。
    pub detail: Option<String>,
}

struct OwnedHandle(HANDLE);

// SAFETY: Windows 内核 `HANDLE`（设备文件句柄）在 `handle_lock` 互斥锁保护下跨线程安全访问并唯一关闭。
unsafe impl Send for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` 是本结构独占的有效设备句柄，Drop 时精确关闭一次。
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = INVALID_HANDLE_VALUE;
        }
    }
}

struct DevInfoGuard(HDEVINFO);

impl Drop for DevInfoGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: 配对释放 `SetupDiGetClassDevsW` 返回的设备信息集。
            unsafe {
                let _ = SetupDiDestroyDeviceInfoList(self.0);
            }
        }
    }
}

/// 通过 SetupAPI 枚举已就绪的 Parsec VDD 设备接口路径（UTF-16，含结尾 NUL）。
fn find_parsec_device_path() -> Option<Vec<u16>> {
    // SAFETY: 标准只读 SetupAPI 设备接口枚举，返回句柄由 `DevInfoGuard` 必然释放。
    let dev_info = unsafe {
        SetupDiGetClassDevsW(
            Some(&PARSEC_VDD_INTERFACE_GUID),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    }
    .ok()?;
    let _guard = DevInfoGuard(dev_info);

    let mut iface = SP_DEVICE_INTERFACE_DATA {
        cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
        ..Default::default()
    };
    // SAFETY: `iface.cbSize` 已按结构体尺寸初始化。
    if unsafe {
        SetupDiEnumDeviceInterfaces(dev_info, None, &PARSEC_VDD_INTERFACE_GUID, 0, &mut iface)
    }
    .is_err()
    {
        return None;
    }

    let mut required_size = 0u32;
    // 第一次调用获取所需字节长度（预期返回 ERROR_INSUFFICIENT_BUFFER）。
    let _ = unsafe {
        SetupDiGetDeviceInterfaceDetailW(dev_info, &iface, None, 0, Some(&mut required_size), None)
    };
    let min_size = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
    if required_size < min_size || required_size > 16 * 1024 {
        return None;
    }

    // 使用 Vec<u32> 保证至少 4 字节对齐，满足 SP_DEVICE_INTERFACE_DETAIL_DATA_W 与 u16 切片对齐要求。
    let mut buf = vec![0u32; (required_size as usize).div_ceil(std::mem::size_of::<u32>())];
    let byte_base = buf.as_mut_ptr().cast::<u8>();
    let detail_ptr = buf.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
    // SAFETY: `buf` 4 字节对齐且字节长度 `>= required_size >= size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>()`。
    unsafe {
        (*detail_ptr).cbSize = min_size;
        if SetupDiGetDeviceInterfaceDetailW(
            dev_info,
            &iface,
            Some(detail_ptr),
            required_size,
            None,
            None,
        )
        .is_err()
        {
            return None;
        }
        let path_offset = std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
        let wchar_count = (required_size as usize - path_offset) / std::mem::size_of::<u16>();
        let path_ptr = byte_base.add(path_offset).cast::<u16>();
        let slice = std::slice::from_raw_parts(path_ptr, wchar_count);
        let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        if len == 0 {
            return None;
        }
        let mut out = slice[..len].to_vec();
        out.push(0);
        Some(out)
    }
}

/// 打开 Parsec VDD 设备控制句柄（带 `FILE_FLAG_OVERLAPPED` 支持有界超时取消）。
fn open_parsec_device() -> Result<OwnedHandle, (VddDriverState, String)> {
    let Some(path) = find_parsec_device_path() else {
        return Err((
            VddDriverState::NotInstalled,
            "未检测到虚拟显示器驱动（Parsec VDD），请在被控端 Windows 的「设置 → 常规 → 虚拟显示器驱动」中确认安装后重试"
                .to_string(),
        ));
    };

    // SAFETY: `path` 是以 NUL 结尾的合法 UTF-16 设备接口路径。
    let res = unsafe {
        CreateFileW(
            PCWSTR(path.as_ptr()),
            (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
            None,
        )
    };
    match res {
        Ok(h) if !h.is_invalid() => Ok(OwnedHandle(h)),
        Ok(_) => Err((
            VddDriverState::Unavailable,
            "打开 Parsec VDD 句柄返回无效值".to_string(),
        )),
        Err(err) => {
            let last = unsafe { GetLastError() };
            if last == ERROR_ACCESS_DENIED {
                Err((
                    VddDriverState::PermissionDenied,
                    "当前权限不足，无法打开虚拟显示器驱动（请安装后台服务或以管理员权限运行）"
                        .to_string(),
                ))
            } else {
                Err((
                    VddDriverState::Unavailable,
                    format!("打开虚拟显示器驱动接口失败：{err}"),
                ))
            }
        }
    }
}

/// 在已打开的 `OVERLAPPED` 设备句柄上执行单次有界超时 `DeviceIoControl`。
fn send_ioctl_overlapped(
    handle: HANDLE,
    code: u32,
    in_buf: &[u8; 32],
    out_buf: Option<&mut [u8]>,
    timeout_ms: u32,
) -> Result<u32, String> {
    // SAFETY: 创建本次 I/O 独占的手动重置事件，交由 `OwnedHandle` 必然关闭。
    let event_raw = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
        .map_err(|e| format!("创建 IOCTL 事件失败：{e}"))?;
    let _event_guard = OwnedHandle(event_raw);

    let mut overlapped = OVERLAPPED {
        hEvent: event_raw,
        ..Default::default()
    };
    let mut bytes_returned = 0u32;
    let (out_ptr, out_len) = match out_buf {
        Some(slice) => (slice.as_mut_ptr().cast::<c_void>(), slice.len() as u32),
        None => (std::ptr::null_mut(), 0),
    };

    // SAFETY: `in_buf`、`out_ptr`、`overlapped` 均在下方等待完成或 `CancelIoEx + GetOverlappedResult(..., true)`
    // 确认内核释放后再离开本函数栈帧，绝不存在异步写悬空栈内存的 UB。
    let immediate = unsafe {
        DeviceIoControl(
            handle,
            code,
            Some(in_buf.as_ptr().cast::<c_void>()),
            in_buf.len() as u32,
            if out_ptr.is_null() {
                None
            } else {
                Some(out_ptr)
            },
            out_len,
            Some(&mut bytes_returned),
            Some(&mut overlapped),
        )
    };

    if immediate.is_ok() {
        return Ok(bytes_returned);
    }

    let last = unsafe { GetLastError() };
    if last != ERROR_IO_PENDING {
        return Err(format!("DeviceIoControl(0x{code:08x}) 失败：{last:?}"));
    }

    // SAFETY: `event_raw` 为有效事件句柄。
    let wait = unsafe { WaitForSingleObject(event_raw, timeout_ms) };
    if wait == WAIT_OBJECT_0 {
        // SAFETY: 异步 I/O 已触发完成信号，读取传输字节数。
        unsafe { GetOverlappedResult(handle, &overlapped, &mut bytes_returned, false) }
            .map_err(|e| format!("DeviceIoControl(0x{code:08x}) 完成结果失败：{e}"))?;
        Ok(bytes_returned)
    } else {
        // 超时：必须取消并同步等内核确认不再触碰本栈上的 `overlapped` / `in_buf` / `out_buf`！
        unsafe {
            let _ = CancelIoEx(handle, Some(&overlapped));
            let _ = GetOverlappedResult(handle, &overlapped, &mut bytes_returned, true);
        }
        Err(format!(
            "DeviceIoControl(0x{code:08x}) 超时（{timeout_ms}ms）"
        ))
    }
}

/// 探测本机 Parsec VDD 驱动状态与版本号（只读，不创建/修改任何虚拟显示器）。
pub fn probe_parsec_driver() -> ParsecProbeResult {
    let handle = match open_parsec_device() {
        Ok(h) => h,
        Err((state, msg)) => {
            return ParsecProbeResult {
                state,
                version: None,
                detail: Some(msg),
            };
        }
    };
    let in_buf = [0u8; 32];
    let mut out_raw = [0u8; 4];
    let version = match send_ioctl_overlapped(
        handle.0,
        VDD_IOCTL_VERSION,
        &in_buf,
        Some(&mut out_raw),
        1_000,
    ) {
        Ok(n) if n >= 4 => Some(format_vdd_version(u32::from_le_bytes(out_raw))),
        Ok(_) => None,
        Err(err) => {
            tracing::debug!("[rc-vdd-win] 查询 Parsec VDD 版本号失败（不影响可用性）：{err}");
            None
        }
    };
    ParsecProbeResult {
        state: VddDriverState::Ready,
        version,
        detail: None,
    }
}

#[derive(Default)]
struct HeartbeatControl {
    shutdown: bool,
}

/// Parsec VDD 底层连接与 100ms 自休眠心跳器（线程安全、优雅释放、零空转）。
///
/// 并发不变量：
/// - `active_slots` 的增减与 `handle` 的开关全部在 `handle` 锁内原子完成，杜绝并发关错新句柄；
/// - `hb_ctrl` 仅用于 `Condvar` 唤醒/停机通知，永不嵌套持有 `handle` 锁，从结构上杜绝 AB-BA 死锁。
pub struct ParsecDriverClient {
    handle: Arc<Mutex<Option<OwnedHandle>>>,
    active_slots: Arc<AtomicUsize>,
    hb_ctrl: Arc<(Mutex<HeartbeatControl>, Condvar)>,
    hb_healthy: Arc<AtomicBool>,
    hb_thread: Option<JoinHandle<()>>,
}

impl ParsecDriverClient {
    /// 构造客户端并懒启动可休眠心跳线程（初始 `active_slots == 0`，线程立即休眠零开销）。
    pub fn new() -> Self {
        let handle = Arc::new(Mutex::new(None));
        let active_slots = Arc::new(AtomicUsize::new(0));
        let hb_ctrl = Arc::new((Mutex::new(HeartbeatControl::default()), Condvar::new()));
        let hb_healthy = Arc::new(AtomicBool::new(true));

        let handle_bg = Arc::clone(&handle);
        let slots_bg = Arc::clone(&active_slots);
        let ctrl_bg = Arc::clone(&hb_ctrl);
        let healthy_bg = Arc::clone(&hb_healthy);
        let hb_thread = thread::Builder::new()
            .name("rc-vdd-heartbeat".to_string())
            .spawn(move || heartbeat_loop(handle_bg, slots_bg, ctrl_bg, healthy_bg))
            .ok();

        Self {
            handle,
            active_slots,
            hb_ctrl,
            hb_healthy,
            hb_thread,
        }
    }

    /// 检查心跳线程近期是否健康。
    #[must_use]
    pub fn is_heartbeat_healthy(&self) -> bool {
        self.hb_healthy.load(Ordering::Acquire)
    }

    /// 打开（或复用）驱动句柄并执行 `VDD_IOCTL_ADD`，返回驱动分配的槽位索引 `0..=15`。
    pub fn add_display(&self) -> Result<u32, String> {
        let slot = {
            let mut h_guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
            if h_guard.is_none() {
                let opened = open_parsec_device().map_err(|(_, msg)| msg)?;
                *h_guard = Some(opened);
            }
            let raw_h = h_guard
                .as_ref()
                .map(|h| h.0)
                .ok_or_else(|| "Parsec VDD 句柄未就绪".to_string())?;
            let in_buf = [0u8; 32];
            let mut out_raw = [0u8; 4];
            let add_res = (|| -> Result<u32, String> {
                let bytes = send_ioctl_overlapped(
                    raw_h,
                    VDD_IOCTL_ADD,
                    &in_buf,
                    Some(&mut out_raw),
                    IOCTL_TIMEOUT_MS,
                )?;
                if bytes < 4 {
                    return Err(format!("VDD_IOCTL_ADD 返回字节数不足（{bytes}）"));
                }
                let slot = i32::from_le_bytes(out_raw);
                if slot < 0 {
                    return Err(format!(
                        "Parsec VDD 拒绝新增虚拟显示器（返回码 {slot}，可能已达驱动槽位上限或被 Parsec 占用）"
                    ));
                }
                // 创建后立即补发一次心跳，确保驱动计数立刻刷新
                let _ = send_ioctl_overlapped(
                    raw_h,
                    VDD_IOCTL_UPDATE,
                    &in_buf,
                    None,
                    HEARTBEAT_IOCTL_TIMEOUT_MS,
                );
                Ok(slot as u32)
            })();
            match add_res {
                Ok(slot) => {
                    self.active_slots.fetch_add(1, Ordering::AcqRel);
                    slot
                }
                Err(err) => {
                    // 失败且无任何活跃槽位时立即释放刚打开的驱动句柄，杜绝空闲句柄泄漏。
                    if self.active_slots.load(Ordering::Acquire) == 0 {
                        *h_guard = None;
                    }
                    return Err(err);
                }
            }
        };

        self.hb_healthy.store(true, Ordering::Release);
        let (lock, cv) = &*self.hb_ctrl;
        let _ctrl = lock.lock().unwrap_or_else(|e| e.into_inner());
        cv.notify_one();
        Ok(slot)
    }

    /// 拔除指定槽位索引的虚拟显示器；若所有活跃槽位归零则在同锁内安全关闭空闲句柄并休眠心跳线程。
    pub fn remove_display(&self, slot: u32) -> Result<(), String> {
        let payload = encode_remove_payload(slot);
        let remove_res = {
            let mut h_guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
            let res = if let Some(ref h) = *h_guard {
                send_ioctl_overlapped(h.0, VDD_IOCTL_REMOVE, &payload, None, IOCTL_TIMEOUT_MS)
                    .map(|_| ())
            } else {
                Ok(())
            };
            let next = self.active_slots.load(Ordering::Acquire).saturating_sub(1);
            self.active_slots.store(next, Ordering::Release);
            if next == 0 {
                *h_guard = None;
            }
            res
        };

        let (lock, cv) = &*self.hb_ctrl;
        let _ctrl = lock.lock().unwrap_or_else(|e| e.into_inner());
        cv.notify_one();
        remove_res
    }

    /// 批量拔除指定槽位集合并清空空闲句柄。
    pub fn remove_displays_and_reset(&self, slots: &[u32]) {
        {
            let mut h_guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref h) = *h_guard {
                for &slot in slots {
                    let payload = encode_remove_payload(slot);
                    if let Err(err) = send_ioctl_overlapped(
                        h.0,
                        VDD_IOCTL_REMOVE,
                        &payload,
                        None,
                        IOCTL_TIMEOUT_MS,
                    ) {
                        tracing::warn!("[rc-vdd-win] 拔除虚拟屏槽位 {slot} 失败：{err}");
                    }
                }
            }
            self.active_slots.store(0, Ordering::Release);
            *h_guard = None;
        }
        let (lock, cv) = &*self.hb_ctrl;
        let _ctrl = lock.lock().unwrap_or_else(|e| e.into_inner());
        cv.notify_one();
    }
}

impl Default for ParsecDriverClient {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ParsecDriverClient {
    fn drop(&mut self) {
        self.active_slots.store(0, Ordering::Release);
        {
            let (lock, cv) = &*self.hb_ctrl;
            let mut ctrl = lock.lock().unwrap_or_else(|e| e.into_inner());
            ctrl.shutdown = true;
            cv.notify_all();
        }
        if let Some(t) = self.hb_thread.take() {
            let _ = t.join();
        }
        let mut h_guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        *h_guard = None;
    }
}

fn heartbeat_loop(
    handle: Arc<Mutex<Option<OwnedHandle>>>,
    active_slots: Arc<AtomicUsize>,
    hb_ctrl: Arc<(Mutex<HeartbeatControl>, Condvar)>,
    hb_healthy: Arc<AtomicBool>,
) {
    let (lock, cv) = &*hb_ctrl;
    let in_buf = [0u8; 32];
    let mut consecutive_failures: u32 = 0;

    loop {
        {
            let mut ctrl = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !ctrl.shutdown && active_slots.load(Ordering::Acquire) == 0 {
                ctrl = cv.wait(ctrl).unwrap_or_else(|e| e.into_inner());
            }
            if ctrl.shutdown {
                return;
            }
            let (g, _) = cv
                .wait_timeout(ctrl, HEARTBEAT_INTERVAL)
                .unwrap_or_else(|e| e.into_inner());
            if g.shutdown {
                return;
            }
            if active_slots.load(Ordering::Acquire) == 0 {
                continue;
            }
        }

        // 在释放 `hb_ctrl` 后才获取 `handle`（绝不反向嵌套，锁序严格单向）
        let ping_res = {
            let h_guard = handle.lock().unwrap_or_else(|e| e.into_inner());
            if active_slots.load(Ordering::Acquire) == 0 {
                Ok(())
            } else {
                match h_guard.as_ref() {
                    Some(h) => send_ioctl_overlapped(
                        h.0,
                        VDD_IOCTL_UPDATE,
                        &in_buf,
                        None,
                        HEARTBEAT_IOCTL_TIMEOUT_MS,
                    )
                    .map(|_| ()),
                    None => Ok(()),
                }
            }
        };

        match ping_res {
            Ok(()) => {
                if consecutive_failures > 0 {
                    consecutive_failures = 0;
                    hb_healthy.store(true, Ordering::Release);
                }
            }
            Err(err) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                if consecutive_failures == 1 || consecutive_failures.is_multiple_of(20) {
                    tracing::warn!(
                        failures = consecutive_failures,
                        "[rc-vdd-win] Parsec VDD 心跳发送失败：{err}"
                    );
                }
                if consecutive_failures >= 10 {
                    hb_healthy.store(false, Ordering::Release);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_remove_payload_puts_big_endian_slot_at_head() {
        let p0 = encode_remove_payload(0);
        assert_eq!(p0, [0u8; 32]);

        let p3 = encode_remove_payload(3);
        assert_eq!(p3[0], 0);
        assert_eq!(p3[1], 3);
        assert!(p3[2..].iter().all(|&b| b == 0));

        let p258 = encode_remove_payload(0x0102);
        assert_eq!(p258[0], 0x01);
        assert_eq!(p258[1], 0x02);
    }

    #[test]
    fn format_vdd_version_decodes_major_minor() {
        assert_eq!(format_vdd_version(45), "0.45");
        assert_eq!(format_vdd_version((1u32 << 16) | 2), "1.2");
    }
}
