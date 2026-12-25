//! 登录 / 恢复 / 登出 / 服务器设置。

use super::super::{actions::*, App, WithContext};
use windows::core::{Interface, Result};

use std::thread;

use crate::biz::auth::AccountSession;
use crate::ui::widgets;
use rc_client_core::server_config;
use rc_client_core::server_config::ServerStatusSnapshot;
use windows::UI::Xaml::Controls::Primitives::ToggleButton;
use windows::UI::Xaml::Controls::{PasswordBox, TextBox};
use windows::UI::Xaml::Shapes::{Ellipse, Shape};

/// 给界面操作的错误补上「是哪一步」（见 [`WithContext`]）。
pub(crate) fn ctx<T>(what: &str, result: windows::core::Result<T>) -> windows::core::Result<T> {
    result.ctx(|| what.to_string())
}

use crate::biz::{auth, settings};

impl App {
    /// 处理认证结果：若服务端要求修改初始密码，先进入门禁 2b 强制改密页，否则进入主界面。
    pub(crate) fn complete_auth_gate(&mut self, account: AccountSession) -> Result<()> {
        if account.must_change_password {
            self.show_gate_password_change()?;
            return Ok(());
        }
        self.open_main(&account)
    }

    pub(crate) fn start_login(&mut self) -> Result<()> {
        if self.logged_in {
            return Ok(());
        }
        if !self.auth.server_config().is_configured() {
            return self.label("LoginError", "请先点击「修改服务器」连接并保存服务器地址。");
        }
        let email = self.find::<TextBox>("Email")?.Text()?.to_string();
        let email = email.trim().to_string();
        if !email
            .split_once('@')
            .is_some_and(|(name, host)| !name.is_empty() && !host.is_empty())
        {
            return self.label("LoginError", "请输入有效的账号邮箱。");
        }
        let password = self
            .find::<PasswordBox>("Password")?
            .Password()?
            .to_string();
        if password.is_empty() {
            return self.label("LoginError", "请输入密码。");
        }
        self.set_busy(true)?;
        self.label("LoginError", "正在登录…")?;
        let manager = self.auth.manager();
        let server_path = self.auth.server_path();
        let proxy_mode = self.proxy_mode;
        let events = self.sender();
        thread::spawn(move || {
            events.send(Event::LoginFinished(auth::login(
                &manager,
                &server_path,
                &email,
                &password,
                proxy_mode,
            )));
        });
        Ok(())
    }

    /// 门禁 2：切换登录 / 注册选项卡并清理错误文案。
    pub(crate) fn set_gate_auth_mode(&mut self, register: bool) -> Result<()> {
        let register = register && self.gate_allow_registration;
        self.gate_register_mode = register;
        if let Some(tab_login) = self.find_opt::<ToggleButton>("GateTabLogin") {
            set_checked(&tab_login, !register)?;
        }
        if let Some(tab_reg) = self.find_opt::<ToggleButton>("GateTabRegister") {
            set_checked(&tab_reg, register)?;
        }
        self.set_visible("GateLoginForm", !register)?;
        self.set_visible("GateRegForm", register)?;
        self.label("LoginError", "")?;
        self.label("RegError", "")
    }

    /// 门禁 2：根据服务端注册策略更新注册入口与停用提示。
    pub(crate) fn sync_gate_registration(&mut self, allow: bool) -> Result<()> {
        self.gate_allow_registration = allow;
        self.set_visible("GateTabRegister", allow)?;
        self.set_visible("GateRegDisabledNotice", !allow)?;
        if !allow && self.gate_register_mode {
            self.set_gate_auth_mode(false)?;
        }
        Ok(())
    }

    /// 门禁 2：异步拉取服务端注册策略（仅在未登录门禁页面生效）。
    pub(crate) fn refresh_auth_config_async(&self) {
        if !self.auth.server_config().is_configured() {
            return;
        }
        let manager = self.auth.manager();
        let events = self.sender();
        thread::spawn(move || {
            events.send(Event::AuthConfigFetched(auth::fetch_allow_registration(
                &manager,
            )));
        });
    }

