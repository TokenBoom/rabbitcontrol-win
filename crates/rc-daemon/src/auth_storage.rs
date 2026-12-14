//! `DaemonAuthService` 持久化路径隔离、绑定元数据、DER SPKI 配对校验与原子文件写入辅助模块。
//!
//! 隔离不变量：
//! - `daemon-vault\` 独占存放 `auth.json` 与 `binding.json`；
//! - `service-config\` 作为登录前受限代理的 `RC_CONFIG_DIR`，绝不存放 `auth.json`；
//! - 生产模式均经 `registry::ensure_protected_dir` / `verify_no_reparse_points` 校验无重解析点并施加 `SYSTEM+BA` 保护性 DACL。

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rc_appcore::daemon_ipc::{DaemonAuthError, DaemonCertBundle};
use rc_client_core::app_prefs::{self, AppPrefs};
use rc_client_core::cert_manager::{CertManager, DeviceCertMetadata};
use rc_client_core::server_config::parse_device_id_input;
use serde::{Deserialize, Serialize};

use crate::registry;

/// `prefs.json` 与受保护配置文件写盘遇 Windows 共享冲突时的最大重试次数。
const FILE_WRITE_RETRIES: usize = 3;

/// 供 `DaemonAuthService` 与 `supervisor` 解耦交互的无锁控制钩子。
pub trait SupervisorControl: Send + Sync {
    /// 请求监管线程优雅停止登录前代理并等待其退出。
    fn stop_prelogin(&self, session_switching: bool);
    /// 催促监管线程立即巡检并拉起用户态代理。
    fn ensure_user_agent(&self);
    /// 通知正在运行的登录前代理重载 `service-config/prefs.json`（非阻塞/短超时）。
    fn notify_prelogin_reload_config(&self);
    /// 通知正在运行的登录前代理热刷 mTLS 证书（非阻塞/短超时）。
    fn notify_prelogin_cert_renewed(&self);
    /// 读取监管当前模式名与登录前就绪态。
    fn status_snapshot(&self) -> (String, bool);
}

/// 占位监管控制实现（供离线单测使用）。
#[allow(dead_code)]
#[derive(Default)]
pub struct NoopSupervisorControl;

impl SupervisorControl for NoopSupervisorControl {
    fn stop_prelogin(&self, _session_switching: bool) {}
    fn ensure_user_agent(&self) {}
    fn notify_prelogin_reload_config(&self) {}
    fn notify_prelogin_cert_renewed(&self) {}
    fn status_snapshot(&self) -> (String, bool) {
        ("idle".to_string(), false)
    }
}

/// 守护服务托管的三类隔离目录配置。
#[derive(Debug, Clone)]
pub struct AuthStoragePaths {
    /// 独占凭据保险库目录（`daemon-vault`）。
    pub vault_dir: PathBuf,
    /// 登录前受限代理配置目录（`service-config`，绝不存 `auth.json`）。
    pub service_config_dir: PathBuf,
    /// 登录前代理缓存目录（`service-cache`）。
    pub service_cache_dir: PathBuf,
    /// 是否强制施加 `SYSTEM+BA` 保护性 DACL 与重解析点校验（生产 `true`，离线单测 `false`）。
    pub enforce_protected_acl: bool,
}

impl AuthStoragePaths {
    /// 生产环境标准三目录（`C:\ProgramData\RabbitControl\{daemon-vault,service-config,service-cache}`）。
    pub fn production() -> Self {
        Self {
            vault_dir: registry::programdata_vault_dir(),
            service_config_dir: registry::programdata_service_config_dir(),
            service_cache_dir: registry::programdata_service_cache_dir(),
            enforce_protected_acl: true,
        }
    }

    /// 凭据保险库内 `auth.json` 路径。
    pub fn vault_auth_path(&self) -> PathBuf {
        self.vault_dir.join("auth.json")
    }

    /// 凭据保险库内 `binding.json` 路径。
    pub fn vault_binding_path(&self) -> PathBuf {
        self.vault_dir.join("binding.json")
    }

    /// 测试/本地兜底单调代次记录路径（仅 `enforce_protected_acl == false` 时使用，生产走 HKLM 注册表）。
    pub fn fallback_epoch_path(&self) -> PathBuf {
        self.vault_dir.join(".auth-epoch")
    }

    /// `service-config/server.json` 路径。
    pub fn service_server_path(&self) -> PathBuf {
        self.service_config_dir.join("server.json")
    }

