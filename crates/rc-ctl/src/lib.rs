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

use std::ffi::{OsStr, OsString};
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
pub struct WinCtlHooks {
    config_dir: Option<PathBuf>,
}

impl WinCtlHooks {
    /// 以显式 `--config-dir` 构造钩子，使 DPAPI 凭据目录严格隔离在 `<config_dir>/creds`（空路径回落默认目录）。
    #[must_use]
    pub fn with_config_dir(config_dir: PathBuf) -> Self {
        Self {
            config_dir: (!config_dir.as_os_str().is_empty()).then_some(config_dir),
        }
    }

    /// 按当前进程命令行 `--config-dir` > `RCCTL_CONFIG_DIR` > 默认目录解析配置根目录。
    #[must_use]
    pub fn from_process_env() -> Self {
        let env_dir = std::env::var_os("RCCTL_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self::with_config_dir(resolve_cli_config_dir_from_args(
            std::env::args_os(),
            env_dir,
        ))
    }

    /// 返回当前钩子对应的 DPAPI 凭据目录（`<effective_config_dir>/creds`）。
    #[must_use]
    pub fn creds_dir(&self) -> PathBuf {
        match &self.config_dir {
            Some(dir) => credman::cred_dir_for_config(dir),
            None => credman::default_cred_base_dir(),
        }
    }
}

/// 在不丢失非 UTF-8（含 Windows WTF-8 孤立代理项）路径字节/码元的前提下剥离 `--config-dir=` 前缀。
fn strip_config_dir_eq_prefix(arg: &OsStr) -> Option<OsString> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        const PREFIX: &[u16] = &[
            b'-' as u16,
            b'-' as u16,
            b'c' as u16,
            b'o' as u16,
            b'n' as u16,
            b'f' as u16,
            b'i' as u16,
            b'g' as u16,
            b'-' as u16,
            b'd' as u16,
            b'i' as u16,
            b'r' as u16,
            b'=' as u16,
        ];
        let wide: Vec<u16> = arg.encode_wide().collect();
        let rest = wide.strip_prefix(PREFIX)?;
        (!rest.is_empty()).then(|| OsString::from_wide(rest))
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let rest = arg.as_bytes().strip_prefix(b"--config-dir=")?;
        (!rest.is_empty()).then(|| OsString::from_vec(rest.to_vec()))
    }
    #[cfg(not(any(windows, unix)))]
    {
        arg.to_str()
            .and_then(|s| s.strip_prefix("--config-dir="))
            .filter(|v| !v.is_empty())
            .map(OsString::from)
    }
}

/// 按 `rc-ctl-core` 相同优先级（`--config-dir` 参数 > `RCCTL_CONFIG_DIR` > 默认目录）解析 CLI 配置根目录。
#[must_use]
pub fn resolve_cli_config_dir_from_args<I, S>(args: I, env_override: Option<PathBuf>) -> PathBuf
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut iter = args.into_iter().map(Into::into);
    // 跳过 argv[0]（程序名）
    let _ = iter.next();
    let mut from_flag: Option<PathBuf> = None;
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if arg == "--config-dir" {
            if let Some(val) = iter.next() {
                if !val.is_empty() {
                    from_flag = Some(PathBuf::from(val));
                }
            }
            continue;
        }
        if let Some(val) = strip_config_dir_eq_prefix(&arg) {
            from_flag = Some(PathBuf::from(val));
        }
    }
    from_flag
        .or_else(|| env_override.filter(|p| !p.as_os_str().is_empty()))
        .unwrap_or_else(default_windows_cli_dir)
}

impl CtlPlatformHooks for WinCtlHooks {
    fn retain_decoded_frame(&self, frame: &DecodedFrame) -> Result<Arc<dyn RetainedFrame>, String> {
        readback::retain_windows_decoded_frame(frame)
    }

    fn credential_get(
        &self,
        device_key: &str,
        slot: CredentialSlot,
    ) -> Result<Option<String>, CtlError> {
        credman::get_secret_in(&self.creds_dir(), device_key, slot)
    }

    fn credential_set(
        &self,
        device_key: &str,
        slot: CredentialSlot,
        secret: &str,
    ) -> Result<(), CtlError> {
        credman::set_secret_in(&self.creds_dir(), device_key, slot, secret)
    }

    fn credential_delete(&self, device_key: &str, slot: CredentialSlot) -> Result<(), CtlError> {
        credman::delete_secret_in(&self.creds_dir(), device_key, slot)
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
    let mut config_flag = OsString::from("--config-dir=");
    config_flag.push(config_dir);
    cmd.arg(config_flag)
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
    let hooks: Arc<dyn CtlPlatformHooks> = Arc::new(WinCtlHooks::from_process_env());
    let transport: Arc<dyn rc_ctl_core::LocalIpcTransport> = Arc::new(WinNamedPipeIpc);
    rc_ctl_core::run_cli(hooks, transport)
}
