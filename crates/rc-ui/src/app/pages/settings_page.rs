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

use super::{super::actions::*, super::App};
use windows::core::Result;

use crate::biz::proxy_cfg;
use crate::biz::settings as biz_settings;
use rc_client_core::app_prefs::{self, AppPrefs, SecurityPrefsPatch};
use rc_client_core::cert_manager::DeviceCertMetadata;
use rc_client_core::proxy::ProxyMode;
use windows::core::{Interface, HSTRING};
use windows::UI::Xaml::Controls::Primitives::{Selector, ToggleButton};
use windows::UI::Xaml::Controls::{ComboBox, PasswordBox, TextBox, ToggleSwitch};

/// 「被控验证方式」下拉：临时验证码。
const VERIFY_MODE_TEMP: i32 = 0;
/// 「被控验证方式」下拉：自定义密码。
const VERIFY_MODE_CUSTOM: i32 = 1;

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

impl App {
    pub(crate) fn apply_settings_tab(&self, index: u8) -> Result<()> {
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
        if index == 1 {
            self.refresh_cert_status()?;
        }
        if index == 2 {
            self.settings_tab_current()?;
        }
        Ok(())
    }

    pub(crate) fn settings_tab_current(&self) -> Result<()> {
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
        if let Some(combo) = self.find_opt::<ComboBox>("QualityBox") {
            let selector: Selector = combo.cast()?;
            selector.SetSelectedIndex(index as i32)?;
        }
        if let Some(toggle) = self.find_opt::<ToggleSwitch>("HudToggle") {
            toggle.SetIsOn(prefs.show_hud)?;
        }
        if let Some(toggle) = self.find_opt::<ToggleSwitch>("RefineToggle") {
            toggle.SetIsOn(prefs.still_refinement_enabled)?;
        }
        if let Some(toggle) = self.find_opt::<ToggleSwitch>("EncryptToggle") {
            toggle.SetIsOn(prefs.default_encrypt_connection)?;
        }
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
        if let Some(toggle) = self.find_opt::<ToggleSwitch>("DebugLogToggle") {
            toggle.SetIsOn(prefs.debug_log_enabled)?;
        }
        self.render_wol_caption()?;
        // 代理：下拉指到已保存的模式，地址只显示不含密码的形式
        if let Some(combo) = self.find_opt::<ComboBox>("ProxyModeBox") {
            let selector: Selector = combo.cast()?;
            selector.SetSelectedIndex(i32::from(proxy_cfg::mode_index(&prefs.proxy)))?;
        }
        if let Some(box_) = self.find_opt::<TextBox>("ProxyUrl") {
            box_.SetText(HSTRING::from(proxy_cfg::display(&prefs.proxy)))?;
        }
        self.sync_proxy_mode_ui()?;
        // 自定义访问密码（留空 = 使用临时码）：后台被控进程接管时沿用同一份偏好
        let custom_password = prefs
            .custom_host_password
            .clone()
            .filter(|password| !password.is_empty());
        self.sync_host_password_box(custom_password.as_deref())?;
        self.show_host_verify_mode(custom_password.is_some())?;
        self.sync_log_settings_ui()?;
        self.refresh_cert_status()
    }