    /// 门禁 2：提交自助注册。
    pub(crate) fn start_register(&mut self) -> Result<()> {
        if self.logged_in {
            return Ok(());
        }
        if !self.auth.server_config().is_configured() {
            return self.label("RegError", "请先配置并锚定服务器地址。");
        }
        let email = self.find::<TextBox>("RegEmail")?.Text()?.to_string();
        let email = email.trim().to_string();
        if !email
            .split_once('@')
            .is_some_and(|(name, host)| !name.is_empty() && !host.is_empty())
        {
            return self.label("RegError", "请输入有效的注册邮箱。");
        }
        let display_name = self.find::<TextBox>("RegName")?.Text()?.to_string();
        let password = self
            .find::<PasswordBox>("RegPassword")?
            .Password()?
            .to_string();
        let confirm = self
            .find::<PasswordBox>("RegConfirm")?
            .Password()?
            .to_string();
        if password.len() < 8 {
            return self.label("RegError", "密码长度至少需要 8 位字符。");
        }
        if password != confirm {
            return self.label("RegError", "两次输入的密码不一致。");
        }
        self.set_busy(true)?;
        self.label("RegError", "注册中…")?;
        let manager = self.auth.manager();
        let server_path = self.auth.server_path();
        let proxy_mode = self.proxy_mode;
        let events = self.sender();
        thread::spawn(move || {
            let name = if display_name.trim().is_empty() {
                None
            } else {
                Some(display_name.as_str())
            };
            events.send(Event::RegisterFinished(auth::register(
                &manager,
                &server_path,
                &email,
                name,
                &password,
                proxy_mode,
            )));
        });
        Ok(())
    }

    /// 门禁 2b：展示强制修改初始密码页。
    pub(crate) fn show_gate_password_change(&mut self) -> Result<()> {
        self.set_visible("StartupView", false)?;
        self.set_visible("LoginView", false)?;
        self.set_visible("ServerSettingsView", false)?;
        self.set_visible("PasswordChangeView", true)?;
        for id in ["GateCpCurrent", "GateCpNew", "GateCpConfirm"] {
            if let Some(box_) = self.find_opt::<PasswordBox>(id) {
                box_.SetPassword("")?;
            }
        }
        self.label("GateCpError", "")
    }

    /// 门禁 2b：提交强制修改初始密码并完成设备绑定。
    pub(crate) fn start_forced_password_change(&mut self) -> Result<()> {
        let current = self
            .find::<PasswordBox>("GateCpCurrent")?
            .Password()?
            .to_string();
        let next = self
            .find::<PasswordBox>("GateCpNew")?
            .Password()?
            .to_string();
        let confirm = self
            .find::<PasswordBox>("GateCpConfirm")?
            .Password()?
            .to_string();
        if current.is_empty() || next.is_empty() {
            return self.label("GateCpError", "请填写当前密码与新密码。");
        }
        if next.len() < 8 {
            return self.label("GateCpError", "新密码至少需要 8 位字符。");
        }
        if next != confirm {
            return self.label("GateCpError", "两次输入的新密码不一致。");
        }
        self.set_busy(true)?;
        self.label("GateCpError", "正在提交修改…")?;
        let manager = self.auth.manager();
        let server_path = self.auth.server_path();
        let proxy_mode = self.proxy_mode;
        let events = self.sender();
        thread::spawn(move || {
            events.send(Event::ForcePasswordChanged(
                auth::complete_forced_password_change(
                    &manager,
                    &server_path,
                    &current,
                    &next,
                    proxy_mode,
                ),
            ));
        });
        Ok(())
    }

    pub(crate) fn do_logout(&mut self) -> Result<()> {
        self.invalidate_in_flight_devices_refresh();
        self.devices_refreshing = false;
        self.stop_agent_sync();
        self.auth.stop_maintainer();
        if !self.proxy_mode {
            self.stop_host_for_logout();
            self.runtime.stop();
        }
        self.set_busy(true)?;
        let manager = self.auth.manager();
        let proxy_mode = self.proxy_mode;
        let events = self.sender();
        thread::spawn(move || {
            events.send(Event::LogoutFinished(auth::logout(&manager, proxy_mode)));
        });
        Ok(())
    }

