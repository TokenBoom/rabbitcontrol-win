//! 主控端远程更新被控端编排（状态机 + 跨平台 Release 校验 + 安全浮层 UI 同步）。
//!
//! 对齐 macOS `commands/updater.rs` 与 core `SessionHandle::{trigger_remote_update, cancel_remote_update}`：
//! - 消费 `SessionUpdate::HostVersion` 与 `SessionUpdate::RemoteUpdateStatus`；
//! - 支持从 Windows 主控端查询并推送 Windows（`.exe`）与 macOS（`.dmg`）被控端的最新 Release；
//! - 全路径遵守 fail-closed 安全门控：客户端锁定态、观看模式、非本人自控会话、`!update_capable`、
//!   不支持的平台/架构、非递增版本号或缺失有效 SHA-256 摘要一律拒绝触发；
//! - 所有网络请求在独立后台线程执行，回投事件严格校验 `(check_gen, attempt_id)` 防 ABA 错配。

use std::collections::HashMap;
use std::thread;
use std::time::{Duration, Instant};

use rc_appcore::updater::{
    fetch_latest_release_for_platform, select_asset_for_platform, UpdateTargetPlatform,
};
use rc_client_core::updater::{
    is_newer_version, is_valid_sha256_hex, ReleaseInfo, RemoteHostVersion, RemoteUpdateRequest,
    UpdateProgress, UpdateStage,
};
use windows::core::Result;
use windows::UI::Xaml::Controls::Primitives::RangeBase;
use windows::UI::Xaml::Controls::{ContentControl, Control, ProgressBar};

use super::super::{actions::Event, App};

/// 按目标平台缓存最新 Release 的有效期（10 分钟，避免频繁切会话轰炸 GitHub API）。
const REMOTE_RELEASE_CACHE_TTL: Duration = Duration::from_secs(10 * 60);

/// 主控端远程更新会话态（按 `connect_attempt_id` 分域隔离，重连/切会话立即重置）。
#[derive(Debug, Default)]
pub(crate) struct RemoteUpdateState {
    /// 当前绑定的会话建连代次（对应 `App::connect_attempt_id`）。
    pub(crate) session_attempt_id: u64,
    /// 当前会话被控端上报的版本与更新能力。
    pub(crate) host_version: Option<RemoteHostVersion>,
    /// 按目标平台缓存的最新 Release（跨会话复用，受 10 分钟 TTL 约束）。
    pub(crate) release_cache: HashMap<UpdateTargetPlatform, (Instant, ReleaseInfo)>,
    /// 后台检查任务单调代次（重置会话或发起新检查时递增，过滤过期回包）。
    pub(crate) check_gen: u64,
    /// 是否有后台 Release 检查在途（单飞防风暴）。
    pub(crate) check_in_flight: bool,
    /// 通过平台、架构、严格升版与有效 SHA-256 校验后的可用更新 Release。
    pub(crate) available_release: Option<ReleaseInfo>,
    /// 最近一次手动检查失败提示。
    pub(crate) last_check_error: Option<String>,
    /// 被控端或控制端中转回报的最新远程更新进度。
    pub(crate) progress: Option<UpdateProgress>,
    /// 上次已弹出轻提示的阶段（抑制同阶段进度百分比刷屏）。
    pub(crate) last_toast_stage: Option<UpdateStage>,
    /// 已向当前会话派发 `trigger_remote_update` 且尚未终结（防双击重入）。
    pub(crate) trigger_sent: bool,
}

impl RemoteUpdateState {
    /// 会话断开、重连或切换目标时清空单会话态，并递增 `check_gen` 作废在途检查。
    pub(crate) fn reset_session(&mut self) {
        self.session_attempt_id = 0;
        self.host_version = None;
        self.check_gen = self.check_gen.wrapping_add(1);
        self.check_in_flight = false;
        self.available_release = None;
        self.last_check_error = None;
        self.progress = None;
        self.last_toast_stage = None;
        self.trigger_sent = false;
    }