    /// 把「被控验证方式」下拉与随附控件摆成指定模式（下拉在本设备卡片上，自定义密码的编辑在设置页）。
    /// 同时记住为当前模式——载入设置时用，免得下拉的变更事件被当成用户操作。
    fn show_host_verify_mode(&mut self, custom: bool) -> Result<()> {
        self.host_verify_custom = Some(custom);
        if let Some(combo) = self.find_opt::<ComboBox>("HostVerifyMode") {
            let selector: Selector = combo.cast()?;
            selector.SetSelectedIndex(if custom {
                VERIFY_MODE_CUSTOM
            } else {
                VERIFY_MODE_TEMP
            })?;
        }
        self.set_visible("HostVerifyCustomPanel", custom)?;
        self.set_visible("HostRotateCodeButton", !custom)?;
        // 本设备卡片：临时验证码才有「换一个」，自定义密码只有「去设置里改」
        self.set_visible("AssistRotateCode", !custom)?;
        self.set_visible("AssistVerifySettings", custom)?;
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
        if let Err(err) = app_prefs::save_to_path(&app_prefs::default_prefs_path(), &prefs) {
            drop(prefs);
            let _ = self.label("SecurityStatus", &format!("写入安全设置失败：{err}"));
            return Err(err);
        }
        drop(prefs);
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
                .and_then(|_| app_prefs::save_to_path(&app_prefs::default_prefs_path(), &prefs))
        };
        match saved {
            Ok(()) => {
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
        let Some(combo) = self.find_opt::<ComboBox>("ProxyModeBox") else {
            return Ok(proxy_cfg::MODE_NONE);
        };
        let selector: Selector = combo.cast()?;
        Ok(selector.SelectedIndex()?.clamp(0, 2) as u8)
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
        let switched = self.runtime.set_proxy(cfg.clone());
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
        // 信令还没连上时发送会失败：值已经记进客户端，重连后的注册帧会带上，不必报错
        let _ = self.runtime.set_wol_enabled(on);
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

    /// 「被控验证方式」下拉变了：临时验证码 ⇄ 自定义密码。
    pub(crate) fn on_host_verify_mode(&mut self) -> Result<()> {
        let custom = self
            .find_opt::<ComboBox>("HostVerifyMode")
            .and_then(|combo| combo.cast::<Selector>().ok())
            .and_then(|selector| selector.SelectedIndex().ok())
            == Some(VERIFY_MODE_CUSTOM);
        // 载入设置时拨动下拉也会触发本事件：模式和记着的一样就不是用户操作
        if self.host_verify_custom == Some(custom) {
            return Ok(());
        }
        if custom {
            // 选了自定义密码只是把输入框摆出来；密码要点「保存密码」才生效
            return self.show_host_verify_mode(true);
        }
        // 回到临时验证码：清掉自定义密码；被控服务在跑就立刻换一个新的临时码
        let patch = SecurityPrefsPatch {
            clear_custom_host_password: Some(true),
            ..Default::default()
        };
        if self
            .apply_security_patch(patch, "已切换为临时验证码（每次远控结束自动刷新）")
            .is_err()
        {
            return self.show_host_verify_mode(true);
        }
        self.sync_host_password_box(None)?;
        self.show_host_verify_mode(false)?;
        if self.host_rt.handle.is_some() {
            self.host_rt.set_password_mode(None);
            self.refresh_host_code()?;
        }
        self.show_toast("已切换为临时验证码")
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
                "自定义密码不能为空；不想用密码请把验证方式改回临时验证码",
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
        self.host_verify_custom = Some(true);
        self.sync_host_password_box(Some(&password))?;
        if self.host_rt.handle.is_some() {
            self.host_rt.set_password_mode(Some(password.clone()));
            self.refresh_host_code()?;
        }
        Ok(())
    }

    /// 「刷新临时验证码」（本设备卡片与设置页都能点）：被控服务在跑才有的刷；刷完立刻生效。
    pub(crate) fn on_host_rotate_code(&mut self) -> Result<()> {
        if self.host_rt.handle.is_none() {
            return self.show_toast("被控未开启，没有可刷新的临时验证码");
        }
        self.host_rt.set_password_mode(None);
        self.refresh_host_code()?;
        self.show_toast("临时验证码已刷新，旧码立即作废")
    }

    /// 设置页「立即续签」：后台清掉旧证书、重新绑定并签发。
    pub(crate) fn on_cert_renew(&mut self) -> Result<()> {
        if !self.logged_in {
            return self.label("SecurityStatus", "请先登录");
        }
        let manager = self.auth.manager();
        let server_path = self.auth.server_path();
        let events = self.sender();
        self.label("SecurityStatus", "正在续签设备证书…")?;
        std::thread::spawn(move || {
            events.send(Event::CertRenewFinished(
                crate::biz::auth::renew_device_cert(&manager, &server_path),
            ));
        });
        Ok(())
    }

    pub(crate) fn on_cert_renew_finished(
        &mut self,
        result: std::result::Result<String, String>,
    ) -> Result<()> {
        match result {
            Ok(device_id) => {
                // 被控服务留着的是旧证书的 mTLS 束：换成新的，在途会话不受影响
                let accept_mtls_lan = self.prefs.lock().unwrap().default_encrypt_connection;
                if let Err(err) = self
                    .host_rt
                    .refresh_mtls(&self.auth.manager(), accept_mtls_lan)
                {
                    return self.label(
                        "SecurityStatus",
                        &format!("设备证书续签成功，但被控服务更新证书失败：{err}"),
                    );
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
        let mut prefs = self.prefs.lock().unwrap();
        if let Err(err) = apply(&mut prefs) {
            self.label("AssistError", &format!("保存设置失败：{err}"))?;
            return Ok(());
        }
        let path = app_prefs::default_prefs_path();
        if let Err(err) = app_prefs::save_to_path(&path, &prefs) {
            self.label("AssistError", &format!("写入设置失败：{err}"))?;
        }
        Ok(())
    }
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
}