    pub(crate) fn open_main(&mut self, account: &AccountSession) -> Result<()> {
        // 登录成功：标题栏放回来（登录浮层隐藏后可见，含右上角的更多 / 账号 / 新版本提醒）
        let _ = self.set_title_bar_visible(true);
        ctx(
            "清空密码框",
            self.find::<PasswordBox>("Password")?.SetPassword(""),
        )?;
        for id in [
            "RegPassword",
            "RegConfirm",
            "GateCpCurrent",
            "GateCpNew",
            "GateCpConfirm",
        ] {
            if let Some(box_) = self.find_opt::<PasswordBox>(id) {
                let _ = box_.SetPassword("");
            }
        }
        ctx("清空登录提示", self.label("LoginError", ""))?;
        self.logged_in = true;
        self.daemon_managed_cached = account.daemon_managed;
        ctx("隐藏改密页", self.set_visible("PasswordChangeView", false))?;
        // 先恢复这个账号的安全锁定状态：后面的回填开关会发出 `Toggled` 回声，
        // 锁定状态下要在「静默窗口」里把它们丢掉，而不是当成有人在改设置
        ctx("恢复安全锁定状态", self.restore_client_lock())?;
        // 用登录响应携带的数据即时渲染首屏，REST 全量随后补齐。
        self.devices = account.devices.clone();
        if let Some(id) = account.device_id.clone() {
            ctx(
                "显示本机设备码",
                self.label("LocalIdText", &server_config::format_device_id(&id)),
            )?;
        }
        crate::ui::title_drag::cancel_for_hwnd(self.hwnd.0);
        ctx("隐藏登录浮层", self.set_visible("LoginOverlay", false))?;
        ctx("显示主界面", self.set_visible("MainShell", true))?;
        ctx("记录 DPI", self.apply_scale())?;
        ctx("载入设置", self.load_prefs_into_ui())?;
        // 信令按保存的门控重建：代理模式下信令与被控常驻后台 rc-host-agent，rc-ui 只做同步与 IPC 转发
        let (allow_remote_assist, upnp_enabled) = {
            let prefs = self.prefs.lock().unwrap();
            (prefs.allow_remote_assist, prefs.upnp_enabled)
        };
        let host_enabled = rc_appcore::agent_state::AgentState::load().host_enabled;
        if self.proxy_mode {
            ctx(
                "同步首帧代理快照",
                self.sync_initial_agent_snapshot_on_open_main(
                    account.initial_agent_snapshot.clone(),
                ),
            )?;
        } else {
            self.sync_standalone_signal_token_hooks();
            let allow_wol = self.prefs.lock().unwrap().allow_wol;
            if let Err(err) = self.runtime.sync_with_full_options(
                allow_remote_assist,
                host_enabled,
                upnp_enabled,
                allow_wol,
            ) {
                ctx(
                    "信令启动失败提示",
                    self.label("AssistError", &format!("信令启动失败：{err}")),
                )?;
            }
            self.reset_standalone_signal_deltas();
            self.sync_standalone_power_capability();
            // 信令换了句柄：被控服务手里的那份跟着换，同时补齐本机设备码至 LAN 发现
            self.sync_host_signal_client();
            self.runtime.set_lan_local_device_id(
                account
                    .device_id
                    .clone()
                    .or_else(|| self.auth.server_config().cached_device_id),
            );
        }
        ctx("渲染设备列表", self.render_devices())?;
        ctx("渲染历史记录", self.render_history())?;
        // 对齐 macOS 默认落点：有可用远端计算机时直达 P1 控制页，否则留在「全部设备」
        let local_id = self.auth.server_config().cached_device_id;
        if let Some(preferred) = super::devices::find_preferred_sidebar_device(
            &self.devices,
            local_id.as_deref(),
            &self.online_override,
        ) {
            let preferred_id = preferred.device_id.clone();
            self.p1_device_id = Some(preferred_id.clone());
            self.sidebar_selected_device = Some(preferred_id);
            self.pending_auto_p1_route = false;
            ctx("切换到首台设备控制页", self.show_page(Page::DeviceDetail))?;
        } else {
            self.pending_auto_p1_route = true;
            ctx("切换到设备页", self.show_page(Page::Devices))?;
        }
        ctx("刷新 P2 局域网地址", self.render_p2_lan_sub())?;
        ctx("刷新设备", self.on_click(Action::RefreshDevices))?;
        self.restart_auth_maintainer();
        // 登录后刷新一次设置页后台服务就绪态文案（反映 Unbound -> BoundSelf 变更）
        self.spawn_autostart_probe();
        // P2「允许他人远程协助」开关反映 prefs.allow_remote_assist；被控服务只要允许被控即常驻启动
        let _ = self.set_switch_on("HostSwitch", allow_remote_assist);
        // 若首帧代理快照因活跃远程协助触发了 auto_lock_on_assist，延长回声静默窗防止 load_prefs/HostSwitch 弹误锁框
        self.extend_lock_echo_window();
        if !self.proxy_mode && host_enabled {
            ctx("启动被控服务", self.start_host_service())?;
        }
        Ok(())
    }

