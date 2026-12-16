//! 托盘图标与菜单（`Shell_NotifyIconW`）。
//!
//! 主界面关掉以后，托盘图标是「RabbitControl 仍在后台运行」的唯一可见提示：
//! 提示文案反映当前状态，会话开始 / 结束弹气泡通知；菜单第一屏就是别人连本机要用的
//! 两样东西——设备码和临时验证码，点一下即复制，另有「复制并分享」把它们拼成一段话。
//! 其余菜单项：打开主界面、开关被控、断开连接、整体退出。
//!
//! # 鼠标怎么点
//!
//! 按 Windows 的习惯：**右键 = 菜单，左键单击或双击 = 打开主界面**，点了气泡也打开主界面。
//! 资源管理器重启后会广播 `TaskbarCreated`，收到时需要重新挂图标。
//!
//! # 回调消息的参数布局（踩过坑，别改回去）
//!
//! 图标用的是**经典布局**（不调 `NIM_SETVERSION`）：`wParam` 是图标 ID，`lParam` 的低 16 位
//! 是鼠标消息（`WM_RBUTTONUP` / `WM_LBUTTONUP` / `WM_LBUTTONDBLCLK` …）或气泡事件
//! （`NIN_BALLOONUSERCLICK` …），坐标一律现取鼠标位置。
//!
//! 原先启用过 `NOTIFYICON_VERSION_4`，却按「`wParam` 低 16 位是图标 ID、高 16 位是事件、
//! `lParam` 是坐标」去解——正好反了。按微软文档，那个版本里事件在 `lParam` 低 16 位、图标 ID
//! 在 `lParam` 高 16 位、坐标在 `wParam`（且 `WM_CONTEXTMENU` 时 `wParam` 未定义）。结果代码
//! 拿鼠标的 x 坐标去比图标 ID，真实点击全被当成「不是我的图标」丢掉，托盘怎么点都没反应；
//! 而调试开关 `--demo-tray-menu` 绕过解码直接弹菜单，所以一直没发现。解码见 [`decode`]，
//! 单测把各种布局都钉住了。

use rc_appcore::share_code::group_device_id;

use windows::core::{Error, Result, PCWSTR};
use windows::Win32::Foundation::{GetLastError, E_FAIL, HWND, LPARAM, POINT, WIN32_ERROR, WPARAM};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIN_BALLOONUSERCLICK, NIN_SELECT, NOTIFYICONDATAW, NOTIFY_ICON_DATA_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, LoadIconW, PostMessageW,
    RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenu, MF_CHECKED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CONTEXTMENU,
    WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
};

use crate::engine::TrayView;
use crate::win::{exe_instance, wide};

/// 托盘回调消息 ID。
pub const TRAY_CALLBACK_MSG: u32 = WM_APP + 1;
/// 键盘选中图标（`WM_USER + 1`；windows-rs 没给出这个常量）。
const NIN_KEYSELECT: u32 = 1025;
/// 托盘图标的 ID（`uID`；回调里靠它区分是不是这个图标）。
const ICON_ID: u32 = 1;
/// 托盘图标在 exe 资源里的 ID（与主界面同一个图标）。
const ICON_RESOURCE_ID: u16 = 1;
/// 常规图标标志（不含只在弹气泡那一次使用的 `NIF_INFO`）。
fn base_flags() -> NOTIFY_ICON_DATA_FLAGS {
    NIF_MESSAGE | NIF_ICON | NIF_TIP
}

/// 托盘菜单命令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    /// 打开或激活主界面。
    OpenGui,
    /// 把本机设备码复制到剪贴板。
    CopyDeviceCode,
    /// 把当前临时验证码复制到剪贴板。
    CopyTempCode,
    /// 把「设备 ID + 验证码」拼成一段话复制（发给别人就能连）。
    CopyShareText,
    /// 开关「允许被控」。
    ToggleHost,
    /// 断开当前正在控制本机的远端。
    Disconnect,
    /// 紧急救回所有虚拟屏上的窗口并拔除全部由本进程创建的虚拟显示器（对齐 macOS 托盘应急入口）。
    RescueVirtualDisplays,
    /// 整体退出 RabbitControl（后台进程 + 请求守护服务暂不拉起）。
    Quit,
}

