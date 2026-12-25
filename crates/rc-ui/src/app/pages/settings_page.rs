//! 设置页：常规/安全/网络三 tab。
//!
//! 安全 tab 的每一项都真的生效（对齐 macOS 的「安全」设置）：
//!
//! - **默认开启加密连接**：决定新会话是否做端到端 mTLS / E2EE，以及被控端的局域网直连
//!   监听是否强制 mTLS；
//! - **断开后锁定远程屏幕**：主动断开前请被控端锁屏；
//! - **被控验证方式**：临时验证码（每次远控结束自动刷新，可手动刷新）⇄ 自定义密码；
//! - **本机 mTLS 设备证书**：序列号 / 到期时间，可立即续签；
//! - **被远程协助时允许文件互传**。
//!
//! 保存结果写在页内的状态行上（失败时开关拨回原位），不再写到别的页去。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::chrome::Modal;
use super::{super::actions::*, super::App};
use windows::core::Result;

use crate::biz::proxy_cfg;
use crate::biz::settings as biz_settings;
use rc_client_core::app_prefs::{
    self, AppPrefs, ConnectionMode, SecurityPrefsPatch, StreamPrefsPatch,
};
use rc_client_core::cert_manager::DeviceCertMetadata;
use rc_client_core::codec_selector::CodecSelectionPref;
use rc_client_core::proxy::ProxyMode;
use windows::core::HSTRING;
use windows::UI::Xaml::Controls::Primitives::ToggleButton;
use windows::UI::Xaml::Controls::{ContentControl, PasswordBox, TextBox, ToggleSwitch};

/// 「被控验证方式」下拉：临时验证码。
const VERIFY_MODE_TEMP: i32 = 0;
/// 「被控验证方式」下拉：自定义密码。
const VERIFY_MODE_CUSTOM: i32 = 1;
/// 「被控验证方式」下拉：无密码（仅机主审批）。
const VERIFY_MODE_APPROVAL_ONLY: i32 = 2;

/// 代理下拉的三个选项对应的 core 代理模式。
fn proxy_mode_of(mode: u8) -> ProxyMode {
    match mode {
        proxy_cfg::MODE_MANUAL => ProxyMode::Manual,
        proxy_cfg::MODE_SYSTEM => ProxyMode::System,
        _ => ProxyMode::None,
    }
}

/// 本机设备证书的状态文案（与 macOS 设置页同一口径）。
pub(crate) fn cert_status_text(metadata: Option<&DeviceCertMetadata>, now_unix_sec: u64) -> String {
    match metadata {
        Some(cert) if cert.expires_at_unix_sec > now_unix_sec => {
            let days_left = (cert.expires_at_unix_sec - now_unix_sec) / 86_400;
            format!(
                "mTLS 设备证书有效 · 还有 {days_left} 天到期 · 序列号 {}",
                cert.serial_hex
            )
        }
        Some(_) => "mTLS 设备证书已过期，请点击右侧立即续签设备证书".to_string(),
        None => "未签发（请先登录）".to_string(),
    }
}

/// 当前 Unix 时间（秒）；取不到时按 0 处理（只会让证书显示成「已过期」，不会误报有效）。
fn now_unix_sec() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// 「允许远程唤醒本机」开关下面那句话。
///
/// 网卡地址不管开关开没开都随设备信息上报，开关只决定这台电脑能不能被远程开机——
/// 所以开没开都说清楚用的是哪块网卡，免得用户以为没开就没报。
fn wol_caption(on: bool, mac: Option<&str>) -> String {
    const NEEDS: &str = "需要网卡与固件支持并开启 WoL";
    match (on, mac) {
        (false, Some(mac)) => format!(
            "本机网卡 {mac} 已随设备信息上报；开启后，同一账号下的其它设备就可以对这台电脑发起远程开机（{NEEDS}）"
        ),
        (false, None) => format!(
            "没有找到可用的物理网卡，远程开机可能无法使用；开启后，同一账号下的其它设备就可以对这台电脑发起远程开机（{NEEDS}）"
        ),
        (true, Some(mac)) => {
            format!("已允许远程开机，唤醒的是本机网卡 {mac}（{NEEDS}）")
        }
        (true, None) => format!(
            "已允许远程开机，但没有找到可用的物理网卡，可能无法使用（{NEEDS}）"
        ),
    }
}

/// 虚拟显示器驱动下载/安装/卸载单飞状态机（防双击风暴、防卸载中途切后台服务、驱动取消与关窗守卫）。
#[derive(Default)]
pub(crate) enum VddOpState {
    #[default]
    Idle,
    Downloading {
        cancel: Arc<AtomicBool>,
    },
    Installing,
    Uninstalling,
}

/// 格式化虚拟显示器驱动状态说明文案（纯函数，单测与 UI 共用）。
pub(crate) fn format_vdd_status_caption(snap: &rc_vdd_win::types::VddStatusSnapshot) -> String {
    let channel = if snap.via_daemon {
        "守护服务托管"
    } else {
        "本地直连"
    };
    let ver = snap
        .driver_version
        .as_deref()
        .map(|v| format!(" {v}"))
        .unwrap_or_default();
    match snap.state {
        rc_vdd_win::types::VddDriverState::Ready => {
            if snap.active_count > 0 {
                format!(
                    "Parsec VDD{ver} 已就绪（{channel} · 当前活跃 {} 块虚拟屏），支持扩展虚拟屏与 2× HiDPI 窗口隔离",
                    snap.active_count
                )
            } else {
                format!(
                    "Parsec VDD{ver} 已就绪（{channel}），支持被控端扩展虚拟屏与 2× HiDPI 单应用窗口隔离"
                )
            }
        }
        rc_vdd_win::types::VddDriverState::NotInstalled => {
            "未安装虚拟显示器驱动（Parsec VDD，微软 WHQL 签名）。如需使用扩展虚拟屏与 2× 窗口隔离，可在此确认安装，随时支持一键卸载".to_string()
        }
        rc_vdd_win::types::VddDriverState::PermissionDenied => {
            let reason = snap.detail.as_deref().unwrap_or("拒绝访问");
            if reason.contains("升级或重启后台服务") {
                format!("检测到虚拟显示器驱动但当前权限不足：{reason}")
            } else {
                format!("检测到虚拟显示器驱动但当前权限不足（{reason}），建议开启上方「后台服务」后重新检测")
            }
        }
        rc_vdd_win::types::VddDriverState::BusyByOtherApp => {
            "检测到虚拟显示器驱动正被其他程序占用，请释放占用后点击「重新检测」".to_string()
        }
        rc_vdd_win::types::VddDriverState::Unavailable => {
            let reason = snap.detail.as_deref().unwrap_or("未知错误");
            format!("虚拟显示器驱动暂不可用：{reason}")
        }
    }
}

impl App {
    /// 当前是否正处于虚拟显示器驱动下载/安装/卸载在途态。
    pub(crate) fn is_vdd_op_busy(&self) -> bool {
        !matches!(self.vdd_op_state, VddOpState::Idle)
    }

    /// 当前是否正处于可取消的驱动下载阶段。
    pub(crate) fn is_vdd_download_cancellable(&self) -> bool {
        matches!(
            self.vdd_op_state,
            VddOpState::Downloading { ref cancel } if !cancel.load(Ordering::Acquire)
        )
    }

    /// 进程退出收尾时主动置位取消标志，立即终止在途的 `curl.exe` 下载子进程。
    pub(crate) fn cancel_vdd_download_if_any(&self) {
        if let VddOpState::Downloading { ref cancel } = self.vdd_op_state {
            cancel.store(true, Ordering::Release);
        }
    }

    /// 统一同步设置页虚拟显示器驱动操作按钮的显隐与启用状态（单一真源）。
    pub(crate) fn apply_vdd_buttons_from_state(&mut self) -> Result<()> {
        match self.vdd_op_state {
            VddOpState::Downloading { .. } => {
                self.set_visible("VddInstallBtn", false)?;
                self.set_visible("VddManualDownloadBtn", false)?;
                self.set_visible("VddUninstallBtn", false)?;
                self.set_visible("VddCancelBtn", true)?;
            }
            VddOpState::Installing | VddOpState::Uninstalling => {
                self.set_visible("VddInstallBtn", false)?;
                self.set_visible("VddManualDownloadBtn", false)?;
                self.set_visible("VddUninstallBtn", false)?;
                self.set_visible("VddCancelBtn", false)?;
            }
            VddOpState::Idle => {
                let (show_install, show_uninstall) = match self.vdd_last_status.as_ref() {
                    Some(snap) => (
                        rc_vdd_win::needs_driver_install(snap),
                        snap.driver_installed,
                    ),
                    None => (false, false),
                };
                self.set_visible("VddInstallBtn", show_install)?;
                self.set_visible("VddManualDownloadBtn", show_install)?;
                self.set_visible("VddUninstallBtn", show_uninstall)?;
                self.set_visible("VddCancelBtn", false)?;
            }
        }
        self.apply_client_lock_ui()
    }