    /// 阶段是否处于进行中（禁止重复触发）。
    pub(crate) fn is_update_active(&self) -> bool {
        if self.trigger_sent {
            return true;
        }
        self.progress
            .as_ref()
            .is_some_and(|p| is_stage_in_progress(p.stage))
    }

    /// 阶段是否仍允许用户点击「取消更新」（已进入安装/重启后不可取消）。
    pub(crate) fn is_cancellable(&self) -> bool {
        match self.progress.as_ref().map(|p| p.stage) {
            Some(
                UpdateStage::Checking
                | UpdateStage::Downloading
                | UpdateStage::Relaying
                | UpdateStage::Verifying,
            ) => true,
            Some(
                UpdateStage::Installing
                | UpdateStage::Restarting
                | UpdateStage::Idle
                | UpdateStage::Succeeded
                | UpdateStage::Failed,
            ) => false,
            None => self.trigger_sent,
        }
    }
}

fn is_stage_in_progress(stage: UpdateStage) -> bool {
    matches!(
        stage,
        UpdateStage::Checking
            | UpdateStage::Downloading
            | UpdateStage::Relaying
            | UpdateStage::Verifying
            | UpdateStage::Installing
            | UpdateStage::Restarting
    )
}

/// 校验远端 Release 是否满足针对指定被控端的严格升版与安装包 SHA-256 约束，并构造请求。
pub(crate) fn build_verified_remote_update_request(
    host_ver: &RemoteHostVersion,
    release: &ReleaseInfo,
    mirror_url: String,
) -> std::result::Result<RemoteUpdateRequest, String> {
    if !host_ver.is_owner_session {
        return Err("安全限制：仅同账号本人自控会话允许远程更新被控端".to_string());
    }
    if !host_ver.update_capable {
        return Err("当前被控端运行环境暂不支持自动安装更新".to_string());
    }
    let platform = UpdateTargetPlatform::from_os(&host_ver.os)
        .ok_or_else(|| format!("暂不支持远程自动更新 {} 平台的被控端", host_ver.os))?;
    if !is_newer_version(&release.version, &host_ver.version) {
        return Err(format!("被控端当前已是最新版本（v{}）", host_ver.version));
    }
    let Some(asset) = select_asset_for_platform(release, platform, &host_ver.arch) else {
        return Err(format!(
            "未找到适用于被控端平台与架构（{} / {}）的安装包",
            platform.display_name(),
            host_ver.arch
        ));
    };
    let Some(expected_sha256) = asset.sha256.clone().filter(|sha| is_valid_sha256_hex(sha)) else {
        return Err("目标 Release 缺少有效 SHA-256 校验摘要，已拒绝远程推送".to_string());
    };
    Ok(RemoteUpdateRequest {
        target_version: release.version.clone(),
        download_url: asset.download_url,
        expected_sha256,
        asset_name: asset.name,
        mirror_url,
        relay_fallback_allowed: true,
    })
}

fn format_remote_progress_line(prog: &UpdateProgress) -> String {
    let custom = prog.message.trim();
    match prog.stage {
        UpdateStage::Checking => {
            if custom.is_empty() {
                "正在向被控端发起更新检查…".to_string()
            } else {
                custom.to_string()
            }
        }
        UpdateStage::Downloading => {
            if prog.total_bytes > 0 {
                format!(
                    "被控端正在下载 v{}（{}%，{} / {}）",
                    prog.target_version,
                    prog.progress_pct.min(100),
                    rc_appcore::updater::format_bytes(prog.downloaded_bytes),
                    rc_appcore::updater::format_bytes(prog.total_bytes),
                )
            } else if !custom.is_empty() {
                custom.to_string()
            } else {
                format!("被控端正在下载 v{}…", prog.target_version)
            }
        }
        UpdateStage::Relaying => {
            if !custom.is_empty() {
                format!("{custom}（{}%）", prog.progress_pct.min(100))
            } else {
                format!(
                    "正在经本机中转推送 v{} 安装包（{}%）",
                    prog.target_version,
                    prog.progress_pct.min(100)
                )
            }
        }
        UpdateStage::Verifying => "被控端正在校验安装包完整性与签名…".to_string(),
        UpdateStage::Installing => {
            if custom.is_empty() {
                format!("被控端正在静默安装 v{}…", prog.target_version)
            } else {
                custom.to_string()
            }
        }
        UpdateStage::Restarting => "被控端正在重启以完成更新，即将自动重连…".to_string(),
        UpdateStage::Succeeded => {
            if custom.is_empty() {
                "被控端更新已完成".to_string()
            } else {
                custom.to_string()
            }
        }
        UpdateStage::Failed => {
            let detail = prog
                .error
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| (!custom.is_empty()).then_some(custom))
                .unwrap_or("未知错误");
            format!("远程更新失败：{detail}")
        }
        UpdateStage::Idle => String::new(),
    }
}