    pub(crate) fn return_to_login(&mut self, message: String) -> Result<()> {
        self.stop_agent_sync();
        self.proxy_view.reset_for_logout();
        self.auth.stop_maintainer();
        if !self.proxy_mode {
            self.stop_host_for_logout();
            self.runtime.stop();
        } else {
            let _ = self.set_visible("HostBanner", false);
            let _ = self.set_visible("HostApprovalOverlay", false);
        }
        self.logged_in = false;
        self.reset_power_ctrl_on_logout();
        self.known_auth_epoch = 0;
        self.password_change_grace_until_tick = None;
        self.daemon_managed_cached = false;
        self.auto_lock_on_start_unlocked_this_session = false;
        self.network_last_probe = None;
        self.standalone_signal_gen = 0;
        self.standalone_signal_revision = 0;
        self.standalone_signal_status_seen = false;
        self.devices.clear();
        self.online_override.clear();
        self.controlled.clear();
        self.assist_refresh_restore_host = false;
        self.reset_standalone_signal_deltas();
        self.invalidate_in_flight_devices_refresh();
        self.signal_online = false;
        self.signal_device_id = None;
        self.devices_refreshing = false;
        self.p1_device_id = None;
        self.p1_banner_expanded = false;
        self.p1_disconnect_busy = false;
        self.p1_wallpaper_key = None;
        self.wol_inflight.clear();
        self.device_info_target = None;
        self.remove_target = None;
        self.more_tools_target = None;
        self.pending_launch_target = None;
        self.pending_auto_p1_route = false;
        self.host_banner_disconnect_seq = 0;
        self.session_switch_reconnect = None;
        self.auto_reconnect_in_flight = false;
        self.reconnect_attempts = 0;
        self.reconnect_target = None;
        self.pending_reconnect_tick = None;
        let _ = self.dismiss_ui_error_banner();
        self.close_terminal_window(false);
        self.reset_tools_state();
        if self.session.is_some() || self.session_host.is_some() {
            let _ = self.stage_close_action(false);
        }
        self.cancel_in_flight_connect();
        self.remote_update.reset_session();
        self.last_connect_target = None;
        self.last_connect_tools_only = false;
        self.keep_awake_guard = None;
        self.keep_awake_until = None;
        self.session_ended_busy_controlled = false;
        self.session_toast_until = None;
        // 锁定状态只在登录期间有意义：回登录页就清掉，关窗也不再被拦
        self.reset_client_lock();
        // 登出 / 切服 / 认证失效：级联清空本机保存的所有被控端系统密码与自动解锁开关
        self.clear_all_device_auto_unlock_and_creds(false);
        let _ = self.close_modal();
        let _ = self.set_title_bar_visible(false);
        self.set_visible("MainShell", false)?;
        crate::ui::title_drag::cancel_for_hwnd(self.hwnd.0);
        self.set_visible("LoginOverlay", true)?;
        self.set_visible("ServerSettingsView", false)?;
        self.set_visible("PasswordChangeView", false)?;
        self.spawn_autostart_probe();
        if !self.auth.server_config().is_configured() {
            self.open_gate_server_view(false)?;
        } else {
            self.show_login_form(&message)?;
            self.refresh_auth_config_async();
        }
        self.set_busy(false)
    }