    /// 在后台线程探测虚拟显示器驱动状态，零阻塞 UI 线程、防并发风暴并按单调代次淘汰旧回调。
    pub(crate) fn trigger_vdd_status_probe(&self, force_refresh: bool) {
        if self.is_vdd_op_busy() || self.vdd_probe_in_flight.get() {
            return;
        }
        let next_gen = self.vdd_probe_gen.get().wrapping_add(1).max(1);
        self.vdd_probe_gen.set(next_gen);
        self.vdd_probe_in_flight.set(true);
        if force_refresh {
            let _ = self.label("VddStatusCaption", "正在重新检测本机虚拟显示器驱动…");
        }
        let events = self.events.clone();
        if std::thread::Builder::new()
            .name("rc-ui-vdd-probe".to_string())
            .spawn(move || {
                if force_refresh {
                    rc_vdd_win::invalidate_status_cache();
                }
                let snap = if force_refresh {
                    rc_vdd_win::probe_status()
                } else {
                    rc_vdd_win::cached_status()
                };
                events.send(Event::VddStatusProbed(next_gen, snap));
            })
            .is_err()
        {
            self.vdd_probe_in_flight.set(false);
        }
    }

    pub(crate) fn on_vdd_status_probed(
        &mut self,
        probe_gen: u64,
        snap: rc_vdd_win::types::VddStatusSnapshot,
    ) {
        if probe_gen != self.vdd_probe_gen.get() {
            return;
        }
        self.vdd_probe_in_flight.set(false);
        if self.is_vdd_op_busy() {
            return;
        }
        let caption = format_vdd_status_caption(&snap);
        self.vdd_last_status = Some(snap);
        let _ = self.label("VddStatusCaption", &caption);
        let _ = self.apply_vdd_buttons_from_state();
    }

    /// 设置页「手动下载」：通过系统浏览器打开微软 WHQL 官方驱动安装包直链（离线/故障兜底）。
    pub(crate) fn on_vdd_open_manual_download(&mut self) -> Result<()> {
        match rc_vdd_win::installer::open_official_driver_download_page() {
            Ok(()) => self.show_toast(
                "已打开 Parsec VDD 官方驱动下载链接，安装完成后点击「重新检测」即可启用",
            ),
            Err(err) => self.show_toast(&format!("打开官方驱动下载链接失败：{err}")),
        }
    }

    /// 设置页「安装虚拟屏驱动」：弹出显式确认模态框，绝不静默下载或安装。
    pub(crate) fn on_vdd_install_ask(&mut self) -> Result<()> {
        if self.is_vdd_op_busy() {
            return self.show_toast("虚拟显示器驱动操作正在进行中，请稍候");
        }
        if self.busy || self.handoff_in_flight {
            return self.show_toast("当前有其他系统操作正在执行，请稍候再试");
        }
        self.vdd_confirm_mode = Some(VddOpKind::Install);
        self.label(
            "VddConfirmDesc",
            "将从 Parsec 官方服务器下载微软 WHQL 签名的虚拟显示器驱动（Parsec VDD v0.45，约 505 KB），经本地 SHA-256 哈希与数字签名双重校验后自动安装，用于启用被控端扩展虚拟屏与 2× 窗口隔离。\n\n· 仅在本机电脑安装，需要管理员权限（已开启后台服务时免 UAC 弹窗）\n· 不会默认静默安装，后续随时可在本页点击「卸载驱动」彻底移除",
        )?;
        if let Some(btn) = self.find_opt::<ContentControl>("VddConfirmSubmitBtn") {
            btn.SetContent(&windows::Foundation::PropertyValue::CreateString(
                HSTRING::from("确认下载并安装"),
            )?)?;
        }
        self.open_modal(Modal::VddDriverConfirm, "确认安装虚拟显示器驱动")
    }

    /// 设置页「卸载驱动」：弹出显式确认模态框，说明窗口救援与影响范围。
    pub(crate) fn on_vdd_uninstall_ask(&mut self) -> Result<()> {
        if self.is_vdd_op_busy() {
            return self.show_toast("虚拟显示器驱动操作正在进行中，请稍候");
        }
        if self.busy || self.handoff_in_flight {
            return self.show_toast("当前有其他系统操作正在执行，请稍候再试");
        }
        self.vdd_confirm_mode = Some(VddOpKind::Uninstall);
        self.label(
            "VddConfirmDesc",
            "确认卸载本机 Parsec Virtual Display Driver 虚拟显示器驱动吗？\n\n· 卸载前将自动把虚拟屏上的窗口安全移回主显示器并关闭所有虚拟屏\n· 若本机同时使用 Parsec 客户端，卸载可能影响其虚拟显示器功能\n· 卸载完成后可随时在本页重新确认安装",
        )?;
        if let Some(btn) = self.find_opt::<ContentControl>("VddConfirmSubmitBtn") {
            btn.SetContent(&windows::Foundation::PropertyValue::CreateString(
                HSTRING::from("确认卸载驱动"),
            )?)?;
        }
        self.open_modal(Modal::VddDriverConfirm, "确认卸载虚拟显示器驱动")
    }

    /// 显式确认弹窗点击「确认」后真正启动后台单飞下载/安装或救援/卸载线程。
    pub(crate) fn on_vdd_confirm_submit(&mut self) -> Result<()> {
        let Some(kind) = self.vdd_confirm_mode.take() else {
            return self.close_modal();
        };
        self.close_modal()?;
        if self.is_vdd_op_busy() || self.busy || self.handoff_in_flight {
            return self.show_toast("当前有其他系统操作正在执行，请稍候再试");
        }

        // 递增操作代次并淘汰任何在途旧状态探测，杜绝乱序回调覆盖进度文案
        self.vdd_op_gen = self.vdd_op_gen.wrapping_add(1).max(1);
        let op_gen = self.vdd_op_gen;
        let next_probe = self.vdd_probe_gen.get().wrapping_add(1).max(1);
        self.vdd_probe_gen.set(next_probe);
        self.vdd_probe_in_flight.set(false);

        match kind {
            VddOpKind::Install => {
                let cancel = Arc::new(AtomicBool::new(false));
                self.vdd_op_state = VddOpState::Downloading {
                    cancel: Arc::clone(&cancel),
                };
                self.label(
                    "VddStatusCaption",
                    "正在从 Parsec 官方源下载虚拟显示器驱动（v0.45）…",
                )?;
                self.apply_vdd_buttons_from_state()?;
                let events = self.sender();
                if std::thread::Builder::new()
                    .name("rc-ui-vdd-install".to_string())
                    .spawn(move || {
                        let outcome = run_vdd_install_worker(op_gen, &cancel, &events);
                        events.send(Event::VddOpFinished(op_gen, VddOpKind::Install, outcome));
                    })
                    .is_err()
                {
                    self.vdd_op_state = VddOpState::Idle;
                    self.apply_vdd_buttons_from_state()?;
                    return self.show_toast("无法启动驱动安装后台线程");
                }
            }
            VddOpKind::Uninstall => {
                self.vdd_op_state = VddOpState::Uninstalling;
                self.label(
                    "VddStatusCaption",
                    "正在将虚拟屏窗口安全移回主屏并卸载虚拟显示器驱动…",
                )?;
                self.apply_vdd_buttons_from_state()?;
                let events = self.sender();
                if std::thread::Builder::new()
                    .name("rc-ui-vdd-uninstall".to_string())
                    .spawn(move || {
                        let outcome = run_vdd_uninstall_worker(op_gen, &events);
                        events.send(Event::VddOpFinished(op_gen, VddOpKind::Uninstall, outcome));
                    })
                    .is_err()
                {
                    self.vdd_op_state = VddOpState::Idle;
                    self.apply_vdd_buttons_from_state()?;
                    return self.show_toast("无法启动驱动卸载后台线程");
                }
            }
        }
        Ok(())
    }