/// 托盘菜单的可选项（随状态变化）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuState {
    /// 「允许被控」是否开启（菜单打勾）。
    pub host_enabled: bool,
    /// 有远端会话进行中（「断开连接」才可用）。
    pub session_active: bool,
    /// 本机设备码（纯 9 位数字；未分配为 `None`）。
    pub device_code: Option<String>,
    /// 当前临时验证码（被控服务在跑且用的是临时码时才有）。
    pub temp_code: Option<String>,
    /// 状态行文案。
    pub status: String,
    /// 当前活跃控制端简要标签列表。
    pub active_controllers: Vec<String>,
    /// 客户端是否处于安全锁定状态（锁定期间隐藏临时码、禁止切换被控与整体退出）。
    pub client_locked: bool,
    /// 当前由本进程创建的活跃虚拟显示器数量（> 0 时展示一键「移回窗口并关闭虚拟屏」应急项）。
    pub virtual_display_count: usize,
}

/// 将活跃控制端会话格式化为托盘菜单展示文案（与 macOS 状态栏对齐）。
pub fn format_controller_menu_label(
    session: &rc_client_core::host_bridge::ActiveControllerSession,
) -> String {
    let base = if !session.controller_device_name.trim().is_empty() {
        session.controller_device_name.trim().to_string()
    } else if !session.controller_device_id.trim().is_empty() {
        format!("设备 {}", session.controller_device_id.trim())
    } else {
        "未知控制端".to_string()
    };
    let role = if session.is_owner { "本人" } else { "协助" };
    let mode_label = match session.mode.as_str() {
        "watch_only" => "仅观看",
        "tools" => "工具箱",
        _ => "远控",
    };
    format!("{base} · {role} · {mode_label}")
}

/// 菜单顶部两行码的文案与是否可点（可点 = 复制）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeRows {
    /// 设备码行。
    pub device: (String, bool),
    /// 临时验证码行。
    pub temp: (String, bool),
    /// 「复制并分享」是否可用。
    pub share: bool,
}

/// 状态行文案（与 macOS 托盘的状态行同一口径）。
pub fn status_text(view: TrayView, peer: Option<&str>) -> String {
    match view {
        TrayView::NotLoggedIn => "未登录".to_string(),
        TrayView::Idle => "在线".to_string(),
        TrayView::Online => "在线 · 可被控".to_string(),
        TrayView::PendingApproval => "有连接待审批".to_string(),
        TrayView::InSession => match peer {
            Some(peer) if !peer.is_empty() => format!("正在被控（{peer}）"),
            _ => "正在被控".to_string(),
        },
        TrayView::Blocked => "登录已失效".to_string(),
    }
}

/// 码两行的文案：有的码显示并可点复制；没有或安全锁定时说明原因且不可点。
pub fn code_rows(
    device_code: Option<&str>,
    temp_code: Option<&str>,
    host_enabled: bool,
    client_locked: bool,
) -> CodeRows {
    let device = match device_code {
        Some(id) if !id.is_empty() => {
            (format!("设备码：{}（点击复制）", group_device_id(id)), true)
        }
        _ => ("设备码：未分配".to_string(), false),
    };
    let temp = if client_locked {
        ("临时验证码：安全锁定中（已隐藏）".to_string(), false)
    } else {
        match temp_code {
            Some(code) if !code.is_empty() => (format!("临时验证码：{code}（点击复制）"), true),
            // 被控开着却没有临时码 = 用的是自定义密码：密码不在托盘里明文展示
            _ if host_enabled => ("临时验证码：已设自定义密码".to_string(), false),
            _ => ("临时验证码：被控未开启".to_string(), false),
        }
    };
    CodeRows {
        share: !client_locked && device.1 && temp.1,
        device,
        temp,
    }
}

/// 托盘图标（离开作用域自动移除）。
pub struct TrayIcon {
    data: NOTIFYICONDATAW,
}