impl App {
    /// 收到 `SessionUpdate::HostVersion`：记录当前会话的被控端版本与能力，按需静默检查新版本。
    pub(crate) fn on_remote_host_version(&mut self, hv: RemoteHostVersion) -> Result<()> {
        let attempt_id = self.connect_attempt_id;
        let same_host_ver = self.remote_update.session_attempt_id == attempt_id
            && self.remote_update.host_version.as_ref() == Some(&hv);
        self.remote_update.session_attempt_id = attempt_id;
        self.remote_update.host_version = Some(hv.clone());
        if !same_host_ver {
            self.remote_update.available_release = None;
            self.remote_update.last_check_error = None;
        }

        let watch_only = self.session.as_ref().is_none_or(|s| s.watch_only);
        if hv.is_owner_session
            && hv.update_capable
            && !watch_only
            && !self.client_lock.locked
            && UpdateTargetPlatform::from_os(&hv.os).is_some()
        {
            self.start_remote_host_release_check(false)?;
        }
        self.sync_remote_update_ui()
    }

    /// 收到 `SessionUpdate::RemoteUpdateStatus`：仅本人自控且非观看模式生效，更新进度条并在关键阶段弹轻提示。
    pub(crate) fn on_remote_update_status(&mut self, prog: UpdateProgress) -> Result<()> {
        let allowed = self.session.as_ref().is_some_and(|s| !s.watch_only)
            && self.remote_update.session_attempt_id == self.connect_attempt_id
            && self
                .remote_update
                .host_version
                .as_ref()
                .is_some_and(|hv| hv.is_owner_session);
        if !allowed {
            return Ok(());
        }
        let stage = prog.stage;
        if !is_stage_in_progress(stage) {
            self.remote_update.trigger_sent = false;
        }
        let line = format_remote_progress_line(&prog);
        let stage_changed = self.remote_update.last_toast_stage != Some(stage);
        self.remote_update.progress = Some(prog);
        self.sync_remote_update_ui()?;

        if stage_changed {
            let should_toast = matches!(
                stage,
                UpdateStage::Relaying
                    | UpdateStage::Installing
                    | UpdateStage::Restarting
                    | UpdateStage::Succeeded
                    | UpdateStage::Failed
            );
            if should_toast && !line.is_empty() {
                self.remote_update.last_toast_stage = Some(stage);
                let _ = self.show_session_toast(&line);
            }
        }
        Ok(())
    }