    /// 点击「取消下载」：原子置位取消标记并立即禁用按钮防重复点击。
    pub(crate) fn on_vdd_cancel_download(&mut self) -> Result<()> {
        if let VddOpState::Downloading { ref cancel } = self.vdd_op_state {
            cancel.store(true, Ordering::Release);
            let _ = self.label("VddStatusCaption", "正在取消驱动下载…");
            let _ = self.apply_client_lock_ui();
        }
        Ok(())
    }

    /// 消费后台线程发回的驱动下载/安装/卸载阶段提示。
    pub(crate) fn on_vdd_op_progress(
        &mut self,
        op_gen: u64,
        text: String,
        cancellable: bool,
    ) -> Result<()> {
        if op_gen != self.vdd_op_gen || !self.is_vdd_op_busy() {
            return Ok(());
        }
        if !cancellable && matches!(self.vdd_op_state, VddOpState::Downloading { .. }) {
            self.vdd_op_state = VddOpState::Installing;
            self.apply_vdd_buttons_from_state()?;
        }
        self.label("VddStatusCaption", &text)
    }

    /// 驱动安装或卸载结束：回 Idle、恢复按钮与后台服务开关、弹明确提示并立即复测真实状态。
    pub(crate) fn on_vdd_op_finished(
        &mut self,
        op_gen: u64,
        kind: VddOpKind,
        result: std::result::Result<VddOpOutcome, String>,
    ) -> Result<()> {
        if op_gen != self.vdd_op_gen {
            return Ok(());
        }
        self.vdd_op_state = VddOpState::Idle;
        if result.is_ok() {
            // 操作成功后先清空旧快照，防止复测完成前的瞬间闪烁旧状态按钮（如安装完闪现「安装」）
            self.vdd_last_status = None;
        }
        self.apply_vdd_buttons_from_state()?;
        match (kind, result) {
            (VddOpKind::Install, Ok(_)) => {
                self.show_toast("虚拟显示器驱动（Parsec VDD）安装成功，已就绪")?;
            }
            (VddOpKind::Uninstall, Ok(outcome)) => {
                let msg = if outcome.reboot_required {
                    outcome
                        .detail
                        .as_deref()
                        .unwrap_or("虚拟显示器驱动已卸载，重启电脑后完全生效")
                } else {
                    "虚拟显示器驱动已彻底卸载"
                };
                self.show_toast(msg)?;
            }
            (VddOpKind::Install, Err(err)) => {
                if err.contains("已取消") {
                    self.show_toast(&err)?;
                } else {
                    self.show_toast(&format!("安装虚拟显示器驱动失败：{err}"))?;
                }
            }
            (VddOpKind::Uninstall, Err(err)) => {
                if err.contains("已取消") {
                    self.show_toast(&err)?;
                } else {
                    self.show_toast(&format!("卸载虚拟显示器驱动失败：{err}"))?;
                }
            }
        }
        self.trigger_vdd_status_probe(true);
        Ok(())
    }

    pub(crate) fn apply_settings_tab(&mut self, index: u8) -> Result<()> {
        for (name, on) in [
            ("TabGeneral", index == 0),
            ("TabSecurity", index == 1),
            ("TabNetwork", index == 2),
        ] {
            if let Some(tab) = self.find_opt::<ToggleButton>(name) {
                set_checked(&tab, on)?;
            }
        }
        self.set_visible("PanelGeneral", index == 0)?;
        self.set_visible("PanelSecurity", index == 1)?;
        self.set_visible("PanelNetwork", index == 2)?;
        // 选项卡真的换了才让新面板淡入（进设置页时 `settings_tab_current` 也会调到这里，那时页面整体已经在淡入）
        if self.chrome.settings_tab.get() != Some(index) {
            self.chrome.settings_tab.set(Some(index));
            let panel = match index {
                1 => "PanelSecurity",
                2 => "PanelNetwork",
                _ => "PanelGeneral",
            };
            self.play_enter(panel);
        }
        if index == 0 {
            self.trigger_vdd_status_probe(false);
        }
        if index == 1 {
            self.refresh_cert_status()?;
            self.sync_saved_passwords_summary()?;
        }
        if index != 2 {
            self.invalidate_network_probe()?;
        }
        if index == 2 {
            self.settings_tab_current()?;
        }
        Ok(())
    }

    pub(crate) fn settings_tab_current(&mut self) -> Result<()> {
        if self.network_last_probe.take().is_some() {
            let _ = self.label("NetworkError", "");
        }
        let cfg = self.auth.server_config();
        let (signal_port, relay_port) = biz_settings::effective_ports(&cfg);
        self.find::<TextBox>("NetworkOrigin")?
            .SetText(HSTRING::from(&biz_settings::editable_origin(&cfg)))?;
        self.find::<TextBox>("NetworkSignalPort")?
            .SetText(HSTRING::from(&signal_port.to_string()))?;
        self.find::<TextBox>("NetworkRelayPort")?
            .SetText(HSTRING::from(&relay_port.to_string()))?;
        let summary = biz_settings::format_server_summary(&cfg);
        self.label("CurrentServerCaption", &format!("当前：{summary}"))
    }

    pub(crate) fn load_prefs_into_ui(&mut self) -> Result<()> {
        let prefs = self.prefs.lock().unwrap().clone();
        // 与会话窗口的码率菜单同一份档位表（顺序即下拉框顺序）；不认识的档位按自适应
        let index = crate::biz::session::BITRATE_PRESETS
            .iter()
            .position(|preset| preset.name == prefs.bitrate_preset.as_str())
            .unwrap_or(0);
        self.set_quality_box_silently(index as i32)?;
        if let Some(toggle) = self.find_opt::<ToggleSwitch>("HudToggle") {
            toggle.SetIsOn(prefs.show_hud)?;
        }
        self.set_refine_toggle_silently(prefs.still_refinement_enabled)?;
        if let Some(toggle) = self.find_opt::<ToggleSwitch>("LockOnExitToggle") {
            toggle.SetIsOn(prefs.lock_on_exit)?;
        }
        if let Some(toggle) = self.find_opt::<ToggleSwitch>("FileTransferToggle") {
            toggle.SetIsOn(prefs.allow_assist_file_transfer)?;
        }
        if let Some(toggle) = self.find_opt::<ToggleSwitch>("AssistToggle") {
            toggle.SetIsOn(prefs.allow_remote_assist)?;
        }
        if let Some(toggle) = self.find_opt::<ToggleSwitch>("WolToggle") {
            toggle.SetIsOn(prefs.allow_wol)?;
        }
        if let Some(toggle) = self.find_opt::<ToggleSwitch>("RemotePowerToggle") {
            toggle.SetIsOn(prefs.allow_remote_power)?;
        }
        if let Some(toggle) = self.find_opt::<ToggleSwitch>("RemotePowerConfirmToggle") {
            toggle.SetIsOn(prefs.confirm_remote_power_when_active)?;
        }
        if let Some(toggle) = self.find_opt::<ToggleSwitch>("DebugLogToggle") {
            toggle.SetIsOn(prefs.debug_log_enabled)?;
        }
        // W1 常规扩展项：默认画质偏好 / 保持唤醒 / 关闭窗口策略 / 文件存储路径
        let codec_idx = match prefs.codec_selection_pref.sanitize_user_pref() {
            CodecSelectionPref::OfficeClear => 1,
            CodecSelectionPref::UltraLowLatency => 2,
            CodecSelectionPref::Auto | CodecSelectionPref::Manual(_) => 0,
        };
        self.set_combo_index("DefaultCodecPrefBox", codec_idx)?;
        let awake_idx = match prefs.keep_awake_mode.as_str() {
            "10m" => 1,
            "30m" => 2,
            "1h" => 3,
            _ => 0,
        };
        self.set_combo_index("KeepAwakeBox", awake_idx)?;
        self.apply_keep_awake_state(&prefs.keep_awake_mode)?;
        self.set_combo_index("CloseWindowBox", if prefs.close_to_tray { 0 } else { 1 })?;
        crate::ui::shell::set_close_to_tray(prefs.close_to_tray);
        let transfer_dir_label = prefs.resolved_file_transfer_dir().display().to_string();
        let _ = self.label("FileTransferDirCaption", &transfer_dir_label);
        // W1 网络扩展项：默认连接模式 / UPnP / 更新镜像
        let conn_idx = match prefs.connection_mode {
            ConnectionMode::P2pOnly => 1,
            ConnectionMode::TcpRelay => 2,
            ConnectionMode::Auto => 0,
        };
        self.set_combo_index("DefaultConnModeBox", conn_idx)?;
        if let Some(toggle) = self.find_opt::<ToggleSwitch>("UpnpToggle") {
            toggle.SetIsOn(prefs.upnp_enabled)?;
        }
        self.render_upnp_status()?;
        if let Some(box_) = self.find_opt::<TextBox>("UpdateMirrorUrlBox") {
            let _ = box_.SetText(HSTRING::from(prefs.update_mirror_url.as_str()));
        }
        self.render_wol_caption()?;
        // 代理：下拉指到已保存的模式，地址只显示不含密码的形式
        self.set_combo_index(
            "ProxyModeBox",
            i32::from(proxy_cfg::mode_index(&prefs.proxy)),
        )?;
        if let Some(box_) = self.find_opt::<TextBox>("ProxyUrl") {
            box_.SetText(HSTRING::from(proxy_cfg::display(&prefs.proxy)))?;
        }
        self.sync_proxy_mode_ui()?;
        // 验证方式与自定义访问密码（None=临时验证码，Some("")=无密码仅机主审批，Some(pw)=自定义密码）
        let (verify_mode, custom_pw) =
            match rc_appcore::host::parse_host_password_mode(prefs.custom_host_password.as_deref())
            {
                rc_appcore::host::HostPasswordMode::TempCode => (HostVerifyUiMode::TempCode, None),
                rc_appcore::host::HostPasswordMode::ApprovalOnly => {
                    (HostVerifyUiMode::ApprovalOnly, None)
                }
                rc_appcore::host::HostPasswordMode::Custom(pw) => {
                    (HostVerifyUiMode::CustomPassword, Some(pw))
                }
            };
        self.sync_host_password_box(custom_pw.as_deref())?;
        self.show_host_verify_mode(verify_mode)?;
        self.sync_log_settings_ui()?;
        self.sync_gpu_settings_ui()?;
        self.sync_saved_passwords_summary()?;
        self.refresh_cert_status()
    }