    /// 露出登录表单、收起启动视图：没有登录态、恢复登录失败、退出登录后回到这里时用。
    pub(crate) fn show_login_form(&mut self, error: &str) -> Result<()> {
        self.set_visible("StartupView", false)?;
        self.set_visible("PasswordChangeView", false)?;
        self.set_visible("ServerSettingsView", false)?;
        // 三点脉冲是循环动画，收起启动视图时停掉
        if let Some(pulse) =
            self.find_opt::<windows::UI::Xaml::Media::Animation::Storyboard>("StartupSpinnerPulse")
        {
            pulse.Stop()?;
        }
        self.set_visible("LoginView", true)?;
        self.set_gate_auth_mode(false)?;
        self.label("LoginError", error)
    }

    /// 打开门禁 1 服务器连接表单（`allow_back` 为假时隐藏返回按钮）。
    pub(crate) fn open_gate_server_view(&mut self, allow_back: bool) -> Result<()> {
        self.set_busy(false)?;
        self.gate_last_probe = None;
        let cfg = self.auth.server_config();
        let (signal_port, relay_port) = settings::effective_ports(&cfg);
        let api_port = if cfg.api_port == 0 {
            server_config::DEFAULT_API_PORT
        } else {
            cfg.api_port
        };
        let host_text = if cfg.server_host.trim().is_empty() {
            String::new()
        } else {
            cfg.server_host.clone()
        };
        let _ = self
            .find::<TextBox>("Origin")?
            .SetText(windows::core::HSTRING::from(host_text));
        let _ = self
            .find::<TextBox>("GateApiPort")?
            .SetText(windows::core::HSTRING::from(api_port.to_string()));
        let _ = self
            .find::<TextBox>("SignalPort")?
            .SetText(windows::core::HSTRING::from(signal_port.to_string()));
        let _ = self
            .find::<TextBox>("RelayPort")?
            .SetText(windows::core::HSTRING::from(relay_port.to_string()));
        self.set_visible("BackToLogin", allow_back)?;
        self.set_visible("GateProbeResult", false)?;
        self.set_visible("GateAdvPanel", self.gate_adv_open)?;
        self.label("SettingsError", "")?;
        self.set_visible("StartupView", false)?;
        self.set_visible("LoginView", false)?;
        self.set_visible("PasswordChangeView", false)?;
        self.set_visible("ServerSettingsView", true)
    }

    /// 使门禁 1 先前的预检结果失效（用户改动了服务器地址或端口后调用）。
    pub(crate) fn invalidate_gate_probe(&mut self) -> Result<()> {
        self.gate_last_probe = None;
        let _ = self.set_visible("GateProbeResult", false);
        self.label("SettingsError", "")
    }

    /// 读取门禁 1 的服务器地址与端口（HTTPS 已强制，不再有开关）。
    fn read_gate_server_inputs(
        &self,
    ) -> std::result::Result<(String, Option<u16>, u16, u16), String> {
        let origin_input = self.text_of("Origin");
        let api_input = self.text_of("GateApiPort");
        let signal_input = self.text_of("SignalPort");
        let relay_input = self.text_of("RelayPort");
        let api_port =
            settings::parse_port(&api_input, server_config::DEFAULT_API_PORT, "API 端口")?;
        let signal_port = settings::parse_port(
            &signal_input,
            server_config::DEFAULT_SIGNAL_PORT,
            "信令端口",
        )?;
        let relay_port =
            settings::parse_port(&relay_input, server_config::DEFAULT_RELAY_PORT, "中继端口")?;
        Ok((origin_input, Some(api_port), signal_port, relay_port))
    }

