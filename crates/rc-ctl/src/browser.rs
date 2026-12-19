//! Windows 图形桌面会话检测（排除 Session 0 / SSH）与 `ShellExecuteW` 安全浏览器拉起。

/// 校验待打开 URL 严格指向本机 `127.0.0.1:<port>/launch/<hex>` 实时监看服务，防止命令/URL 注入。
pub fn validate_viewer_url(url: &str) -> Result<(), String> {
    let Some(rest) = url.strip_prefix("http://127.0.0.1:") else {
        return Err("仅允许打开本机 http://127.0.0.1:<port>/launch/<hex> 监看链接".to_string());
    };
    let Some((port_str, path)) = rest.split_once('/') else {
        return Err("监看链接缺少路径".to_string());
    };
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("监看链接端口无效".to_string());
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| "监看链接端口无效".to_string())?;
    if port == 0 {
        return Err("监看链接端口不能为 0".to_string());
    }
    let Some(nonce) = path.strip_prefix("launch/") else {
        return Err("监看链接路径不合法".to_string());
    };
    if nonce.is_empty() || nonce.len() > 128 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("监看启动令牌格式无效".to_string());
    }
    Ok(())
}

/// 判断当前进程是否位于本机交互式 Windows 桌面会话（排除 Session 0 服务与 SSH 远程会话）。
#[must_use]
pub fn has_local_gui() -> bool {
    if std::env::var_os("SSH_CONNECTION").is_some()
        || std::env::var_os("SSH_TTY").is_some()
        || std::env::var_os("SSH_CLIENT").is_some()
    {
        return false;
    }
    rc_appcore::named_pipe::current_session_id() != 0
}

/// 通过 Win32 `ShellExecuteW`（绝不经过 `cmd /c start`）用默认浏览器打开一次性监看启动链接。
pub fn open_viewer_url(url: &str) -> Result<(), String> {
    validate_viewer_url(url)?;
    if !has_local_gui() {
        return Err("当前环境无本机交互式桌面会话".to_string());
    }
    let verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    let target: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    #[allow(unsafe_code)]
    // SAFETY: `verb` 与 `target` 均为 NUL 结尾有效 UTF-16 切片；`ShellExecuteW` 仅只读借用；
    // 返回值 > 32 表示 Win32 启动成功（Microsoft Learn `ShellExecuteW` 契约）。
    let hinst = unsafe {
        windows::Win32::UI::Shell::ShellExecuteW(
            None,
            windows::core::PCWSTR(verb.as_ptr()),
            windows::core::PCWSTR(target.as_ptr()),
            windows::core::PCWSTR::null(),
            windows::core::PCWSTR::null(),
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        )
    };
    if (hinst.0 as usize) <= 32 {
        return Err(format!(
            "ShellExecuteW 拉起浏览器失败 (code={})",
            hinst.0 as isize
        ));
    }
    Ok(())
}