    /// 把「被控验证方式」下拉与随附控件摆成指定模式（下拉在本设备卡片上，自定义密码的编辑在设置页）。
    /// 同时记住为当前模式——载入设置时用，免得下拉的变更事件被当成用户操作。
    fn show_host_verify_mode(&mut self, mode: HostVerifyUiMode) -> Result<()> {
        self.host_verify_mode = Some(mode);
        self.set_combo_index(
            "HostVerifyMode",
            match mode {
                HostVerifyUiMode::TempCode => VERIFY_MODE_TEMP,
                HostVerifyUiMode::CustomPassword => VERIFY_MODE_CUSTOM,
                HostVerifyUiMode::ApprovalOnly => VERIFY_MODE_APPROVAL_ONLY,
            },
        )?;
        let is_custom = mode == HostVerifyUiMode::CustomPassword;
        let is_temp = mode == HostVerifyUiMode::TempCode;
        self.set_visible("HostVerifyCustomPanel", is_custom)?;
        self.set_visible("HostRotateCodeButton", is_temp)?;
        self.set_visible("AssistRotateCode", is_temp)?;
        self.set_visible("AssistVerifySettings", is_custom)?;
        self.client_lock.host_code_revealed = false;
        self.refresh_host_code()
    }

    /// 设置页的自定义访问密码输入框回填成已保存的那份。
    fn sync_host_password_box(&self, password: Option<&str>) -> Result<()> {
        if let Some(box_) = self.find_opt::<PasswordBox>("HostVerifyPassword") {
            box_.SetPassword(password.unwrap_or_default())?;
        }
        Ok(())
    }

    /// 应用并保存一项安全设置，成功后页内提示 `done`。
    ///
    /// 返回 `Err` 时设置没有保存：调用方负责把控件拨回原位。
    fn apply_security_patch(
        &mut self,
        patch: SecurityPrefsPatch,
        done: &str,
    ) -> std::result::Result<(), String> {
        let mut prefs = self.prefs.lock().unwrap();
        if let Err(err) = prefs.apply_security_patch(patch) {
            drop(prefs);
            let _ = self.label("SecurityStatus", &format!("保存安全设置失败：{err}"));
            return Err(err);
        }
        if let Err(err) = save_default_prefs_locked(&prefs) {
            drop(prefs);
            let _ = self.label("SecurityStatus", &format!("写入安全设置失败：{err}"));
            return Err(err);
        }
        let snapshot = prefs.clone();
        drop(prefs);
        notify_agent_and_daemon_prefs(snapshot);
        let _ = self.label("SecurityStatus", done);
        Ok(())
    }

    /// 安全 tab 的开关变了：写入偏好并落盘，成功后页内提示 `done`。
    ///
    /// 返回是否保存成功；失败时开关已被拨回原位（显示与实际必须一致），
    /// 调用方据此决定要不要把新值热切换给运行中的被控服务。
    pub(crate) fn on_security_toggle(
        &mut self,
        name: &str,
        apply: impl FnOnce(&mut AppPrefs) -> std::result::Result<(), String>,
        done: &str,
    ) -> Result<bool> {
        let after = self
            .find_opt::<ToggleSwitch>(name)
            .and_then(|toggle| toggle.IsOn().ok())
            .unwrap_or(false);
        let saved = {
            let mut prefs = self.prefs.lock().unwrap();
            apply(&mut prefs)
                .and_then(|_| save_default_prefs_locked(&prefs))
                .map(|_| prefs.clone())
        };
        match saved {
            Ok(snapshot) => {
                notify_agent_and_daemon_prefs(snapshot);
                let _ = self.label("SecurityStatus", done);
                Ok(true)
            }
            Err(err) => {
                let _ = self.label("SecurityStatus", &format!("保存安全设置失败：{err}"));
                let _ = self.set_switch_on(name, !after);
                Ok(false)
            }
        }
    }

    /// 代理模式下拉变了：手动模式才让填地址；说明句跟着模式走（跟随系统时带上读到的系统代理）。
    pub(crate) fn sync_proxy_mode_ui(&self) -> Result<()> {
        let mode = self.proxy_mode()?;
        let manual = mode == proxy_cfg::MODE_MANUAL;
        self.set_enabled("ProxyUrl", manual)?;
        let system = rc_client_core::platform::resolve_system_proxy();
        self.label(
            "ProxyModeCaption",
            &proxy_cfg::mode_caption(proxy_mode_of(mode), system.as_ref()),
        )
    }

    /// 代理下拉当前选的是哪一项（0 不使用 / 1 手动指定 / 2 跟随系统）。
    fn proxy_mode(&self) -> Result<u8> {
        Ok(self
            .combo_index("ProxyModeBox")
            .map_or(proxy_cfg::MODE_NONE, |idx| idx.min(2) as u8))
    }