    /// 在后台单飞线程检查被控端平台最新 Release（命中 10 分钟有效缓存时零网络请求）。
    fn start_remote_host_release_check(&mut self, user_initiated: bool) -> Result<()> {
        let Some(hv) = self.remote_update.host_version.clone() else {
            if user_initiated {
                self.show_session_toast("尚未收到被控端版本信息（旧版本暂不支持远程自动更新）")?;
            }
            return Ok(());
        };
        let Some(platform) = UpdateTargetPlatform::from_os(&hv.os) else {
            if user_initiated {
                self.show_session_toast(&format!("暂不支持远程自动更新 {} 平台的被控端", hv.os))?;
            }
            return Ok(());
        };

        // 非手动强刷时优先命中 10 分钟缓存
        if !user_initiated {
            if let Some((fetched_at, cached)) = self.remote_update.release_cache.get(&platform) {
                if fetched_at.elapsed() < REMOTE_RELEASE_CACHE_TTL {
                    let cached = cached.clone();
                    self.apply_remote_release_result(platform, false, Ok(Some(cached)))?;
                    return Ok(());
                }
            }
        }

        if self.remote_update.check_in_flight {
            return Ok(());
        }
        if user_initiated && !self.remote_update.is_update_active() {
            // 手动复查时清理历史终态进度（如旧 Failed），避免旧报错文案遮挡新检查结果
            self.remote_update.progress = None;
            self.remote_update.last_toast_stage = None;
        }
        self.remote_update.check_gen = self.remote_update.check_gen.wrapping_add(1);
        let check_gen = self.remote_update.check_gen;
        let attempt_id = self.connect_attempt_id;
        self.remote_update.check_in_flight = true;
        self.remote_update.last_check_error = None;
        let mirror_url = self.prefs.lock().unwrap().update_mirror_url.clone();
        let events = self.sender();
        if let Err(err) = thread::Builder::new()
            .name("rc-ui-remote-upd-chk".to_string())
            .spawn(move || {
                let result = fetch_latest_release_for_platform(platform, &mirror_url);
                events.send(Event::RemoteHostReleaseChecked {
                    check_gen,
                    attempt_id,
                    platform,
                    user_initiated,
                    result,
                });
            })
        {
            self.remote_update.check_in_flight = false;
            self.remote_update.last_check_error = Some(format!("启动更新检查线程失败：{err}"));
        }
        self.sync_remote_update_ui()
    }

    /// 消费后台线程回投的被控端平台最新 Release 检查结果（严格校验 `(check_gen, attempt_id)` 防 ABA）。
    pub(crate) fn on_remote_host_release_checked(
        &mut self,
        check_gen: u64,
        attempt_id: u64,
        platform: UpdateTargetPlatform,
        user_initiated: bool,
        result: std::result::Result<Option<ReleaseInfo>, String>,
    ) -> Result<()> {
        if check_gen != self.remote_update.check_gen
            || attempt_id != self.connect_attempt_id
            || self.session.is_none()
        {
            return Ok(());
        }
        self.remote_update.check_in_flight = false;
        self.apply_remote_release_result(platform, user_initiated, result)
    }

    fn apply_remote_release_result(
        &mut self,
        platform: UpdateTargetPlatform,
        user_initiated: bool,
        result: std::result::Result<Option<ReleaseInfo>, String>,
    ) -> Result<()> {
        let Some(hv) = self.remote_update.host_version.clone() else {
            return self.sync_remote_update_ui();
        };
        if UpdateTargetPlatform::from_os(&hv.os) != Some(platform) {
            return self.sync_remote_update_ui();
        }
        match result {
            Ok(Some(release)) => {
                // 仅当目标平台与架构存在有效 SHA-256 资产时才写入 10 分钟缓存，避免瞬时校验文件拉取失败污染缓存
                let has_verified_sha = select_asset_for_platform(&release, platform, &hv.arch)
                    .and_then(|a| a.sha256)
                    .is_some_and(|sha| is_valid_sha256_hex(&sha));
                if has_verified_sha {
                    self.remote_update
                        .release_cache
                        .insert(platform, (Instant::now(), release.clone()));
                }
                self.remote_update.last_check_error = None;
                let mirror_url = self.prefs.lock().unwrap().update_mirror_url.clone();
                match build_verified_remote_update_request(&hv, &release, mirror_url) {
                    Ok(_) => {
                        let ver = release.version.clone();
                        self.remote_update.available_release = Some(release);
                        if user_initiated {
                            let _ = self.show_session_toast(&format!(
                                "发现被控端新版本 v{ver}，可点击按钮开始远程更新"
                            ));
                        }
                    }
                    Err(reason) => {
                        self.remote_update.available_release = None;
                        if user_initiated {
                            self.remote_update.last_check_error = Some(reason.clone());
                            let _ = self.show_session_toast(&reason);
                        }
                    }
                }
            }
            Ok(None) => {
                self.remote_update.available_release = None;
                if user_initiated {
                    let msg = format!("当前尚无 {} 发布版本", platform.display_name());
                    self.remote_update.last_check_error = Some(msg.clone());
                    let _ = self.show_session_toast(&msg);
                }
            }
            Err(err) => {
                self.remote_update.available_release = None;
                if user_initiated {
                    self.remote_update.last_check_error = Some(err.clone());
                    let _ = self.show_session_toast(&format!("检查被控端更新失败：{err}"));
                }
            }
        }
        self.sync_remote_update_ui()
    }