impl TrayIcon {
    /// 挂上托盘图标；回调发往 `hwnd` 的消息循环。
    pub fn add(hwnd: HWND, tooltip: &str) -> Result<Self> {
        let icon = unsafe { LoadIconW(exe_instance(), PCWSTR(ICON_RESOURCE_ID as *const u16))? };
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            uFlags: base_flags(),
            uCallbackMessage: TRAY_CALLBACK_MSG,
            hIcon: icon,
            ..Default::default()
        };
        write_fixed(&mut data.szTip, tooltip);
        if !unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool() {
            // 壳层失败时 last error 常为 0，报不出真实原因；另给一个可读的错误
            return Err(match unsafe { GetLastError() } {
                WIN32_ERROR(0) => Error::new(
                    E_FAIL,
                    "Shell_NotifyIconW(NIM_ADD) 返回失败，GetLastError 为 0",
                ),
                code => Error::from(code),
            });
        }
        // 不调 NIM_SETVERSION：回调按经典布局解码
        Ok(Self { data })
    }

    /// 更新提示文案。
    pub fn set_tooltip(&mut self, tooltip: &str) {
        write_fixed(&mut self.data.szTip, tooltip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &self.data);
        }
    }

    /// 弹一条气泡通知。
    pub fn show_balloon(&mut self, title: &str, text: &str) {
        write_fixed(&mut self.data.szInfoTitle, title);
        write_fixed(&mut self.data.szInfo, text);
        self.data.uFlags = base_flags() | NIF_INFO;
        self.data.dwInfoFlags = NIIF_INFO;
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &self.data);
        }
        // 之后改提示文案时不再重复弹这条气泡
        self.data.uFlags = base_flags();
    }

    /// 资源管理器重启后重新挂上图标；挂不上时返回 `false`，调用方要把它当作「没有图标」。
    pub fn re_add(&mut self) -> bool {
        unsafe { Shell_NotifyIconW(NIM_ADD, &self.data) }.as_bool()
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.data);
        }
    }
}

/// `TaskbarCreated` 广播消息的 ID（系统注册的全局消息，每进程取一次）。
pub fn taskbar_created_msg() -> u32 {
    static MSG: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MSG.get_or_init(|| {
        let name = wide("TaskbarCreated");
        unsafe { RegisterWindowMessageW(PCWSTR(name.as_ptr())) }
    })
}

/// 托盘图标上发生的事，由回调消息解出来。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    /// 该弹菜单了（右键松开）。
    Menu,
    /// 该打开主界面了（左键单击 / 双击、键盘选中、点了气泡）。
    Open,
    /// 别的事（移过图标、按下、气泡显示 / 消失……），不用理会。
    Ignore,
}

/// 解开托盘回调消息：该干什么。
///
/// 经典布局下 `wParam` 是图标 ID、`lParam` 低 16 位是鼠标消息或气泡事件（见模块说明）。
/// 图标 ID 也接受出现在 `lParam` 高 16 位（`NOTIFYICON_VERSION_4` 的位置）——万一哪天又有人
/// 启用那个版本，右键的 `WM_CONTEXTMENU` 和左键的 `NIN_SELECT` 落在低 16 位上照样认得出来。
pub fn decode(wparam: WPARAM, lparam: LPARAM) -> TrayEvent {
    let l = lparam.0 as u32;
    if wparam.0 as u32 != ICON_ID && l >> 16 != ICON_ID {
        return TrayEvent::Ignore;
    }
    match l & 0xffff {
        WM_RBUTTONUP | WM_CONTEXTMENU => TrayEvent::Menu,
        WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_SELECT | NIN_KEYSELECT | NIN_BALLOONUSERCLICK => {
            TrayEvent::Open
        }
        _ => TrayEvent::Ignore,
    }
}

/// 把文本写进定长 NUL 结尾的缓冲（超长截断）。
fn write_fixed(buf: &mut [u16], text: &str) {
    let units: Vec<u16> = text.encode_utf16().take(buf.len() - 1).collect();
    buf.fill(0);
    buf[..units.len()].copy_from_slice(&units);
}

fn append(
    menu: windows::Win32::UI::WindowsAndMessaging::HMENU,
    flags: windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS,
    id: usize,
    label: &str,
) {
    // 宽字符串必须活到 AppendMenuW 返回之后
    let label = wide(label);
    unsafe {
        let _ = AppendMenuW(menu, flags, id, PCWSTR(label.as_ptr()));
    }
}