    /// 「应用」：按下拉的模式 + 输入的地址得到新配置，立即生效并落盘（密码不回显）。
    pub(crate) fn on_proxy_apply(&mut self) -> Result<()> {
        let mode = self.proxy_mode()?;
        let input = self
            .find_opt::<TextBox>("ProxyUrl")
            .and_then(|b| b.Text().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let saved = self.prefs.lock().unwrap().proxy.clone();
        let cfg = match proxy_cfg::build_with_mode(mode, &input, &saved) {
            Ok(cfg) => cfg,
            Err(err) => return self.label("ProxyStatus", &format!("失败：{err}")),
        };
        rc_client_core::proxy::set_global_proxy_config(cfg.clone());
        let switched = if self.proxy_mode {
            if self.logged_in {
                Ok(())
            } else {
                Err(String::new())
            }
        } else {
            self.runtime.set_proxy(cfg.clone())
        };
        // 输入框回写为不含密码的地址
        if let Some(box_) = self.find_opt::<TextBox>("ProxyUrl") {
            let _ = box_.SetText(HSTRING::from(proxy_cfg::display(&cfg)));
        }
        self.save_prefs_patch({
            let cfg = cfg.clone();
            move |prefs| {
                prefs.proxy = cfg;
                Ok(())
            }
        })?;
        let text = match (&switched, cfg.mode) {
            (Ok(()), _) => "代理已生效，正在通过新通道重连…",
            (Err(_), ProxyMode::None) => "已关闭代理",
            (Err(_), _) => "代理已保存，登录时生效",
        };
        self.label("ProxyStatus", text)
    }

    /// 「允许远程唤醒本机」开关：落盘后立刻把开关报给服务端（#7 Wake-on-LAN 的被唤醒方）。
    /// 网卡地址始终在服务端，所以打开开关的那一帧就完整生效，不用等地址报上去。
    ///
    /// 开关被程序拨到已保存的值时也会发 `Toggled`：与已保存的值一致就不是用户在操作。
    pub(crate) fn on_wol_toggled(&mut self, on: bool) -> Result<()> {
        if on == self.prefs.lock().unwrap().allow_wol {
            return Ok(());
        }
        if !self.on_security_toggle(
            "WolToggle",
            |prefs| {
                prefs.allow_wol = on;
                Ok(())
            },
            "已保存远程唤醒设置",
        )? {
            return Ok(());
        }
        // 信令还没连上时发送会失败：值已经记进客户端，重连后的注册帧会带上，不必报错；
        // 代理模式下已由 ReloadPrefs 通知后台代理立即同步上报
        if !self.proxy_mode {
            let _ = self.runtime.set_wol_enabled(on);
        }
        self.show_toast(if on {
            "已允许远程唤醒本机"
        } else {
            "已关闭远程唤醒"
        })?;
        self.render_wol_caption()
    }

    /// 开关下面那句话：开没开都说明用的是哪块网卡（找不到就直说）。
    fn render_wol_caption(&self) -> Result<()> {
        let on = self.prefs.lock().unwrap().allow_wol;
        let mac = rc_client_core::platform::primary_mac_address();
        self.label("WolCaption", &wol_caption(on, mac.as_deref()))
    }

    /// 「允许远程重启与关机本机」开关：落盘、同步后台代理与守护服务（含登录前态），并上报能力位。
    pub(crate) fn on_remote_power_toggled(&mut self, on: bool) -> Result<()> {
        if on == self.prefs.lock().unwrap().allow_remote_power {
            return Ok(());
        }
        if !self.on_security_toggle(
            "RemotePowerToggle",
            |prefs| {
                prefs.allow_remote_power = on;
                Ok(())
            },
            "已保存远程电源控制设置",
        )? {
            return Ok(());
        }
        self.sync_standalone_power_capability();
        self.show_toast(if on {
            "已允许同账号设备远程重启或关机本机"
        } else {
            "已关闭远程重启与关机本机"
        })
    }

    /// 「活跃桌面收到远程重启/关机时弹出倒计时确认」开关。
    pub(crate) fn on_remote_power_confirm_toggled(&mut self, on: bool) -> Result<()> {
        if on == self.prefs.lock().unwrap().confirm_remote_power_when_active {
            return Ok(());
        }
        if !self.on_security_toggle(
            "RemotePowerConfirmToggle",
            |prefs| {
                prefs.confirm_remote_power_when_active = on;
                Ok(())
            },
            "已保存活跃桌面倒计时确认设置",
        )? {
            return Ok(());
        }
        self.show_toast(if on {
            "活跃桌面收到远程重启/关机指令时将弹出可取消倒计时"
        } else {
            "已关闭活跃桌面倒计时弹窗（仍保留 3 秒优雅断开窗口）"
        })
    }

    /// 「被控验证方式」下拉变了：临时验证码 / 自定义密码 / 无密码（仅机主审批）。
    pub(crate) fn on_host_verify_mode(&mut self) -> Result<()> {
        let selected = self.combo_index("HostVerifyMode").map(|i| i as i32);
        let target = match selected {
            Some(VERIFY_MODE_CUSTOM) => HostVerifyUiMode::CustomPassword,
            Some(VERIFY_MODE_APPROVAL_ONLY) => HostVerifyUiMode::ApprovalOnly,
            _ => HostVerifyUiMode::TempCode,
        };
        // 载入设置时拨动下拉也会触发本事件：模式和记着的一样就不是用户操作
        if self.host_verify_mode == Some(target) {
            return Ok(());
        }
        let prev = self.host_verify_mode.unwrap_or(HostVerifyUiMode::TempCode);
        match target {
            HostVerifyUiMode::CustomPassword => {
                // 选了自定义密码只是把输入框摆出来；密码要点「保存密码」才生效
                self.show_host_verify_mode(HostVerifyUiMode::CustomPassword)
            }
            HostVerifyUiMode::ApprovalOnly => {
                let patch = SecurityPrefsPatch {
                    custom_host_password: Some(String::new()),
                    ..Default::default()
                };
                if self
                    .apply_security_patch(patch, "已切换为无密码（连接需经本机机主审批）")
                    .is_err()
                {
                    return self.show_host_verify_mode(prev);
                }
                self.sync_host_password_box(None)?;
                self.show_host_verify_mode(HostVerifyUiMode::ApprovalOnly)?;
                if !self.proxy_mode && self.host_rt.handle.is_some() {
                    self.host_rt.set_password_mode(Some(String::new()));
                    self.sync_lan_advertising();
                }
                self.refresh_host_code()?;
                self.show_toast("已关闭访问密码，连接需经本机审批")
            }
            HostVerifyUiMode::TempCode => {
                let patch = SecurityPrefsPatch {
                    clear_custom_host_password: Some(true),
                    ..Default::default()
                };
                if self
                    .apply_security_patch(patch, "已切换为临时验证码（每次远控结束自动刷新）")
                    .is_err()
                {
                    return self.show_host_verify_mode(prev);
                }
                self.sync_host_password_box(None)?;
                self.show_host_verify_mode(HostVerifyUiMode::TempCode)?;
                if !self.proxy_mode && self.host_rt.handle.is_some() {
                    self.host_rt.set_password_mode(None);
                    self.sync_lan_advertising();
                }
                self.refresh_host_code()?;
                self.show_toast("已切换为临时验证码")
            }
        }
    }

    /// 设置页「保存密码」：写入偏好；被控服务在跑就对下一次握手生效。
    pub(crate) fn on_host_verify_save(&mut self) -> Result<()> {
        let password = self
            .find_opt::<PasswordBox>("HostVerifyPassword")
            .and_then(|box_| box_.Password().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        if password.is_empty() {
            return self.label(
                "SecurityStatus",
                "自定义密码不能为空；不想用密码请把验证方式改为临时验证码或无密码审批",
            );
        }
        let patch = SecurityPrefsPatch {
            custom_host_password: Some(password.clone()),
            ..Default::default()
        };
        if self
            .apply_security_patch(patch, "已保存自定义访问密码")
            .is_err()
        {
            return Ok(());
        }
        self.host_verify_mode = Some(HostVerifyUiMode::CustomPassword);
        self.sync_host_password_box(Some(&password))?;
        if !self.proxy_mode && self.host_rt.handle.is_some() {
            self.host_rt.set_password_mode(Some(password.clone()));
            self.sync_lan_advertising();
        }
        self.refresh_host_code()?;
        Ok(())
    }

    /// 「刷新临时验证码」（本设备卡片与设置页都能点）：被控服务在跑才有的刷；刷完立刻生效。
    pub(crate) fn on_host_rotate_code(&mut self) -> Result<()> {
        if !self.effective_host_running() {
            return self.show_toast("被控未开启，没有可刷新的临时验证码");
        }
        if self.host_verify_mode != Some(HostVerifyUiMode::TempCode) {
            return self.show_toast("当前不是临时验证码模式");
        }
        if self.proxy_mode {
            let events = self.sender();
            std::thread::spawn(move || {
                events.send(Event::HostTempCodeRotated(
                    crate::biz::agent_proxy::proxy_rotate_temp_code(),
                ));
            });
            return Ok(());
        }
        self.host_rt.set_password_mode(None);
        self.sync_lan_advertising();
        self.refresh_host_code()?;
        self.show_toast("临时验证码已刷新，旧码立即作废")
    }

    /// 设置页「立即续签」：后台清掉旧证书、重新绑定并签发（纳管态走守护权威续签）。
    pub(crate) fn on_cert_renew(&mut self) -> Result<()> {
        if !self.logged_in {
            return self.label("SecurityStatus", "请先登录");
        }
        self.cert_renew_in_flight = true;
        let manager = self.auth.manager();
        let server_path = self.auth.server_path();
        let proxy_mode = self.proxy_mode;
        let events = self.sender();
        self.label("SecurityStatus", "正在续签设备证书…")?;
        std::thread::spawn(move || {
            events.send(Event::CertRenewFinished(
                crate::biz::auth::renew_device_cert(&manager, &server_path, proxy_mode),
            ));
        });
        Ok(())
    }

    pub(crate) fn on_cert_renew_finished(
        &mut self,
        result: std::result::Result<String, String>,
    ) -> Result<()> {
        self.cert_renew_in_flight = false;
        match result {
            Ok(device_id) => {
                // 独立模式下热刷本进程被控服务 mTLS；代理模式已在 renew_device_cert 中通知后台代理重载
                if !self.proxy_mode {
                    if let Err(err) = self.host_rt.refresh_mtls(&self.auth.manager()) {
                        return self.label(
                            "SecurityStatus",
                            &format!("设备证书续签成功，但被控服务更新证书失败：{err}"),
                        );
                    }
                }
                self.label(
                    "LocalIdText",
                    &rc_client_core::server_config::format_device_id(&device_id),
                )?;
                self.refresh_cert_status()?;
                self.label("SecurityStatus", "设备证书续签成功")
            }
            Err(err) => self.label("SecurityStatus", &format!("续签设备证书失败：{err}")),
        }
    }

    /// 刷新「本机 mTLS 设备证书」状态行。
    pub(crate) fn refresh_cert_status(&self) -> Result<()> {
        let metadata = self
            .auth
            .manager()
            .cert_manager()
            .load_device_cert_metadata();
        self.label(
            "CertStatusText",
            &cert_status_text(metadata.as_ref(), now_unix_sec()),
        )
    }

    pub(crate) fn save_prefs_patch(
        &mut self,
        apply: impl FnOnce(&mut AppPrefs) -> std::result::Result<(), String>,
    ) -> Result<()> {
        if let Err(err) = self.save_prefs_patch_checked(apply) {
            self.label("AssistError", &err)?;
        }
        Ok(())
    }

    /// 校验并原子落盘 `AppPrefs`（释放内存互斥锁后再拿跨进程文件锁执行「读磁盘→局部变更→原子写」RMW，
    /// 避免持锁阻塞或覆盖 `rc-host-agent` 并发写入的字段），失败时保持内存快照不变并返回错误文案。
    pub(crate) fn save_prefs_patch_checked(
        &mut self,
        apply: impl FnOnce(&mut AppPrefs) -> std::result::Result<(), String>,
    ) -> std::result::Result<(), String> {
        let fallback = self.prefs.lock().unwrap().clone();
        let merged = update_default_prefs_locked_checked(&fallback, apply)?;
        *self.prefs.lock().unwrap() = merged.clone();
        notify_agent_and_daemon_prefs(merged);
        Ok(())
    }

    pub(crate) fn on_default_codec_pref_changed(&mut self) -> Result<()> {
        let Some(idx) = self.combo_index("DefaultCodecPrefBox") else {
            return Ok(());
        };
        let pref = match idx {
            1 => CodecSelectionPref::OfficeClear,
            2 => CodecSelectionPref::UltraLowLatency,
            _ => CodecSelectionPref::Auto,
        };
        let current = self
            .prefs
            .lock()
            .unwrap()
            .codec_selection_pref
            .sanitize_user_pref();
        if pref == current {
            return Ok(());
        }
        self.save_prefs_patch(|prefs| {
            prefs.apply_stream_patch(StreamPrefsPatch {
                codec_selection_pref: Some(pref.as_user_mode_str().to_string()),
                ..Default::default()
            })
        })?;
        if let Some(active) = self.session.as_ref() {
            active.handle.set_codec_pref(pref);
            let _ = self.sync_quality_menu();
        }
        self.show_toast("已保存默认画质模式")
    }

    pub(crate) fn on_keep_awake_changed(&mut self) -> Result<()> {
        let Some(idx) = self.combo_index("KeepAwakeBox") else {
            return Ok(());
        };
        let mode = match idx {
            1 => "10m",
            2 => "30m",
            3 => "1h",
            _ => "never",
        };
        if self.prefs.lock().unwrap().keep_awake_mode == mode {
            return Ok(());
        }
        self.apply_keep_awake_state(mode)?;
        self.save_prefs_patch(|prefs| prefs.apply_keep_awake_mode(mode))?;
        self.show_toast(match mode {
            "10m" => "已开启定时唤醒（10 分钟）",
            "30m" => "已开启定时唤醒（30 分钟）",
            "1h" => "已开启定时唤醒（1 小时）",
            _ => "已关闭定时保持唤醒",
        })
    }

    pub(crate) fn apply_keep_awake_state(&mut self, mode: &str) -> Result<()> {
        let Some(duration) = keep_awake_duration(mode) else {
            self.keep_awake_guard = None;
            self.keep_awake_until = None;
            let _ = self.label(
                "KeepAwakeCaption",
                "定时阻止电脑进入睡眠状态，确保设置时长内可随时远程访问",
            );
            return Ok(());
        };
        match rc_win32core::PowerRequest::begin("RabbitControl 定时保持系统唤醒", false) {
            Ok(guard) => {
                self.keep_awake_guard = Some(guard);
                self.keep_awake_until = Some(std::time::Instant::now() + duration);
                let label = match mode {
                    "10m" => "10 分钟",
                    "30m" => "30 分钟",
                    _ => "1 小时",
                };
                let _ = self.label(
                    "KeepAwakeCaption",
                    &format!("保持唤醒已生效（{label}）：当前期间阻止本机进入睡眠"),
                );
            }
            Err(err) => {
                self.keep_awake_guard = None;
                self.keep_awake_until = None;
                let _ = self.label("KeepAwakeCaption", &format!("申请系统保持唤醒失败：{err}"));
            }
        }
        Ok(())
    }

    pub(crate) fn tick_keep_awake(&mut self) -> Result<()> {
        let expired = self
            .keep_awake_until
            .is_some_and(|due| std::time::Instant::now() >= due);
        if !expired {
            return Ok(());
        }
        self.keep_awake_guard = None;
        self.keep_awake_until = None;
        self.save_prefs_patch(|prefs| prefs.apply_keep_awake_mode("never"))?;
        let _ = self.set_combo_index("KeepAwakeBox", 0);
        let _ = self.label(
            "KeepAwakeCaption",
            "定时保持唤醒已到期，已恢复系统默认电源策略",
        );
        Ok(())
    }

    pub(crate) fn on_close_window_policy_changed(&mut self) -> Result<()> {
        let Some(idx) = self.combo_index("CloseWindowBox") else {
            return Ok(());
        };
        let hide_to_tray = idx == 0;
        if self.prefs.lock().unwrap().close_to_tray == hide_to_tray {
            return Ok(());
        }
        self.save_prefs_patch(|prefs| {
            prefs.close_to_tray = hide_to_tray;
            Ok(())
        })?;
        crate::ui::shell::set_close_to_tray(hide_to_tray);
        self.show_toast(if hide_to_tray {
            "关闭主窗口时将隐藏到系统托盘"
        } else {
            "关闭主窗口时将完全退出应用"
        })
    }

    pub(crate) fn on_choose_file_transfer_dir(&mut self) -> Result<()> {
        let Some(folder) = crate::ui::dialogs::pick_folder() else {
            return Ok(());
        };
        self.apply_file_transfer_dir_setting(Some(folder))
    }

    pub(crate) fn on_reset_file_transfer_dir(&mut self) -> Result<()> {
        self.apply_file_transfer_dir_setting(None)
    }

    fn apply_file_transfer_dir_setting(&mut self, raw: Option<String>) -> Result<()> {
        let resolved = {
            let mut prefs = self.prefs.lock().unwrap();
            let resolved = match prefs.apply_file_transfer_dir(raw) {
                Ok(dir) => dir,
                Err(err) => {
                    drop(prefs);
                    return self.show_toast(&format!("设置文件目录失败：{err}"));
                }
            };
            if let Err(err) = save_default_prefs_locked(&prefs) {
                drop(prefs);
                return self.show_toast(&format!("保存设置失败：{err}"));
            }
            resolved
        };
        notify_agent_reload_prefs();
        if !self.proxy_mode {
            self.host_rt.set_file_transfer_dir(Some(resolved.clone()));
        }
        let text = resolved.display().to_string();
        let _ = self.label("FileTransferDirCaption", &text);
        self.show_toast("已更新文件传输存储目录")
    }

    pub(crate) fn on_default_conn_mode_changed(&mut self) -> Result<()> {
        let Some(idx) = self.combo_index("DefaultConnModeBox") else {
            return Ok(());
        };
        let (mode, mode_str) = match idx {
            1 => (ConnectionMode::P2pOnly, "p2p_only"),
            2 => (ConnectionMode::TcpRelay, "tcp_relay"),
            _ => (ConnectionMode::Auto, "auto"),
        };
        if self.prefs.lock().unwrap().connection_mode == mode {
            return Ok(());
        }
        self.save_prefs_patch(|prefs| {
            prefs.apply_stream_patch(StreamPrefsPatch {
                connection_mode: Some(mode_str.to_string()),
                ..Default::default()
            })
        })?;
        self.show_toast("已保存默认连接模式")
    }

    pub(crate) fn on_upnp_toggled(&mut self, on: bool) -> Result<()> {
        if self.prefs.lock().unwrap().upnp_enabled == on {
            return Ok(());
        }
        self.save_prefs_patch(|prefs| {
            prefs.upnp_enabled = on;
            Ok(())
        })?;
        // 独立回退模式下同步热切换本进程信令的 UPnP 映射（代理模式由 ReloadPrefs 通知后台代理处理）
        if !self.proxy_mode {
            self.runtime.set_upnp_enabled(on);
        }
        self.render_upnp_status()?;
        self.show_toast(if on {
            "已启用 UPnP / NAT-PMP 自动端口映射"
        } else {
            "已关闭 UPnP / NAT-PMP 自动端口映射"
        })
    }

    /// 刷新网络设置页的 UPnP / PCP v2 / NAT-PMP 实时映射状态文案（代理与独立模式统一口径）。
    pub(crate) fn render_upnp_status(&self) -> Result<()> {
        let enabled = self.prefs.lock().unwrap().upnp_enabled;
        let status = if self.proxy_mode {
            self.proxy_view.snapshot.upnp_status.clone()
        } else {
            self.runtime.upnp_status()
        };
        let caption = format_upnp_status_caption(enabled, status.as_ref());
        let _ = self.label("UpnpStatusCaption", &caption);
        Ok(())
    }

    pub(crate) fn on_update_mirror_save(&mut self) -> Result<()> {
        let raw = self
            .find_opt::<TextBox>("UpdateMirrorUrlBox")
            .and_then(|b| b.Text().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let saved = {
            let mut prefs = self.prefs.lock().unwrap();
            match prefs.apply_update_mirror_url(&raw) {
                Ok(()) => {
                    save_default_prefs_locked(&prefs).map(|_| prefs.update_mirror_url.clone())
                }
                Err(err) => Err(err),
            }
        };
        match saved {
            Ok(clean) => {
                notify_agent_reload_prefs();
                if let Some(box_) = self.find_opt::<TextBox>("UpdateMirrorUrlBox") {
                    let _ = box_.SetText(HSTRING::from(clean.as_str()));
                }
                let hint = if clean.is_empty() {
                    "已恢复直连 GitHub 官方源"
                } else {
                    "已保存更新加速镜像前缀"
                };
                self.label("UpdateMirrorStatus", hint)?;
                self.show_toast(hint)
            }
            Err(err) => {
                self.label("UpdateMirrorStatus", &err)?;
                self.show_toast(&err)
            }
        }
    }
}

/// 在跨进程文件锁保护下原子落盘默认 `prefs.json`（与 `rc-host-agent` 串行化 RMW，防止丢更新）。
pub(crate) fn save_default_prefs_locked(prefs: &AppPrefs) -> std::result::Result<(), String> {
    let path = app_prefs::default_prefs_path();
    let _file_lock =
        rc_client_core::config_paths::acquire_file_lock(&path, Duration::from_millis(500));
    app_prefs::save_to_path(&path, prefs)
}

/// 在跨进程文件锁保护下执行「读最新磁盘 → 校验/局部变更 → 原子落盘」RMW，避免覆盖 `rc-host-agent` 并发写入的字段；
/// 仅在校验与落盘均成功后返回最新完整 `AppPrefs` 供调用方回写内存。
pub(crate) fn update_default_prefs_locked_checked(
    fallback: &AppPrefs,
    apply: impl FnOnce(&mut AppPrefs) -> std::result::Result<(), String>,
) -> std::result::Result<AppPrefs, String> {
    let path = app_prefs::default_prefs_path();
    let _file_lock =
        rc_client_core::config_paths::acquire_file_lock(&path, Duration::from_millis(500))
            .ok_or_else(|| "写入设置失败：获取 prefs.json 跨进程锁超时".to_string())?;
    let mut merged = if path.exists() {
        app_prefs::load_from_path(&path)
    } else {
        fallback.clone()
    };
    apply(&mut merged).map_err(|err| format!("保存设置失败：{err}"))?;
    app_prefs::save_to_path(&path, &merged).map_err(|err| format!("写入设置失败：{err}"))?;
    Ok(merged)
}

/// 在跨进程文件锁保护下执行无校验失败路径的「读最新磁盘 → 局部变更 → 原子落盘」RMW。
pub(crate) fn update_default_prefs_locked(
    fallback: &AppPrefs,
    mutate: impl FnOnce(&mut AppPrefs),
) -> std::result::Result<AppPrefs, String> {
    update_default_prefs_locked_checked(fallback, |prefs| {
        mutate(prefs);
        Ok(())
    })
}

/// 将 UPnP / PCP v2 / NAT-PMP 实时状态快照格式化为设置页展示文案（对齐 macOS `settings-upnp.js`）。
pub(crate) fn format_upnp_status_caption(
    enabled: bool,
    status: Option<&rc_client_core::upnp::UpnpStatus>,
) -> String {
    use rc_client_core::upnp::UpnpStatus;
    if !enabled {
        return "状态：未开启".to_string();
    }
    match status {
        None => "状态：等待信令连接…".to_string(),
        Some(UpnpStatus::Disabled) => "状态：未开启".to_string(),
        Some(UpnpStatus::Discovering) => "状态：正在探测路由器…".to_string(),
        Some(UpnpStatus::Mapped {
            external_addr,
            protocol,
        }) => {
            let proto_label = match protocol.as_str() {
                "upnp_igd_v2" => "UPnP v2",
                "upnp_igd_v1" => "UPnP v1",
                "pcp_v2" => "PCP v2",
                "nat_pmp" => "NAT-PMP",
                other if !other.is_empty() => other,
                _ => "自动映射",
            };
            format!("状态：已映射 {external_addr}（{proto_label}）")
        }
        Some(UpnpStatus::Unavailable { reason }) => {
            let trimmed = reason.trim();
            if trimmed.is_empty() {
                "状态：路由器不支持或处于多层 NAT".to_string()
            } else {
                format!("状态：路由器不支持或处于多层 NAT（{trimmed}）")
            }
        }
    }
}

/// 将 `keep_awake_mode` 枚举值转换为持续时长，`never` 返回 `None`。
fn keep_awake_duration(mode: &str) -> Option<std::time::Duration> {
    match mode {
        "10m" => Some(std::time::Duration::from_secs(10 * 60)),
        "30m" => Some(std::time::Duration::from_secs(30 * 60)),
        "1h" => Some(std::time::Duration::from_secs(60 * 60)),
        _ => None,
    }
}

/// 后台安装工作线程：下载官方包 + SHA-256 & Authenticode 校验 + 优先走 `rc-daemon` 免 UAC（便携态 UAC 委托 `rc-daemon vdd-install`）。
fn run_vdd_install_worker(
    op_gen: u64,
    cancel: &AtomicBool,
    events: &Events,
) -> std::result::Result<VddOpOutcome, String> {
    if !rc_vdd_win::installer::is_trusted_vdd_download_url(
        rc_vdd_win::installer::PARSEC_VDD_OFFICIAL_SETUP_URL,
    ) {
        return Err("官方驱动下载地址校验失败".to_string());
    }
    let mut progress_cb = |cur: u64, total: u64| {
        let msg = if let Some(raw_pct) = cur.saturating_mul(100).checked_div(total) {
            let pct = raw_pct.min(100);
            format!(
                "正在下载官方虚拟显示器驱动：{} / {}（{pct}%）",
                rc_appcore::updater::format_bytes(cur),
                rc_appcore::updater::format_bytes(total),
            )
        } else {
            format!(
                "正在下载官方虚拟显示器驱动：{}…",
                rc_appcore::updater::format_bytes(cur)
            )
        };
        events.send(Event::VddOpProgress(op_gen, msg, true));
    };

    let downloaded = rc_appcore::updater::download_verified_vdd_installer(
        rc_vdd_win::installer::PARSEC_VDD_OFFICIAL_SETUP_URL,
        rc_vdd_win::installer::PARSEC_VDD_045_SHA256,
        rc_vdd_win::installer::MAX_VDD_INSTALLER_BYTES,
        cancel,
        &mut progress_cb,
    )?;

    struct CleanupFile(std::path::PathBuf);
    impl Drop for CleanupFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _cleanup = CleanupFile(downloaded.clone());

    if cancel.load(Ordering::Acquire) {
        return Err("已取消下载".to_string());
    }

    events.send(Event::VddOpProgress(
        op_gen,
        "校验通过（SHA-256 + 官方签名），正在安装虚拟显示器驱动…".to_string(),
        false,
    ));

    let outcome = match rc_appcore::daemon_ipc::vdd_install_driver(&downloaded) {
        Some(Ok(res)) => Ok(VddOpOutcome {
            reboot_required: res.reboot_required,
            detail: res.detail,
        }),
        Some(Err(err)) => Err(err),
        None => {
            events.send(Event::VddOpProgress(
                op_gen,
                "未运行后台服务，正在请求管理员权限安装虚拟显示器驱动…".to_string(),
                false,
            ));
            match rc_vdd_win::installer::run_elevated_daemon_subcommand(
                "vdd-install",
                Some(&downloaded),
                Duration::from_secs(65),
            )? {
                0 => Ok(VddOpOutcome {
                    reboot_required: false,
                    detail: None,
                }),
                code => Err(format!("驱动安装程序异常退出（退出码 {code}）")),
            }
        }
    };
    rc_vdd_win::invalidate_status_cache();
    outcome
}

/// 后台卸载工作线程：跨进程救援窗口并关闭虚拟屏句柄 + 优先走 `rc-daemon` 免 UAC（便携态 UAC 委托 `rc-daemon vdd-uninstall`）。
fn run_vdd_uninstall_worker(
    op_gen: u64,
    events: &Events,
) -> std::result::Result<VddOpOutcome, String> {
    // 1. 先通知后台被控代理无锁快路径把虚拟屏窗口救回主屏并释放代理侧驱动句柄；同时在本地进程兜底执行一次
    let _ = rc_appcore::agent_ipc::call(
        &rc_appcore::agent_ipc::Request::RescueAndCloseVirtualDisplays,
        10_000,
    );
    let _ = rc_platform_win::rescue_all_windows_to_main();
    rc_vdd_win::force_release_local_driver();

    events.send(Event::VddOpProgress(
        op_gen,
        "正在移除 Parsec VDD 虚拟显示器驱动与设备节点…".to_string(),
        false,
    ));

    let outcome = match rc_appcore::daemon_ipc::vdd_uninstall_driver() {
        Some(Ok(res)) => Ok(VddOpOutcome {
            reboot_required: res.reboot_required,
            detail: res.detail,
        }),
        Some(Err(err)) => Err(err),
        None => {
            events.send(Event::VddOpProgress(
                op_gen,
                "未运行后台服务，正在请求管理员权限卸载虚拟显示器驱动…".to_string(),
                false,
            ));
            match rc_vdd_win::installer::run_elevated_daemon_subcommand(
                "vdd-uninstall",
                None,
                Duration::from_secs(65),
            )? {
                0 => Ok(VddOpOutcome {
                    reboot_required: false,
                    detail: None,
                }),
                3010 => Ok(VddOpOutcome {
                    reboot_required: true,
                    detail: Some("虚拟显示器驱动已卸载，重启电脑后完全生效".to_string()),
                }),
                code => Err(format!("驱动卸载程序异常退出（退出码 {code}）")),
            }
        }
    };
    rc_vdd_win::invalidate_status_cache();
    outcome
}

/// 异步通知后台托管代理热重载偏好文件（无代理或超时时静默忽略）。
pub(crate) fn notify_agent_reload_prefs() {
    std::thread::spawn(|| {
        let _ = rc_appcore::agent_ipc::call(&rc_appcore::agent_ipc::Request::ReloadPrefs, 800);
    });
}

/// 异步通知后台代理重载偏好，并按需将 7 字段白名单与 `host_enabled` 同步至守护服务（纳管态）。
fn notify_agent_and_daemon_prefs(prefs: AppPrefs) {
    notify_agent_reload_prefs();
    let host_enabled = rc_appcore::agent_state::AgentState::load().host_enabled;
    crate::biz::daemon_auth::sync_prefs_to_daemon_async(prefs, host_enabled);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cert(expires_at_unix_sec: u64) -> DeviceCertMetadata {
        DeviceCertMetadata {
            serial_hex: "0123abcd".to_string(),
            user_id: "u".to_string(),
            device_id: "419450905".to_string(),
            expires_at_unix_sec,
            fingerprint_sha256: String::new(),
            issued_at_unix_sec: 0,
        }
    }

    #[test]
    fn cert_status_distinguishes_valid_expired_and_missing() {
        let now = 1_000_000;
        assert_eq!(cert_status_text(None, now), "未签发（请先登录）");
        assert_eq!(
            cert_status_text(Some(&cert(now + 86_400 * 12 + 5)), now),
            "mTLS 设备证书有效 · 还有 12 天到期 · 序列号 0123abcd"
        );
        assert_eq!(
            cert_status_text(Some(&cert(now)), now),
            "mTLS 设备证书已过期，请点击右侧立即续签设备证书"
        );
        assert_eq!(
            cert_status_text(Some(&cert(now - 1)), now),
            "mTLS 设备证书已过期，请点击右侧立即续签设备证书"
        );
    }

    #[test]
    fn wol_caption_names_the_nic_whether_on_or_off() {
        // 没开：网卡地址照样上报了，要如实说，但不能说成「已允许」
        let off = wol_caption(false, Some("aa:bb:cc:dd:ee:ff"));
        assert!(
            off.contains("已随设备信息上报") && off.contains("aa:bb:cc:dd:ee:ff"),
            "{off}"
        );
        assert!(off.contains("开启后"), "{off}");
        assert!(!off.contains("已允许"), "没开不能说成已允许：{off}");
        // 开了：说清唤醒的是哪块网卡
        let on = wol_caption(true, Some("aa:bb:cc:dd:ee:ff"));
        assert!(
            on.contains("已允许") && on.contains("aa:bb:cc:dd:ee:ff"),
            "{on}"
        );
        assert!(!on.contains("开启后"), "{on}");
        // 找不到网卡：开没开都要直说
        assert!(wol_caption(false, None).contains("没有找到"));
        assert!(
            wol_caption(true, None).contains("没有找到"),
            "开了但找不到网卡要直说"
        );
        for text in [
            wol_caption(false, Some("aa:bb:cc:dd:ee:ff")),
            wol_caption(false, None),
            wol_caption(true, Some("aa:bb:cc:dd:ee:ff")),
            wol_caption(true, None),
        ] {
            assert!(text.contains("WoL"), "前提条件每句话都要带：{text}");
        }
    }

    #[test]
    fn keep_awake_duration_maps_known_modes() {
        assert_eq!(keep_awake_duration("never"), None);
        assert_eq!(keep_awake_duration("unknown"), None);
        assert_eq!(
            keep_awake_duration("10m"),
            Some(std::time::Duration::from_secs(600))
        );
        assert_eq!(
            keep_awake_duration("30m"),
            Some(std::time::Duration::from_secs(1800))
        );
        assert_eq!(
            keep_awake_duration("1h"),
            Some(std::time::Duration::from_secs(3600))
        );
    }

    #[test]
    fn format_upnp_status_caption_covers_all_states() {
        use rc_client_core::upnp::UpnpStatus;

        assert_eq!(format_upnp_status_caption(false, None), "状态：未开启");
        assert_eq!(
            format_upnp_status_caption(true, None),
            "状态：等待信令连接…"
        );
        assert_eq!(
            format_upnp_status_caption(true, Some(&UpnpStatus::Discovering)),
            "状态：正在探测路由器…"
        );
        assert_eq!(
            format_upnp_status_caption(
                true,
                Some(&UpnpStatus::Mapped {
                    external_addr: "203.0.113.5:51820".to_string(),
                    protocol: "upnp_igd_v2".to_string(),
                })
            ),
            "状态：已映射 203.0.113.5:51820（UPnP v2）"
        );
        assert!(format_upnp_status_caption(
            true,
            Some(&UpnpStatus::Unavailable {
                reason: "CGNAT".to_string(),
            })
        )
        .contains("CGNAT"));
    }
}
