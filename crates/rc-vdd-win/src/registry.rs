//! 进程级虚拟显示器台账（短锁纯内存状态，严禁持锁执行任何 Win32 FFI / 管道 / 睡眠）。

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{OnceLock, RwLock};

use crate::types::{VirtualDisplayRecord, MAX_VIRTUAL_DISPLAYS};

static NEXT_SERIAL: AtomicU32 = AtomicU32::new(1);

#[derive(Default)]
struct RegistryState {
    items: Vec<VirtualDisplayRecord>,
}

static REGISTRY: OnceLock<RwLock<RegistryState>> = OnceLock::new();

fn lock() -> &'static RwLock<RegistryState> {
    REGISTRY.get_or_init(|| RwLock::new(RegistryState::default()))
}

/// 分配单调递增的虚拟显示屏逻辑序号（从 1 开始，绝不回绕为 0）。
pub fn allocate_serial() -> u32 {
    loop {
        let cur = NEXT_SERIAL.fetch_add(1, Ordering::Relaxed);
        if cur > 0 {
            return cur;
        }
    }
}

/// 返回当前本进程台账中的虚拟屏总数。
pub fn count() -> usize {
    lock().read().unwrap_or_else(|e| e.into_inner()).items.len()
}

/// 检查是否已达到单会话虚拟屏数量上限（`MAX_VIRTUAL_DISPLAYS = 4`）。
pub fn is_at_capacity() -> bool {
    count() >= MAX_VIRTUAL_DISPLAYS
}

/// 返回当前本进程台账中全部虚拟屏快照（微秒级读锁，零 I/O）。
pub fn snapshot() -> Vec<VirtualDisplayRecord> {
    lock()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .items
        .clone()
}

/// 按 `display_id` 查询本进程台账记录。
pub fn get_by_display_id(display_id: u32) -> Option<VirtualDisplayRecord> {
    lock()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .items
        .iter()
        .find(|item| item.display_id == display_id)
        .cloned()
}

/// 按 GDI 设备名（大小写不敏感，如 `\\.\DISPLAY2`）查询本进程台账记录。
pub fn get_by_device_name(device_name: &str) -> Option<VirtualDisplayRecord> {
    lock()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .items
        .iter()
        .find(|item| item.device_name.eq_ignore_ascii_case(device_name))
        .cloned()
}

/// 判断给定 GDI 设备名是否属于本进程当前托管的虚拟显示器。
pub fn is_managed_device_name(device_name: &str) -> bool {
    get_by_device_name(device_name).is_some()
}

/// 判断给定 `display_id` 是否属于本进程当前托管的虚拟显示器。
pub fn is_managed_display_id(display_id: u32) -> bool {
    get_by_display_id(display_id).is_some()
}

/// 插入或覆盖一条虚拟显示器记录（按 `driver_slot` / `display_id` 去重防脏项）。
pub fn upsert(record: VirtualDisplayRecord) {
    let mut guard = lock().write().unwrap_or_else(|e| e.into_inner());
    guard.items.retain(|existing| {
        existing.driver_slot != record.driver_slot && existing.display_id != record.display_id
    });
    guard.items.push(record);
}

/// 更新已存在虚拟屏的实时几何信息（当用户在系统显示设置中拖动虚拟屏或调整缩放时保持台账同步）。
pub fn refresh_geometry_by_device(
    device_name: &str,
    origin_x: f64,
    origin_y: f64,
    physical_width: u32,
    physical_height: u32,
    scale_pct: u32,
    is_main: bool,
) {
    let mut guard = lock().write().unwrap_or_else(|e| e.into_inner());
    if let Some(rec) = guard
        .items
        .iter_mut()
        .find(|item| item.device_name.eq_ignore_ascii_case(device_name))
    {
        rec.origin_x = origin_x;
        rec.origin_y = origin_y;
        rec.physical_width = physical_width;
        rec.physical_height = physical_height;
        rec.scale_pct = scale_pct.max(100);
        rec.is_main = is_main;
        if rec.scale_pct >= 150 && physical_width >= 1280 && physical_height >= 720 {
            let scale = f64::from(rec.scale_pct) / 100.0;
            rec.logical_width = ((f64::from(physical_width) / scale).round() as u32) & !1;
            rec.logical_height = ((f64::from(physical_height) / scale).round() as u32) & !1;
            rec.hidpi_effective =
                rec.physical_width > rec.logical_width && rec.physical_height > rec.logical_height;
        } else {
            rec.logical_width = physical_width;
            rec.logical_height = physical_height;
            rec.hidpi_effective = false;
        }
    }
}

/// 按 `display_id` 移除并返回记录。
pub fn remove_by_display_id(display_id: u32) -> Option<VirtualDisplayRecord> {
    let mut guard = lock().write().unwrap_or_else(|e| e.into_inner());
    let pos = guard
        .items
        .iter()
        .position(|item| item.display_id == display_id)?;
    Some(guard.items.remove(pos))
}

/// 原子取出并清空全部托管记录。
pub fn take_all() -> Vec<VirtualDisplayRecord> {
    let mut guard = lock().write().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut guard.items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(display_id: u32, slot: u32, dev: &str) -> VirtualDisplayRecord {
        VirtualDisplayRecord {
            display_id,
            serial: slot + 1,
            driver_slot: slot,
            device_name: dev.to_string(),
            name: format!("虚拟显示屏 {}", slot + 1),
            origin_x: 1920.0,
            origin_y: 0.0,
            physical_width: 3840,
            physical_height: 2160,
            logical_width: 1920,
            logical_height: 1080,
            hidpi_effective: true,
            scale_pct: 200,
            refresh_hz: 60,
            is_main: false,
            via_daemon: false,
        }
    }

    #[test]
    fn registry_upsert_refresh_and_remove_lifecycle() {
        let _ = take_all();
        upsert(sample(2, 0, r"\\.\DISPLAY2"));
        assert_eq!(count(), 1);
        assert!(is_managed_display_id(2));
        assert!(is_managed_device_name(r"\\.\display2"));

        // 模拟用户拖动虚拟屏到左侧 (-3840, 0)
        refresh_geometry_by_device(r"\\.\DISPLAY2", -3840.0, 0.0, 3840, 2160, 200, false);
        let updated = get_by_display_id(2).expect("record exists");
        assert_eq!(updated.origin_x, -3840.0);
        assert_eq!(updated.logical_width, 1920);
        assert!(updated.hidpi_effective);

        let removed = remove_by_display_id(2);
        assert!(removed.is_some());
        assert_eq!(count(), 0);
    }
}