    /// `service-config/prefs.json` 路径。
    pub fn service_prefs_path(&self) -> PathBuf {
        self.service_config_dir.join("prefs.json")
    }

    /// `service-config/agent.json` 路径。
    pub fn service_agent_state_path(&self) -> PathBuf {
        self.service_config_dir.join("agent.json")
    }

    /// `service-config/certs` 目录路径。
    pub fn service_certs_dir(&self) -> PathBuf {
        self.service_config_dir.join("certs")
    }

    /// `service-config/downloads` 目录路径。
    pub fn service_downloads_dir(&self) -> PathBuf {
        self.service_config_dir.join("downloads")
    }

    /// 校验目标路径无重解析点（生产环境强制执行）。
    pub fn verify_safe_path(&self, path: &Path) -> Result<(), String> {
        if self.enforce_protected_acl {
            rc_win32core::session_probe::verify_no_reparse_points(path)?;
        }
        Ok(())
    }

    /// 读取持久化的单调递增认证代次（跨 `revoke` 与服务重启不归零）。
    pub fn load_persisted_epoch(&self) -> u64 {
        if self.enforce_protected_acl {
            registry::read_auth_epoch()
        } else {
            std::fs::read_to_string(self.fallback_epoch_path())
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0)
        }
    }

    /// 持久化单调递增认证代次。
    pub fn save_persisted_epoch(&self, epoch: u64) {
        if self.enforce_protected_acl {
            let _ = registry::save_auth_epoch(epoch);
        } else {
            let _ = atomic_write_bytes_retry(
                &self.fallback_epoch_path(),
                format!("{epoch}\n").as_bytes(),
            );
        }
    }

    /// 确保全部受保护目录及子目录存在且无重解析点。
    pub fn ensure_all_dirs(&self) -> Result<(), String> {
        let dirs = [
            self.vault_dir.as_path(),
            self.service_config_dir.as_path(),
            self.service_cache_dir.as_path(),
        ];
        for dir in dirs {
            if self.enforce_protected_acl {
                registry::ensure_protected_dir(dir)?;
            } else {
                std::fs::create_dir_all(dir)
                    .map_err(|e| format!("创建目录 {} 失败：{e}", dir.display()))?;
            }
        }
        for sub in [self.service_certs_dir(), self.service_downloads_dir()] {
            if self.enforce_protected_acl {
                registry::ensure_protected_dir(&sub)?;
            } else {
                std::fs::create_dir_all(&sub)
                    .map_err(|e| format!("创建子目录 {} 失败：{e}", sub.display()))?;
            }
        }
        Ok(())
    }
}

/// 持久化于 `daemon-vault/binding.json` 的权威绑定元数据（不含任何密钥或令牌）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BindingRecord {
    /// 绑定归属 Windows 用户 SID 字符串（如 `"S-1-5-21-..."`）。
    pub owner_sid_str: String,
    /// 绑定归属 Windows 用户 SID 原始字节（供与管道调用方 `CallerIdentity.sid` 直接精确比对）。
    pub owner_sid_bytes: Vec<u8>,
    /// 绑定的 RabbitControl 用户 ID。
    pub user_id: String,
    /// 绑定的 9 位设备码。
    pub device_id: String,
    /// 单调递增认证代次（用于 `expected_auth_epoch` 撤权守卫与客户端增量同步）。
    pub auth_epoch: u64,
    /// 是否允许被控。
    pub host_enabled: bool,
    /// 是否因 401/重放/账号禁用进入需要重登态。
    pub relogin_required: bool,
    /// 最近一次已知设备证书序列号 hex。
    pub last_cert_serial: Option<String>,
    /// 最近一次失败原因摘要。
    pub last_error: Option<String>,
}

impl Default for BindingRecord {
    fn default() -> Self {
        Self {
            owner_sid_str: String::new(),
            owner_sid_bytes: Vec::new(),
            user_id: String::new(),
            device_id: String::new(),
            auth_epoch: 0,
            host_enabled: true,
            relogin_required: false,
            last_cert_serial: None,
            last_error: None,
        }
    }
}

/// 供 `supervisor` 微秒级只读查询的登录前资格快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreloginBindingSnapshot {
    /// 绑定归属用户 SID 原始字节。
    pub owner_sid_bytes: Vec<u8>,
    /// 绑定归属用户 SID 字符串。
    pub owner_sid_str: String,
    /// 绑定设备 9 位码。
    pub device_id: String,
    /// 当前是否允许登录前自动被控（`bound && !relogin_required && host_enabled && !handoff_active && !prelogin_stopping`）。
    pub eligible: bool,
}