    /// 门禁 1：点击「检测连接」，预检服务器连通性与 CA 指纹。
    pub(crate) fn start_gate_probe(&mut self) -> Result<()> {
        let (origin_input, api_port, _, _) = match self.read_gate_server_inputs() {
            Ok(v) => v,
            Err(err) => return self.label("SettingsError", &err),
        };
        if origin_input.trim().is_empty() {
            return self.label("SettingsError", "请输入服务器域名或 IP 地址。");
        }
        self.set_busy(true)?;
        self.label("SettingsError", "正在检测服务器连接…")?;
        let events = self.sender();
        thread::spawn(move || {
            events.send(Event::GateProbeFinished(settings::probe_server_only(
                &origin_input,
                api_port,
            )));
        });
        Ok(())
    }

    /// 展示门禁 1 预检结果（状态、延迟、Root CA 指纹与注册策略）。
    pub(crate) fn apply_gate_probe_result(
        &mut self,
        result: std::result::Result<settings::ProbePreview, String>,
    ) -> Result<()> {
        self.set_busy(false)?;
        match result {
            Ok(preview) => {
                self.label("SettingsError", "")?;
                let status_label = if preview.status == "ok" {
                    "连接正常"
                } else {
                    preview.status.as_str()
                };
                self.label("GateProbeBadge", status_label)?;
                let meta = if preview.version.is_empty() {
                    format!("{} ms", preview.latency_ms)
                } else {
                    format!("v{} · {} ms", preview.version, preview.latency_ms)
                };
                self.label("GateProbeMeta", &meta)?;
                let fp = preview
                    .ca_fingerprint_sha256
                    .as_deref()
                    .or(preview.tls_leaf_fingerprint_sha256.as_deref())
                    .unwrap_or("未启用 TLS（明文 HTTP）");
                self.label("GateCaFingerprint", fp)?;
                self.label(
                    "GateProbeReg",
                    if preview.allow_registration {
                        "注册策略：开放自助注册"
                    } else {
                        "注册策略：管理员已关闭自助注册"
                    },
                )?;
                self.gate_last_probe = Some(preview);
                self.set_visible("GateProbeResult", true)
            }
            Err(err) => {
                self.gate_last_probe = None;
                self.set_visible("GateProbeResult", false)?;
                self.label("SettingsError", &err)
            }
        }
    }

    /// 使设置页「网络」面板先前的新服务器指纹预检失效（输入变更或切页时调用）。
    pub(crate) fn invalidate_network_probe(&mut self) -> Result<()> {
        if self.network_last_probe.take().is_some() {
            let _ = self.label("NetworkError", "");
        }
        Ok(())
    }

    /// 展示设置页「网络」面板首次探测新服务器的 Root CA 指纹，等待用户二次确认保存。
    pub(crate) fn apply_network_server_probe_result(
        &mut self,
        result: std::result::Result<settings::ProbePreview, String>,
    ) -> Result<()> {
        self.set_busy(false)?;
        match result {
            Ok(mut preview) => {
                match settings::normalize_ca_fingerprint(preview.ca_fingerprint_sha256.as_deref()) {
                    Some(fp) => {
                        let meta = if preview.version.is_empty() {
                            format!("{} ms", preview.latency_ms)
                        } else {
                            format!("v{} · {} ms", preview.version, preview.latency_ms)
                        };
                        preview.ca_fingerprint_sha256 = Some(fp.clone());
                        self.network_last_probe = Some(preview);
                        self.label(
                        "NetworkError",
                        &format!(
                            "已探测到新服务器（{meta}），Root CA 指纹：{fp}。核对无误后请再次点击「探测并保存」确认保存。"
                        ),
                    )
                    }
                    None => {
                        self.network_last_probe = None;
                        self.label(
                            "NetworkError",
                            "服务器未返回有效的 Root CA 证书指纹，无法信任并保存该服务器。",
                        )
                    }
                }
            }
            Err(err) => {
                self.network_last_probe = None;
                self.label("NetworkError", &err)
            }
        }
    }

