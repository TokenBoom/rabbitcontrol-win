//! 远程会话隐私屏保与防窥安全盾纯逻辑（与 macOS 端保持 100% 同一口径）。

/// 内置 6 组防窥屏保预设（与 macOS `PRESET_LABELS` 一致）。
pub const PRIVACY_PRESETS: [(&str, &str); 6] = [
    ("preset-1", "守护深蓝"),
    ("preset-2", "深邃星空"),
    ("preset-3", "静谧森绿"),
    ("preset-4", "极光紫夜"),
    ("preset-5", "极简石墨"),
    ("preset-6", "纯黑防窥"),
];

/// 内置 6 组防窥预设 135° 渐变起止色（与 macOS `tokens.css` `--privacy-preset-1..6` 一致）。
pub const PRIVACY_PRESET_GRADIENTS: [(&str, &str); 6] = [
    ("#122447", "#1D3C78"),
    ("#171C29", "#27314A"),
    ("#0F2621", "#19453B"),
    ("#241A38", "#3D2A63"),
    ("#212124", "#36363B"),
    ("#050508", "#141418"),
];

/// 内置 6 组防窥预设预览主标题文案（与 macOS `PRESET_LABELS` 一致）。
pub const PRIVACY_PRESET_CAPTIONS: [&str; 6] = [
    "守护深蓝 · 远程隐私保护中",
    "深邃星空 · 远程隐私保护中",
    "静谧森绿 · 远程隐私保护中",
    "极光紫夜 · 远程隐私保护中",
    "极简石墨 · 远程隐私保护中",
    "纯黑防窥 · 远程隐私保护中",
];

/// 自定义隐私屏保压缩后的原始字节上限（165 KiB → Base64 ≤ 220 KiB，确保整个控制帧严格小于 256 KiB）。
pub const PRIVACY_CUSTOM_IMAGE_MAX_BYTES: usize = 165 * 1024;

/// 规范化防窥模式（仅放行 `"privacy"` / `"black"`，其余统一归一化为 `"off"`）。
pub fn normalize_privacy_mode(raw: &str) -> &'static str {
    match raw.trim() {
        "privacy" => "privacy",
        "black" => "black",
        _ => "off",
    }
}

/// 规范化防窥屏保预设（仅放行 `"preset-1"`..`"preset-6"` / `"custom"`，其余统一回退 `"preset-1"`）。
pub fn normalize_privacy_preset(raw: &str) -> &'static str {
    match raw.trim() {
        "preset-2" => "preset-2",
        "preset-3" => "preset-3",
        "preset-4" => "preset-4",
        "preset-5" => "preset-5",
        "preset-6" => "preset-6",
        "custom" => "custom",
        _ => "preset-1",
    }
}

/// 将 `"preset-1"`..`"preset-6"` 映射到 `0..6` 索引（其余回退 `0`）。
pub fn privacy_preset_index(preset: &str) -> usize {
    match normalize_privacy_preset(preset) {
        "preset-2" => 1,
        "preset-3" => 2,
        "preset-4" => 3,
        "preset-5" => 4,
        "preset-6" => 5,
        _ => 0,
    }
}

/// 顶栏/应用选择器安全盾三态指示摘要（与 macOS `patchSecurityHeaderControl` 对齐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrivacyShieldIndicator {
    /// 状态点是否可见（防窥开启=绿色；防窥关且自动锁屏关=琥珀色；防窥关且自动锁屏开=隐藏）。
    pub dot_visible: bool,
    /// 状态点颜色 hex（`"#3FB950"` 绿 / `"#F0B429"` 琥珀）。
    pub dot_color_hex: &'static str,
    /// 安全气泡顶部是否展示「需关注」警告胶囊。
    pub show_warning_pill: bool,
    /// 安全盾悬停提示文案。
    pub tooltip: &'static str,
}

/// 计算安全盾三态指示（纯函数，单一真源供会话顶栏与单应用选择器共用）。
pub fn privacy_shield_indicator(mode: &str, lock_on_exit: bool) -> PrivacyShieldIndicator {
    match normalize_privacy_mode(mode) {
        "privacy" => PrivacyShieldIndicator {
            dot_visible: true,
            dot_color_hex: "#3FB950",
            show_warning_pill: false,
            tooltip: "安全状态：隐私屏保中",
        },
        "black" => PrivacyShieldIndicator {
            dot_visible: true,
            dot_color_hex: "#3FB950",
            show_warning_pill: false,
            tooltip: "安全状态：黑屏防窥中",
        },
        _ if !lock_on_exit => PrivacyShieldIndicator {
            dot_visible: true,
            dot_color_hex: "#F0B429",
            show_warning_pill: true,
            tooltip: "安全状态：需关注（点击配置防窥或自动锁屏）",
        },
        _ => PrivacyShieldIndicator {
            dot_visible: false,
            dot_color_hex: "#3FB950",
            show_warning_pill: false,
            tooltip: "安全状态",
        },
    }
}

/// 判定会话就绪后是否应自动应用已持久化的防窥偏好（与 macOS `applySavedSessionPrefsIfReady` 对齐）。
///
/// 门控：仅在尚未应用、会话已协商、非只读观看、非纯工具态、且已存偏好非 `"off"` 时返回 `true`。
pub fn should_auto_apply_saved_privacy(
    already_applied: bool,
    negotiated: bool,
    watch_only: bool,
    tools_only: bool,
    saved_mode: &str,
) -> bool {
    !already_applied
        && negotiated
        && !watch_only
        && !tools_only
        && normalize_privacy_mode(saved_mode) != "off"
}

/// 判定会话就绪后是否应自动下发已持久化的「被控端静音运行」偏好。
///
/// 门控：仅在尚未应用、会话已协商、非只读观看、非纯工具态且 `host_mute_on_connect == true` 时返回 `true`。
pub fn should_auto_apply_saved_host_mute(
    already_applied: bool,
    negotiated: bool,
    watch_only: bool,
    tools_only: bool,
    host_mute_on_connect: bool,
) -> bool {
    !already_applied && negotiated && !watch_only && !tools_only && host_mute_on_connect
}

/// 构造远程密码解锁成功后立即拉起物理防窥的配置（与 macOS `build_privacy_after_unlock_config` 对齐）。
pub fn build_privacy_after_unlock_config(
    enable_privacy_after: bool,
    saved_mode: &str,
    saved_preset: &str,
    custom_image_bytes: Option<&[u8]>,
) -> Option<rc_client_core::display_ctrl::DesktopUnlockPrivacyConfig> {
    if !enable_privacy_after {
        return None;
    }
    let mode = match normalize_privacy_mode(saved_mode) {
        "black" => "black",
        _ => "privacy",
    };
    let mut preset = normalize_privacy_preset(saved_preset);
    let custom_image_base64 = if mode == "privacy" && preset == "custom" {
        match custom_image_bytes
            .filter(|b| !b.is_empty() && b.len() <= PRIVACY_CUSTOM_IMAGE_MAX_BYTES)
        {
            Some(bytes) => Some(rc_client_core::display_ctrl::base64_encode(bytes)),
            None => {
                preset = "preset-1";
                None
            }
        }
    } else {
        None
    };
    Some(rc_client_core::display_ctrl::DesktopUnlockPrivacyConfig {
        mode: mode.to_string(),
        preset: preset.to_string(),
        custom_image_base64,
    })
}

#[cfg(test)]
#[path = "session_privacy_test.rs"]
mod tests;