/// 当前系统 Unix 秒时间戳。
pub fn now_unix_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 解码偶数长度十六进制字节串。
pub fn decode_hex_bytes(hex: &str) -> Result<Vec<u8>, String> {
    let s = hex.trim();
    if s.is_empty() || !s.len().is_multiple_of(2) {
        return Err("十六进制密钥长度非法".to_string());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in s.as_bytes().as_chunks::<2>().0 {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| "十六进制密钥含非法字符".to_string())?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| "十六进制密钥含非法字符".to_string())?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

/// 校验纳管证书束的基础字段完整性与 user_id/device_id 一致性（忽略大小写与首尾空白），并解码 Ed25519 PKCS#8。
pub fn validate_cert_bundle_basic(
    bundle: &DaemonCertBundle,
    expected_user_id: &str,
    expected_device_id: &str,
) -> Result<Vec<u8>, DaemonAuthError> {
    let ed25519_pk8 = decode_hex_bytes(&bundle.ed25519_pk8_hex)
        .map_err(|e| DaemonAuthError::Other(format!("纳管 device_ed25519.pk8 格式非法：{e}")))?;
    if bundle.tls_key_pem.trim().is_empty() {
        return Err(DaemonAuthError::Other(
            "纳管缺少 device_tls_key.pem".to_string(),
        ));
    }
    if bundle.device_cert_pem.trim().is_empty() {
        return Err(DaemonAuthError::Other(
            "纳管缺少 device_cert.pem".to_string(),
        ));
    }
    let norm_expected_uid = expected_user_id.trim().to_ascii_lowercase();
    let norm_meta_uid = bundle.device_cert_meta.user_id.trim().to_ascii_lowercase();
    if norm_expected_uid.is_empty() || norm_meta_uid != norm_expected_uid {
        return Err(DaemonAuthError::Denied(
            "设备证书元数据 user_id 与当前登录账号不匹配".to_string(),
        ));
    }
    let meta_did = parse_device_id_input(&bundle.device_cert_meta.device_id).unwrap_or_default();
    if meta_did != expected_device_id {
        return Err(DaemonAuthError::Denied(
            "设备证书元数据 device_id 与纳管设备码不匹配".to_string(),
        ));
    }
    Ok(ed25519_pk8)
}

/// 在暂存目录中执行 fail-closed 全量密钥/证书配对校验：
/// 1. 验证 `CertManager::load_or_init` **未静默重建** `device_ed25519.pk8` 与 `device_tls_key.pem`；
/// 2. 通过 `generate_csr_pem` 与 X.509 DER 解析比对 `SubjectPublicKeyInfo`，密码学确认证书与私钥严格配对；
/// 3. 通过 `CertManager::save_device_cert` 校验 SAN URI (`urn:rabbitcontrol:user:{uid}:device:{did}`) 与元数据；
/// 4. 若提供了 `ca_cert_pem`，校验 `build_mtls_config` 完整通过。
pub fn verify_staged_cert_bundle(
    staging_dir: &Path,
    bundle: &DaemonCertBundle,
    ed25519_pk8: &[u8],
    expected_user_id: &str,
    expected_device_id: &str,
    ca_cert_pem: Option<&str>,
) -> Result<DeviceCertMetadata, String> {
    std::fs::create_dir_all(staging_dir).map_err(|e| format!("创建暂存目录失败：{e}"))?;
    let ed_path = staging_dir.join("device_ed25519.pk8");
    let tls_path = staging_dir.join("device_tls_key.pem");
    atomic_write_bytes_retry(&ed_path, ed25519_pk8)?;
    atomic_write_bytes_retry(&tls_path, bundle.tls_key_pem.as_bytes())?;

    let cm = CertManager::load_or_init(staging_dir.to_path_buf())?;

    // 防 CertManager::load_or_init 静默覆盖损坏密钥并生成新随机密钥
    let after_ed =
        std::fs::read(&ed_path).map_err(|e| format!("回读暂存 Ed25519 密钥失败：{e}"))?;
    if after_ed != ed25519_pk8 {
        return Err("纳管 device_ed25519.pk8 无效或损坏（已拒绝静默重建）".to_string());
    }
    let after_tls =
        std::fs::read_to_string(&tls_path).map_err(|e| format!("回读暂存 TLS 私钥失败：{e}"))?;
    if after_tls.trim() != bundle.tls_key_pem.trim() {
        return Err("纳管 device_tls_key.pem 无效或损坏（已拒绝静默重建）".to_string());
    }

    let _ = cm.ed25519_keypair()?;
    let csr_pem = cm.generate_csr_pem(None)?;
    let csr_der = decode_pem_first_der(&csr_pem, "CERTIFICATE REQUEST")?;
    let csr_spki = extract_csr_spki(&csr_der)?;

    let cert_der = decode_pem_first_der(&bundle.device_cert_pem, "CERTIFICATE")?;
    let cert_spki = extract_x509_spki(&cert_der)?;
    if cert_spki != csr_spki {
        return Err("设备证书公钥与 device_tls_key.pem 不匹配".to_string());
    }

    cm.set_expected_binding(expected_user_id, expected_device_id);
    cm.save_device_cert(&bundle.device_cert_pem, &bundle.device_cert_meta)?;
    let (_, meta) = cm
        .load_device_cert()
        .ok_or_else(|| "暂存证书未能通过完整性加载校验".to_string())?;
    if let Some(ca_pem) = ca_cert_pem {
        if !ca_pem.trim().is_empty() {
            let _ = cm.build_mtls_config(ca_pem, None, None)?;
        }
    }
    Ok(meta)
}

/// 将设备密钥与规范化后的证书 4 件套原子写入目标 `certs/` 目录。
pub fn write_cert_bundle_files(
    certs_dir: &Path,
    bundle: &DaemonCertBundle,
    ed25519_pk8: &[u8],
    clean_meta: &DeviceCertMetadata,
) -> Result<(), String> {
    std::fs::create_dir_all(certs_dir).map_err(|e| format!("创建证书目录失败：{e}"))?;
    atomic_write_bytes_retry(&certs_dir.join("device_ed25519.pk8"), ed25519_pk8)?;
    atomic_write_bytes_retry(
        &certs_dir.join("device_tls_key.pem"),
        bundle.tls_key_pem.as_bytes(),
    )?;
    atomic_write_bytes_retry(
        &certs_dir.join("device_cert.pem"),
        bundle.device_cert_pem.as_bytes(),
    )?;
    let meta_json =
        serde_json::to_vec_pretty(clean_meta).map_err(|e| format!("序列化证书元数据失败：{e}"))?;
    atomic_write_bytes_retry(&certs_dir.join("device_cert_meta.json"), &meta_json)?;
    Ok(())
}

/// 同构保存 `AppPrefs` 至指定路径，遇 Windows 共享冲突短重试 3×10ms。
pub fn save_prefs_with_retry(path: &Path, prefs: &AppPrefs) -> Result<(), String> {
    let mut last_err = String::new();
    for attempt in 0..FILE_WRITE_RETRIES {
        match app_prefs::save_to_path(path, prefs) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = err;
                if attempt + 1 < FILE_WRITE_RETRIES {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
    Err(last_err)
}

/// 同目录临时文件 + 原子替换，带 3×10ms Windows 共享冲突短重试。
pub fn atomic_write_bytes_retry(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建父目录失败：{e}"))?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| format!("写入临时文件 {} 失败：{e}", tmp.display()))?;
    let mut last_err = None;
    for attempt in 0..FILE_WRITE_RETRIES {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < FILE_WRITE_RETRIES {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Err(format!(
        "替换目标文件 {} 失败：{}",
        path.display(),
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "未知错误".to_string())
    ))
}

/// 读取 `binding.json`（缺失或损坏返回 `None`）。
pub fn load_binding_record(path: &Path) -> Option<BindingRecord> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// 原子保存 `binding.json`。
pub fn save_binding_record(path: &Path, record: &BindingRecord) -> Result<(), String> {
    let bytes =
        serde_json::to_vec_pretty(record).map_err(|e| format!("序列化 binding.json 失败：{e}"))?;
    atomic_write_bytes_retry(path, &bytes)
}

/// 将 `DaemonAuthError` 转为标准 IPC 错误码。
pub fn auth_error_code(err: &DaemonAuthError) -> Option<&'static str> {
    match err {
        DaemonAuthError::HandoffInProgress => Some("handoff_in_progress"),
        DaemonAuthError::Stopping => Some("stopping"),
        DaemonAuthError::ReloginRequired(_) => Some("relogin_required"),
        DaemonAuthError::Network(_) => Some("network"),
        DaemonAuthError::Denied(_) => Some("denied"),
        DaemonAuthError::NotRunning | DaemonAuthError::Other(_) => None,
    }
}

/// 解析 PEM 首块（如 `"CERTIFICATE"` / `"CERTIFICATE REQUEST"`）为 DER 字节。
pub fn decode_pem_first_der(pem: &str, label: &str) -> Result<Vec<u8>, String> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let mut in_block = false;
    let mut b64 = String::new();
    for line in pem.lines() {
        let trimmed = line.trim();
        if !in_block {
            if trimmed == begin {
                in_block = true;
            }
        } else if trimmed == end {
            return decode_base64(&b64);
        } else {
            b64.push_str(trimmed);
        }
    }
    Err(format!("未找到合法的 PEM {label} 区块"))
}

fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() || !clean.len().is_multiple_of(4) {
        return Err("Base64 长度非法".to_string());
    }
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for chunk in clean.as_chunks::<4>().0 {
        let a = val(chunk[0]).ok_or_else(|| "Base64 含非法字符".to_string())?;
        let b = val(chunk[1]).ok_or_else(|| "Base64 含非法字符".to_string())?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2]).ok_or_else(|| "Base64 含非法字符".to_string())?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3]).ok_or_else(|| "Base64 含非法字符".to_string())?;
                out.push((c << 6) | d);
            }
        } else if chunk[3] != b'=' {
            return Err("Base64 填充非法".to_string());
        }
    }
    Ok(out)
}