    pub(crate) fn save_server_settings(&mut self, from_network_panel: bool) -> Result<()> {
        if from_network_panel {
            let origin_input = self.find::<TextBox>("NetworkOrigin")?.Text()?.to_string();
            let parsed_origin = match settings::parse_origin_with_options(&origin_input, None) {
                Ok(v) => v,
                Err(err) => return self.label("NetworkError", &err),
            };
            let signal_input = self.text_of("NetworkSignalPort");
            let relay_input = self.text_of("NetworkRelayPort");
            let signal_port = match settings::parse_port(
                &signal_input,
                server_config::DEFAULT_SIGNAL_PORT,
                "信令端口",
            ) {
                Ok(port) => port,
                Err(err) => return self.label("NetworkError", &err),
            };
            let relay_port = match settings::parse_port(
                &relay_input,
                server_config::DEFAULT_RELAY_PORT,
                "中继端口",
            ) {
                Ok(port) => port,
                Err(err) => return self.label("NetworkError", &err),
            };
            let current = self.auth.server_config();
            let expected_ca = if current.enabled
                && current.server_host == parsed_origin.host
                && current.api_port == parsed_origin.api_port
                && current.ca_fingerprint_sha256.is_some()
            {
                current.ca_fingerprint_sha256.clone()
            } else {
                self.network_last_probe
                    .as_ref()
                    .filter(|p| p.origin == parsed_origin)
                    .and_then(|p| p.ca_fingerprint_sha256.clone())
            };
            let Some(expected_ca) = expected_ca else {
                // 新服务器或未锚定 CA：先仅探测并展示 Root CA 指纹，由用户核对后二次点击保存（fail-closed）
                self.network_last_probe = None;
                self.set_busy(true)?;
                self.label("NetworkError", "正在探测新服务器并获取 CA 证书指纹…")?;
                let events = self.sender();
                thread::spawn(move || {
                    events.send(Event::NetworkServerProbeFinished(
                        settings::probe_server_only(&origin_input, None),
                    ));
                });
                return Ok(());
            };
            self.set_busy(true)?;
            self.label("NetworkError", "正在连接并校验服务器…")?;
            let manager = self.auth.manager();
            let server_path = self.auth.server_path();
            let proxy_mode = self.proxy_mode;
            let events = self.sender();
            thread::spawn(move || {
                let result = auth::probe_and_save_server_with_options(
                    &manager,
                    &server_path,
                    &origin_input,
                    None,
                    Some(signal_port),
                    Some(relay_port),
                    Some(&expected_ca),
                    proxy_mode,
                )
                .map(|(_, allow_reg)| allow_reg);
                events.send(Event::SaveServerFinished(result));
            });
            return Ok(());
        }

        let (origin_input, api_port, signal_port, relay_port) = match self.read_gate_server_inputs()
        {
            Ok(v) => v,
            Err(err) => return self.label("SettingsError", &err),
        };
        if origin_input.trim().is_empty() {
            return self.label("SettingsError", "请输入服务器域名或 IP 地址。");
        }
        let parsed_origin = match settings::parse_origin_with_options(&origin_input, api_port) {
            Ok(v) => v,
            Err(err) => return self.label("SettingsError", &err),
        };
        let current = self.auth.server_config();
        let expected_ca = self
            .gate_last_probe
            .as_ref()
            .filter(|p| p.origin == parsed_origin)
            .and_then(|p| p.ca_fingerprint_sha256.clone())
            .or_else(|| {
                (current.enabled
                    && current.server_host == parsed_origin.host
                    && current.api_port == parsed_origin.api_port)
                    .then_some(current.ca_fingerprint_sha256)
                    .flatten()
            });

        self.set_busy(true)?;
        self.label("SettingsError", "正在检测并保存服务器…")?;
        let manager = self.auth.manager();
        let server_path = self.auth.server_path();
        let proxy_mode = self.proxy_mode;
        let events = self.sender();
        thread::spawn(move || {
            let result = auth::probe_and_save_server_with_options(
                &manager,
                &server_path,
                &origin_input,
                api_port,
                Some(signal_port),
                Some(relay_port),
                expected_ca.as_deref(),
                proxy_mode,
            )
            .map(|(_, allow_reg)| allow_reg);
            events.send(Event::SaveServerFinished(result));
        });
        Ok(())
    }