    /// 用户点击安全浮层中的远程更新主按钮：「检查更新」或「更新至 vX.Y.Z」。
    pub(crate) fn on_session_remote_update_action(&mut self) -> Result<()> {
        if self.client_lock.locked {
            return self.show_session_toast("客户端处于安全锁定状态，无法执行远程更新");
        }
        let Some(active) = self.session.as_ref() else {
            return self.show_session_toast("当前没有活动的远控会话");
        };
        if !active.handle.is_running() {
            return self.show_session_toast("远控会话已断开，无法发起远程更新");
        }
        if active.watch_only {
            return self.show_session_toast("观看模式下不可触发或取消远程更新");
        }
        if self.remote_update.is_update_active() {
            return Ok(());
        }
        if self.remote_update.session_attempt_id != self.connect_attempt_id {
            return self.show_session_toast("当前会话尚未收到被控端版本信息");
        }
        let Some(hv) = self.remote_update.host_version.clone() else {
            return self.show_session_toast("尚未收到被控端版本信息（旧版本不支持远程自动更新）");
        };
        if !hv.is_owner_session {
            return self.show_session_toast("安全限制：仅同账号本人自控会话允许远程更新被控端");
        }
        if !hv.update_capable {
            return self.show_session_toast("当前被控端运行环境暂不支持自动安装更新");
        }

        // 已有通过校验的可用新版本：用户本次点击即视为显式确认并下发远程更新请求
        if let Some(release) = self.remote_update.available_release.clone() {
            let mirror_url = self.prefs.lock().unwrap().update_mirror_url.clone();
            match build_verified_remote_update_request(&hv, &release, mirror_url) {
                Ok(req) => {
                    let target_ver = req.target_version.clone();
                    self.remote_update.trigger_sent = true;
                    self.remote_update.last_check_error = None;
                    self.remote_update.last_toast_stage = None;
                    self.remote_update.progress = Some(UpdateProgress {
                        stage: UpdateStage::Checking,
                        progress_pct: 0,
                        downloaded_bytes: 0,
                        total_bytes: 0,
                        target_version: target_ver.clone(),
                        message: format!("已发送远程更新指令，目标版本 v{target_ver}…"),
                        need_controller_relay: false,
                        error: None,
                    });
                    active.handle.trigger_remote_update(req);
                    self.sync_remote_update_ui()?;
                    return self
                        .show_session_toast(&format!("已向被控端发起远程更新（v{target_ver}）"));
                }
                Err(err) => {
                    self.remote_update.available_release = None;
                    self.remote_update.last_check_error = Some(err.clone());
                    self.sync_remote_update_ui()?;
                    return self.show_session_toast(&err);
                }
            }
        }

        // 尚未发现可更新版本：手动向 GitHub 查询最新 Release
        self.start_remote_host_release_check(true)
    }

    /// 用户点击「取消更新」按钮：向当前活动会话发送 `cancel_remote_update()`。
    pub(crate) fn on_session_remote_update_cancel(&mut self) -> Result<()> {
        if self.client_lock.locked {
            return self.show_session_toast("客户端处于安全锁定状态，无法取消远程更新");
        }
        let Some(active) = self.session.as_ref() else {
            return Ok(());
        };
        if active.watch_only {
            return self.show_session_toast("观看模式下不可触发或取消远程更新");
        }
        if !self.remote_update.is_cancellable() {
            return Ok(());
        }
        active.handle.cancel_remote_update();
        self.remote_update.trigger_sent = false;
        // 立即收敛本地进度态（避免 Checking/Relaying 取消竞态下被控端空闲无回包导致 UI 永久卡在「更新中…」）；
        // 若被控端已抢先进入不可取消的 Installing，其后续权威 RemoteUpdateStatus(Installing) 会覆盖恢复锁态。
        let was_checking = matches!(
            self.remote_update.progress.as_ref().map(|p| p.stage),
            None | Some(UpdateStage::Checking)
        );
        if was_checking {
            self.remote_update.progress = None;
            self.remote_update.last_toast_stage = None;
        } else {
            let target_ver = self
                .remote_update
                .progress
                .as_ref()
                .map(|p| p.target_version.clone())
                .unwrap_or_default();
            self.remote_update.progress = Some(UpdateProgress {
                stage: UpdateStage::Failed,
                progress_pct: 0,
                downloaded_bytes: 0,
                total_bytes: 0,
                target_version: target_ver,
                message: "已取消远程更新".to_string(),
                need_controller_relay: false,
                error: Some("已取消远程更新".to_string()),
            });
            self.remote_update.last_toast_stage = Some(UpdateStage::Failed);
        }
        self.sync_remote_update_ui()?;
        self.show_session_toast("已发送取消远程更新指令")
    }