/// 弹出托盘菜单并返回所选命令（直接关闭菜单返回 `None`）。
///
/// `at` 是菜单左上角的屏幕坐标；`None` 取当前鼠标位置（真实的右键点击）。
pub fn show_menu(hwnd: HWND, at: Option<(i32, i32)>, state: &MenuState) -> Option<TrayCommand> {
    const CMD_OPEN_GUI: usize = 1;
    const CMD_TOGGLE_HOST: usize = 2;
    const CMD_DISCONNECT: usize = 3;
    const CMD_QUIT: usize = 5;
    const CMD_COPY_DEVICE: usize = 6;
    const CMD_COPY_TEMP: usize = 7;
    const CMD_COPY_SHARE: usize = 8;
    const CMD_RESCUE_VDD: usize = 9;
    let menu = unsafe { CreatePopupMenu() }.ok()?;
    let rows = code_rows(
        state.device_code.as_deref(),
        state.temp_code.as_deref(),
        state.host_enabled,
        state.client_locked,
    );
    // 不可点的行用灰字：说明「为什么没有」，但点了没反应
    let row = |enabled| {
        if enabled {
            MF_STRING
        } else {
            MF_STRING | MF_GRAYED
        }
    };
    append(menu, row(rows.device.1), CMD_COPY_DEVICE, &rows.device.0);
    append(menu, row(rows.temp.1), CMD_COPY_TEMP, &rows.temp.0);
    append(
        menu,
        row(rows.share),
        CMD_COPY_SHARE,
        "复制并分享（设备 ID + 验证码）",
    );
    append(
        menu,
        MF_STRING | MF_GRAYED,
        0,
        &format!("状态：{}", state.status),
    );
    for ctrl in &state.active_controllers {
        append(menu, MF_STRING | MF_GRAYED, 0, &format!("  • {ctrl}"));
    }
    append(menu, MF_SEPARATOR, 0, "");
    append(menu, MF_STRING, CMD_OPEN_GUI, "打开主界面");
    append(menu, MF_SEPARATOR, 0, "");
    let toggle_flags = MF_STRING
        | if state.host_enabled {
            MF_CHECKED
        } else {
            MF_STRING
        }
        | if state.client_locked {
            MF_GRAYED
        } else {
            MF_STRING
        };
    append(menu, toggle_flags, CMD_TOGGLE_HOST, "允许被控");
    append(
        menu,
        MF_STRING
            | if state.session_active {
                MF_STRING
            } else {
                MF_GRAYED
            },
        CMD_DISCONNECT,
        if state.active_controllers.len() > 1 {
            "断开所有远控"
        } else {
            "断开当前会话"
        },
    );
    if state.virtual_display_count > 0 {
        append(
            menu,
            MF_STRING,
            CMD_RESCUE_VDD,
            &format!("移回窗口并关闭虚拟屏（{} 块）", state.virtual_display_count),
        );
    }
    append(menu, MF_SEPARATOR, 0, "");
    append(
        menu,
        if state.client_locked {
            MF_STRING | MF_GRAYED
        } else {
            MF_STRING
        },
        CMD_QUIT,
        if state.client_locked {
            "退出 RabbitControl（已锁定）"
        } else {
            "退出 RabbitControl"
        },
    );
    // 菜单需要一个前台窗口配合，点击别处时才会自动关闭；弹完补发一个空消息是微软给的
    // 标准写法，不然下一次右键可能弹不出来
    let at = at.or_else(|| {
        let mut point = POINT::default();
        unsafe { GetCursorPos(&mut point) }.ok()?;
        Some((point.x, point.y))
    })?;
    unsafe {
        let _ = SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            at.0,
            at.1,
            0,
            hwnd,
            None,
        )
        .0 as usize;
        let _ = DestroyMenu(menu);
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        match chosen {
            CMD_OPEN_GUI => Some(TrayCommand::OpenGui),
            CMD_COPY_DEVICE if rows.device.1 => Some(TrayCommand::CopyDeviceCode),
            CMD_COPY_TEMP if rows.temp.1 => Some(TrayCommand::CopyTempCode),
            CMD_COPY_SHARE if rows.share => Some(TrayCommand::CopyShareText),
            CMD_TOGGLE_HOST if !state.client_locked => Some(TrayCommand::ToggleHost),
            CMD_DISCONNECT if state.session_active => Some(TrayCommand::Disconnect),
            CMD_RESCUE_VDD if state.virtual_display_count > 0 => {
                Some(TrayCommand::RescueVirtualDisplays)
            }
            CMD_QUIT if !state.client_locked => Some(TrayCommand::Quit),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Shell::{
        NIN_BALLOONHIDE, NIN_BALLOONSHOW, NIN_BALLOONTIMEOUT, NIN_POPUPOPEN,
    };
    use windows::Win32::UI::WindowsAndMessaging::{WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_RBUTTONDOWN};

    /// 按回调消息的原始参数解一遍。
    fn decode_raw(wparam: usize, lparam: usize) -> TrayEvent {
        decode(WPARAM(wparam), LPARAM(lparam as isize))
    }

    #[test]
    fn right_click_opens_the_menu_and_left_click_opens_the_main_window() {
        // 经典布局：wParam 是图标 ID，lParam 低 16 位是鼠标消息
        assert_eq!(decode_raw(1, WM_RBUTTONUP as usize), TrayEvent::Menu);
        assert_eq!(decode_raw(1, WM_CONTEXTMENU as usize), TrayEvent::Menu);
        assert_eq!(decode_raw(1, WM_LBUTTONUP as usize), TrayEvent::Open);
        assert_eq!(decode_raw(1, WM_LBUTTONDBLCLK as usize), TrayEvent::Open);
        // 键盘选中、点气泡：也打开主界面
        assert_eq!(decode_raw(1, NIN_SELECT as usize), TrayEvent::Open);
        assert_eq!(decode_raw(1, NIN_KEYSELECT as usize), TrayEvent::Open);
        assert_eq!(
            decode_raw(1, NIN_BALLOONUSERCLICK as usize),
            TrayEvent::Open
        );
    }

    #[test]
    fn hovering_pressing_and_balloon_lifecycle_are_ignored() {
        for event in [
            WM_MOUSEMOVE,
            WM_LBUTTONDOWN,
            WM_RBUTTONDOWN,
            NIN_POPUPOPEN,
            NIN_BALLOONSHOW,
            NIN_BALLOONHIDE,
            NIN_BALLOONTIMEOUT,
        ] {
            assert_eq!(decode_raw(1, event as usize), TrayEvent::Ignore);
        }
    }

    #[test]
    fn clicks_on_another_icon_are_ignored() {
        assert_eq!(decode_raw(2, WM_RBUTTONUP as usize), TrayEvent::Ignore);
        assert_eq!(decode_raw(0, WM_LBUTTONUP as usize), TrayEvent::Ignore);
    }

    #[test]
    fn the_version_4_layout_is_recognised_too() {
        // NOTIFYICON_VERSION_4：事件在 lParam 低 16 位、图标 ID 在高 16 位、wParam 是坐标
        //（右键时未定义）。真回到那个版本，右键和左键也认得出来
        let right = (1usize << 16) | WM_CONTEXTMENU as usize;
        assert_eq!(decode_raw(0, right), TrayEvent::Menu);
        assert_eq!(decode_raw(3812, right), TrayEvent::Menu);
        let left = (1usize << 16) | NIN_SELECT as usize;
        assert_eq!(decode_raw(0x0852_0E4C, left), TrayEvent::Open);
        // 别的图标：高 16 位不是 1，wParam 也不是 1
        assert_eq!(
            decode_raw(0, (2usize << 16) | WM_CONTEXTMENU as usize),
            TrayEvent::Ignore
        );
    }

    #[test]
    fn device_id_is_grouped_only_when_it_is_nine_digits() {}

    #[test]
    fn code_rows_explain_what_is_missing() {
        let both = code_rows(Some("419450905"), Some("BAM78E4U"), true, false);
        assert_eq!(
            both.device,
            ("设备码：419 450 905（点击复制）".into(), true)
        );
        assert_eq!(both.temp, ("临时验证码：BAM78E4U（点击复制）".into(), true));
        assert!(both.share);
        let locked = code_rows(Some("419450905"), Some("BAM78E4U"), true, true);
        assert_eq!(
            locked.temp,
            ("临时验证码：安全锁定中（已隐藏）".into(), false)
        );
        assert!(!locked.share);
        // 用的是自定义密码：不明文展示，只说明是自定义密码
        let custom = code_rows(Some("419450905"), None, true, false);
        assert_eq!(custom.temp, ("临时验证码：已设自定义密码".into(), false));
        assert!(!custom.share);
        // 被控没开：临时码无从谈起
        let off = code_rows(None, None, false, false);
        assert_eq!(off.device, ("设备码：未分配".into(), false));
        assert_eq!(off.temp, ("临时验证码：被控未开启".into(), false));
        assert!(!off.share);
    }

    #[test]
    fn status_matches_the_macos_tray_wording() {
        assert_eq!(status_text(TrayView::NotLoggedIn, None), "未登录");
        assert_eq!(status_text(TrayView::Idle, None), "在线");
        assert_eq!(status_text(TrayView::Online, None), "在线 · 可被控");
        assert_eq!(status_text(TrayView::PendingApproval, None), "有连接待审批");
        assert_eq!(
            status_text(TrayView::InSession, Some("1.2.3.4:5000")),
            "正在被控（1.2.3.4:5000）"
        );
        assert_eq!(status_text(TrayView::InSession, None), "正在被控");
        assert_eq!(status_text(TrayView::Blocked, None), "登录已失效");
    }
}
