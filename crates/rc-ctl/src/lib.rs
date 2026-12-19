//! RabbitControl Windows 原生 Agent CLI（`rcctl.exe`）平台桥接层。
//!
//! 全部能力通过 `rc_ctl_core::CtlPlatformHooks` 与 `rc_ctl_core::LocalIpcTransport` 注入核心无头引擎：
//! - 硬件帧保留与回读：`ID3D11Texture2D`（`NV12` / NVDEC `R8+R8G8` 分平面 / `BGRA8` / `RGBA8`）
//!   在 `Renderer::present()` 返回前同步 GPU 拷贝到私有纹理（防解码环覆写与 UAF），按需经 `STAGING` 回读为 `BgraImage`；
//! - 系统凭据库：Windows DPAPI（`CRYPTPROTECT_UI_FORBIDDEN` + `write_volatile` 清零，按用户隔离，零明文落盘）；
//! - 本地 IPC：命名管道（当前用户 SID 独占 SDDL + `FILE_FLAG_FIRST_PIPE_INSTANCE` + `SECURITY_IDENTIFICATION` 防提权）；
//! - 桌面服务协同：复用 `rc-daemon` 与 `rc-host-agent` 命名管道及 `p2p_port_lease`，检测前台 GUI 独占信令并安全返回 `HostSignalOwnedByGui`；
//! - 浏览器监看：排除 Session 0 与 SSH，通过 `ShellExecuteW` 安全拉起一次性 `http://127.0.0.1:<port>/launch/<hex>`。

#![deny(unsafe_code)]
#![deny(missing_docs)]

pub mod browser;
pub mod credman;
pub mod desktop_ipc;
pub mod pipe_ipc;
pub mod readback;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;

use rc_ctl_core::error::CtlError;
use rc_ctl_core::hooks::{
    ConnectGrantRequest, CredentialSlot, CtlPlatformHooks, DeviceSummary, ResolvedConnectTarget,
    RetainedFrame,
};
use rc_decode::DecodedFrame;

pub use pipe_ipc::WinNamedPipeIpc;

/// Windows 平台控制反转钩子实现（IPC/凭据零 `unsafe`，仅 `readback`/`browser`/`desktop_ipc` 含最小 Win32 FFI）。
#[derive(Debug, Default)]
pub struct WinCtlHooks;

impl CtlPlatformHooks for WinCtlHooks {
    fn retain_decoded_frame(&self, frame: &DecodedFrame) -> Result<Arc<dyn RetainedFrame>, String> {
        readback::retain_windows_decoded_frame(frame)
    }

    fn credential_get(
        &self,
        device_key: &str,
        slot: CredentialSlot,
    ) -> Result<Option<String>, CtlError> {
        credman::get_secret(device_key, slot)
    }

    fn credential_set(
        &self,
        device_key: &str,
        slot: CredentialSlot,
        secret: &str,
    ) -> Result<(), CtlError> {
        credman::set_secret(device_key, slot, secret)
    }

    fn credential_delete(&self, device_key: &str, slot: CredentialSlot) -> Result<(), CtlError> {
        credman::delete_secret(device_key, slot)
    }

    fn has_local_gui(&self) -> bool {
        browser::has_local_gui()
    }

    fn open_browser(&self, url: &str) -> Result<(), String> {
        browser::open_viewer_url(url)
    }

    fn list_account_devices(&self) -> Result<Vec<DeviceSummary>, CtlError> {
        desktop_ipc::list_account_devices()
    }

    fn request_connect_grant(
        &self,
        req: &ConnectGrantRequest,
    ) -> Result<Option<ResolvedConnectTarget>, CtlError> {
        desktop_ipc::request_connect_grant(req)
    }

    fn release_p2p_udp_port_lease(&self, _lease_id: u64) {
        // Windows 端通过 `rc_appcore::p2p_port_lease::register_hook()` 由 Core 的 RAII 守卫自动续租与归还。
    }

    fn default_config_dir(&self) -> PathBuf {
        default_windows_cli_dir()
    }

    fn spawn_detached_daemon(&self, config_dir: &Path) -> Result<(), String> {
        spawn_detached_windows_daemon(config_dir)
    }

    fn desktop_service_status(&self) -> serde_json::Value {
        desktop_ipc::desktop_service_status()
    }
}

/// 返回 Windows 默认 CLI 配置目录（`%LOCALAPPDATA%\RabbitControl\cli`，回退用户配置目录）。
#[must_use]
pub fn default_windows_cli_dir() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let p = PathBuf::from(local);
        if !p.as_os_str().is_empty() {
            return p.join("RabbitControl").join("cli");
        }
    }
    rc_client_core::config_paths::user_config_dir().join("cli")
}

fn spawn_detached_windows_daemon(config_dir: &Path) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("无法定位当前 rcctl.exe 可执行文件路径: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.arg("--config-dir")
        .arg(config_dir)
        .arg("daemon")
        .arg("run")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS (0x00000008) | CREATE_NO_WINDOW (0x08000000) | CREATE_NEW_PROCESS_GROUP (0x00000200)
        const DETACHED_FLAGS: u32 = 0x0000_0008 | 0x0800_0000 | 0x0000_0200;
        cmd.creation_flags(DETACHED_FLAGS);
    }
    cmd.spawn()
        .map_err(|e| format!("后台脱离拉起 rcctl daemon 失败: {e}"))?;
    Ok(())
}

/// 运行 Windows `rcctl.exe` 主命令行并返回语义化退出码。
pub fn run_windows_cli() -> ExitCode {
    rc_platform_win::register_all();
    rc_appcore::p2p_port_lease::register_hook();
    let hooks: Arc<dyn CtlPlatformHooks> = Arc::new(WinCtlHooks);
    let transport: Arc<dyn rc_ctl_core::LocalIpcTransport> = Arc::new(WinNamedPipeIpc);
    rc_ctl_core::run_cli(hooks, transport)
}