    /// 刷新安全状态浮层中的「被控端远程更新」卡片显隐、进度条与按钮文案。
    pub(crate) fn sync_remote_update_ui(&self) -> Result<()> {
        if self.session_host.is_none() {
            return Ok(());
        }
        let Some(active) = self.session.as_ref() else {
            let _ = self.set_visible("SecRemoteUpdateDivider", false);
            let _ = self.set_visible("SecRemoteUpdatePanel", false);
            return Ok(());
        };
        let hv = self
            .remote_update
            .host_version
            .as_ref()
            .filter(|_| self.remote_update.session_attempt_id == self.connect_attempt_id);
        let Some(hv) = hv else {
            let _ = self.set_visible("SecRemoteUpdateDivider", false);
            let _ = self.set_visible("SecRemoteUpdatePanel", false);
            return Ok(());
        };
        // 仅本人自控且非观看模式展示远程更新面板（他人协助或观看模式严格隐藏）
        let show_panel = hv.is_owner_session && !active.watch_only;
        let _ = self.set_visible("SecRemoteUpdateDivider", show_panel);
        let _ = self.set_visible("SecRemoteUpdatePanel", show_panel);
        if !show_panel {
            return Ok(());
        }

        let platform_label = UpdateTargetPlatform::from_os(&hv.os)
            .map(UpdateTargetPlatform::display_name)
            .unwrap_or(hv.os.as_str());
        let ver_badge = format!("v{} · {platform_label}/{}", hv.version, hv.arch);
        let _ = self.label("SecRemoteUpdateVer", &ver_badge);

        let is_active = self.remote_update.is_update_active();
        let is_cancellable = self.remote_update.is_cancellable();
        let supported_os = UpdateTargetPlatform::from_os(&hv.os).is_some();

        let status_text = if let Some(prog) = self.remote_update.progress.as_ref() {
            let line = format_remote_progress_line(prog);
            if line.is_empty() {
                "可远程检查并推送最新安装包".to_string()
            } else {
                line
            }
        } else if self.remote_update.check_in_flight {
            "正在检查被控端最新版本…".to_string()
        } else if !hv.update_capable {
            "当前被控端运行环境暂不支持远程静默安装更新".to_string()
        } else if !supported_os {
            format!("暂不支持远程更新 {} 平台的被控端", hv.os)
        } else if let Some(rel) = self.remote_update.available_release.as_ref() {
            format!("发现新版本 v{}，点击右侧按钮开始远程更新", rel.version)
        } else if let Some(err) = self.remote_update.last_check_error.as_deref() {
            err.to_string()
        } else {
            "被控端版本正常，可点击检查最新更新".to_string()
        };
        let _ = self.label("SecRemoteUpdateStatus", &status_text);

        let show_bar = self.remote_update.progress.as_ref().is_some_and(|p| {
            matches!(
                p.stage,
                UpdateStage::Downloading
                    | UpdateStage::Relaying
                    | UpdateStage::Verifying
                    | UpdateStage::Installing
            )
        });
        let _ = self.set_visible("SecRemoteUpdateBar", show_bar);
        if show_bar {
            if let (Some(bar), Some(prog)) = (
                self.find_opt::<ProgressBar>("SecRemoteUpdateBar"),
                self.remote_update.progress.as_ref(),
            ) {
                let pct = match prog.stage {
                    UpdateStage::Verifying => 95.0,
                    UpdateStage::Installing => 100.0,
                    _ => f64::from(prog.progress_pct.min(100)),
                };
                let _ = RangeBase::from(&bar).SetValue(pct);
            }
        }

        let _ = self.set_visible("SecRemoteUpdateCancelBtn", is_cancellable);
        if let Some(btn) = self.find_opt::<Control>("SecRemoteUpdateBtn") {
            let enabled = hv.update_capable
                && supported_os
                && !is_active
                && !self.remote_update.check_in_flight;
            let _ = btn.SetIsEnabled(enabled);
        }
        if let Some(cc) = self.find_opt::<ContentControl>("SecRemoteUpdateBtn") {
            let label = if is_active {
                "更新中…".to_string()
            } else if self.remote_update.check_in_flight {
                "检查中…".to_string()
            } else if let Some(rel) = self.remote_update.available_release.as_ref() {
                format!("更新至 v{}", rel.version)
            } else {
                "检查更新".to_string()
            };
            if let Ok(text) = windows::Foundation::PropertyValue::CreateString(
                windows::core::HSTRING::from(label.as_str()),
            ) {
                let _ = cc.SetContent(&text);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rc_client_core::updater::ReleaseAsset;

    fn sample_host(
        os: &str,
        arch: &str,
        ver: &str,
        owner: bool,
        capable: bool,
    ) -> RemoteHostVersion {
        RemoteHostVersion {
            version: ver.to_string(),
            os: os.to_string(),
            arch: arch.to_string(),
            update_capable: capable,
            service_installed: true,
            is_owner_session: owner,
        }
    }

    fn sample_release(ver: &str, asset_name: &str, sha: Option<String>) -> ReleaseInfo {
        ReleaseInfo {
            tag: format!("v{ver}"),
            version: ver.to_string(),
            title: format!("v{ver}"),
            html_url: format!("https://github.com/TokenBoom/rabbitcontrol-macos/releases/tag/v{ver}"),
            notes: String::new(),
            published_at: String::new(),
            assets: vec![ReleaseAsset {
                name: asset_name.to_string(),
                download_url: format!(
                    "https://github.com/TokenBoom/rabbitcontrol-macos/releases/download/v{ver}/{asset_name}"
                ),
                size: 12345,
                sha256: sha,
            }],
        }
    }

    #[test]
    fn build_request_enforces_owner_capable_semver_and_sha256() {
        let sha = "a".repeat(64);
        let rel = sample_release(
            "0.2.85",
            "RabbitControl-0.2.85-arm64.dmg",
            Some(sha.clone()),
        );

        // 合法 macOS 被控端升版
        let hv_ok = sample_host("macos", "aarch64", "0.2.84", true, true);
        let req = build_verified_remote_update_request(&hv_ok, &rel, String::new()).unwrap();
        assert_eq!(req.target_version, "0.2.85");
        assert_eq!(req.expected_sha256, sha);
        assert!(req.relay_fallback_allowed);

        // 非本人自控拒绝
        let hv_assist = sample_host("macos", "aarch64", "0.2.84", false, true);
        assert!(build_verified_remote_update_request(&hv_assist, &rel, String::new()).is_err());

        // 不具备自动更新能力拒绝
        let hv_nocap = sample_host("macos", "aarch64", "0.2.84", true, false);
        assert!(build_verified_remote_update_request(&hv_nocap, &rel, String::new()).is_err());

        // 同版本/降级拒绝
        let hv_same = sample_host("macos", "aarch64", "0.2.85", true, true);
        assert!(build_verified_remote_update_request(&hv_same, &rel, String::new()).is_err());

        // 缺少合法 SHA-256 拒绝
        let rel_nosha = sample_release("0.2.85", "RabbitControl-0.2.85-arm64.dmg", None);
        assert!(build_verified_remote_update_request(&hv_ok, &rel_nosha, String::new()).is_err());
    }
}