struct DerTlv<'a> {
    tag: u8,
    value: &'a [u8],
    raw: &'a [u8],
    rest: &'a [u8],
}

fn der_read_tlv(input: &[u8]) -> Result<DerTlv<'_>, String> {
    if input.len() < 2 {
        return Err("DER 截断".to_string());
    }
    let tag = input[0];
    let len_byte = input[1];
    let (len, header_len) = if (len_byte & 0x80) == 0 {
        (usize::from(len_byte), 2usize)
    } else {
        let count = usize::from(len_byte & 0x7F);
        if count == 0 || count > 4 || input.len() < 2 + count {
            return Err("DER 长度字段非法".to_string());
        }
        let mut len = 0usize;
        for &b in &input[2..2 + count] {
            len = (len << 8) | usize::from(b);
        }
        (len, 2 + count)
    };
    let end = header_len
        .checked_add(len)
        .ok_or_else(|| "DER 长度溢出".to_string())?;
    if end > input.len() {
        return Err("DER 载荷越界".to_string());
    }
    Ok(DerTlv {
        tag,
        value: &input[header_len..end],
        raw: &input[..end],
        rest: &input[end..],
    })
}

/// 从 X.509 证书 DER 中提取完整 `SubjectPublicKeyInfo` TLV 字节。
pub fn extract_x509_spki(cert_der: &[u8]) -> Result<Vec<u8>, String> {
    let cert = der_read_tlv(cert_der)?;
    if cert.tag != 0x30 {
        return Err("X.509 根节点非 SEQUENCE".to_string());
    }
    let tbs_tlv = der_read_tlv(cert.value)?;
    if tbs_tlv.tag != 0x30 {
        return Err("TBSCertificate 非 SEQUENCE".to_string());
    }
    let mut tbs = tbs_tlv.value;
    // 可选 [0] version
    if tbs.first() == Some(&0xA0) {
        tbs = der_read_tlv(tbs)?.rest;
    }
    // 跳过 serialNumber, signature, issuer, validity, subject 共 5 项
    for _ in 0..5 {
        tbs = der_read_tlv(tbs)?.rest;
    }
    let spki = der_read_tlv(tbs)?;
    if spki.tag != 0x30 {
        return Err("X.509 SubjectPublicKeyInfo 非 SEQUENCE".to_string());
    }
    Ok(spki.raw.to_vec())
}

/// 从 PKCS#10 CSR DER 中提取完整 `SubjectPublicKeyInfo` TLV 字节。
pub fn extract_csr_spki(csr_der: &[u8]) -> Result<Vec<u8>, String> {
    let csr = der_read_tlv(csr_der)?;
    if csr.tag != 0x30 {
        return Err("CSR 根节点非 SEQUENCE".to_string());
    }
    let cri_tlv = der_read_tlv(csr.value)?;
    if cri_tlv.tag != 0x30 {
        return Err("CertificationRequestInfo 非 SEQUENCE".to_string());
    }
    let mut cri = cri_tlv.value;
    // 跳过 version, subject 共 2 项
    for _ in 0..2 {
        cri = der_read_tlv(cri)?.rest;
    }
    let spki = der_read_tlv(cri)?;
    if spki.tag != 0x30 {
        return Err("CSR SubjectPublicKeyInfo 非 SEQUENCE".to_string());
    }
    Ok(spki.raw.to_vec())
}