    pub(crate) fn update_caption(&self) -> Result<()> {
        let origin = settings::format_origin(&self.auth.server_config());
        self.label("ServerCaption", &origin)
    }

    pub(crate) fn apply_status(
        &mut self,
        snapshot: &ServerStatusSnapshot,
        generation: u64,
    ) -> Result<()> {
        if generation != self.runtime.generation() || !self.logged_in {
            return Ok(());
        }
        if generation != self.standalone_signal_gen {
            self.standalone_signal_gen = generation;
            self.standalone_signal_revision = 0;
            self.standalone_signal_status_seen = false;
        }
        if self.standalone_signal_status_seen && snapshot.revision < self.standalone_signal_revision
        {
            return Ok(());
        }
        self.standalone_signal_status_seen = true;
        self.standalone_signal_revision = snapshot.revision;

        let display_error = snapshot
            .ui_error
            .as_ref()
            .map(rc_appcore::auth_text::ui_error_text)
            .or_else(|| snapshot.error_message.clone());
        let online = snapshot.state == server_config::ServerConnectionState::Connected
            && display_error.is_none()
            && snapshot.device_id.is_some();
        // 要在 `refresh_devices_on_signal` 更新 `signal_online` 之前算：它记的是「上一次」的状态
        let reconnected = online && !self.signal_online;
        let (dot_hex, state_text) = signal_status_line(display_error.as_deref(), online);
        self.label("StatusText", &state_text)?;
        // 错误信息可能很长，状态行只放得下省略后的那截：完整的挂提示里
        self.tooltip("StatusText", &state_text)?;
        if let Some(dot) = self.find_opt::<Ellipse>("StatusDot") {
            let shape: Shape = dot.cast()?;
            shape
                .SetFill(&widgets::solid_brush(dot_hex)?)
                .ctx(|| "设置状态圆点颜色".to_string())?;
        }
        self.refresh_devices_on_signal(online, snapshot.device_id.as_deref())?;
        // 信令重新连上：断线期间网络环境可能变了（换了主网卡），异步刷新远程开机地址（绝不阻塞 UI 线程）
        if reconnected {
            self.runtime.refresh_wol_address_async();
        }
        if let Some(id) = snapshot.device_id.as_deref() {
            self.label("LocalIdText", &server_config::format_device_id(id))?;
            self.runtime.set_lan_local_device_id(Some(id.to_string()));
            if online && self.online_override.get(id) != Some(&true) {
                self.online_override.insert(id.to_string(), true);
                self.render_devices()?;
            }
            if self.auth.server_config().cached_device_id.as_deref() != Some(id) {
                let mut cfg = self.auth.server_config();
                cfg.cached_device_id = Some(id.to_string());
                if let Err(err) = server_config::save_to_path(&self.auth.server_path(), &cfg) {
                    self.label("AssistError", &format!("保存设备码失败：{err}"))?;
                }
                self.auth.manager().update_server_config(cfg);
            }
        }
        Ok(())
    }
}

/// 侧栏页脚的连接状态行：圆点颜色（`#RRGGBB`）与文案。
///
/// 在线 = 品牌绿；出错 = 警示红；还在连 = 灰。文案与 iOS / macOS 的状态行同一口径。
fn signal_status_line(error: Option<&str>, online: bool) -> (&'static str, String) {
    match error {
        Some(message) => ("#C2403A", format!("信令：{message}")),
        None if online => ("#22B573", "信令在线".to_string()),
        None => ("#C2CBD9", "信令连接中…".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::signal_status_line;

    #[test]
    fn status_line_matches_signal_state() {
        assert_eq!(
            signal_status_line(None, true),
            ("#22B573", "信令在线".into())
        );
        assert_eq!(
            signal_status_line(None, false),
            ("#C2CBD9", "信令连接中…".into())
        );
        assert_eq!(
            signal_status_line(Some("token 过期"), false),
            ("#C2403A", "信令：token 过期".into())
        );
    }
}
