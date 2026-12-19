//! 单线程串行 FIFO 设备系统密码凭据工作线程（对齐 macOS `keychain.rs`）。
//!
//! - 统一承接 W3 远程终端锁屏与 S1 / 单应用窗口模式桌面自动解锁的 DPAPI 读写；
//! - 所有操作按严格 FIFO 串行执行，杜绝并发读写/删除同一设备的 `.dpapi` 文件竞态；
//! - 全程零阻塞 UI 线程，所有密码以 `Zeroizing<String>` 托管并在消费/丢弃时清零。

#![deny(unsafe_code)]

use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};

use rc_client_core::auto_unlock::{canonical_device_cred_key, legacy_fallback_cred_key};
use zeroize::Zeroizing;

/// 凭据存储后端抽象（生产走 Windows DPAPI，单测可注入内存桩验证串行 FIFO 语义）。
pub trait CredStoreBackend: Send + 'static {
    fn has(&self, canonical: &str, legacy: Option<&str>) -> bool;
    fn load(
        &self,
        canonical: &str,
        legacy: Option<&str>,
    ) -> Result<Option<Zeroizing<String>>, String>;
    fn save(&self, canonical: &str, password: &str) -> Result<(), String>;
    fn delete(&self, canonical: &str, legacy: Option<&str>) -> Result<(), String>;
    fn delete_all(&self) -> Result<(), String>;
}

/// 基于 Windows DPAPI（`rc_win32core::terminal_cred`）的生产凭据后端。
pub struct DpapiCredBackend {
    base_dir: PathBuf,
}

impl DpapiCredBackend {
    pub fn new(base_dir: PathBuf) -> Self {
        Self { base_dir }
    }
}

impl CredStoreBackend for DpapiCredBackend {
    fn has(&self, canonical: &str, legacy: Option<&str>) -> bool {
        rc_win32core::terminal_cred::has_terminal_password_with_fallback_in(
            &self.base_dir,
            canonical,
            legacy,
        )
    }

    fn load(
        &self,
        canonical: &str,
        legacy: Option<&str>,
    ) -> Result<Option<Zeroizing<String>>, String> {
        rc_win32core::terminal_cred::load_terminal_password_with_fallback_in(
            &self.base_dir,
            canonical,
            legacy,
        )
    }

    fn save(&self, canonical: &str, password: &str) -> Result<(), String> {
        rc_win32core::terminal_cred::save_terminal_password_in(&self.base_dir, canonical, password)
    }

    fn delete(&self, canonical: &str, legacy: Option<&str>) -> Result<(), String> {
        rc_win32core::terminal_cred::delete_terminal_password_with_fallback_in(
            &self.base_dir,
            canonical,
            legacy,
        )
    }

    fn delete_all(&self) -> Result<(), String> {
        rc_win32core::terminal_cred::delete_all_terminal_passwords_in(&self.base_dir)
    }
}

type CredLoadReply = Box<dyn FnOnce(Result<Option<Zeroizing<String>>, String>) + Send + 'static>;

enum CredJob {
    Has {
        canonical: String,
        legacy: Option<String>,
        reply: Box<dyn FnOnce(bool) + Send + 'static>,
    },
    Load {
        canonical: String,
        legacy: Option<String>,
        reply: CredLoadReply,
    },
    Save {
        canonical: String,
        password: Zeroizing<String>,
        reply: Box<dyn FnOnce(Result<(), String>) + Send + 'static>,
    },
    Delete {
        canonical: String,
        legacy: Option<String>,
        reply: Box<dyn FnOnce(Result<(), String>) + Send + 'static>,
    },
    DeleteAll {
        reply: Box<dyn FnOnce(Result<(), String>) + Send + 'static>,
    },
}

/// 进程级单线程 FIFO 凭据工作句柄（`Clone` 轻量共享发送端）。
#[derive(Clone)]
pub struct DeviceCredWorker {
    tx: Option<Sender<CredJob>>,
}

impl DeviceCredWorker {
    /// 启动默认 Windows DPAPI 凭据工作线程。
    pub fn spawn_default() -> Self {
        Self::with_backend(DpapiCredBackend::new(
            rc_client_core::config_paths::config_dir(),
        ))
    }

    /// 使用指定存储后端启动单线程串行 FIFO 工作线程。
    pub fn with_backend<B: CredStoreBackend>(backend: B) -> Self {
        let (tx, rx) = mpsc::channel::<CredJob>();
        let spawned = std::thread::Builder::new()
            .name("rc-ui-device-cred".to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    match job {
                        CredJob::Has {
                            canonical,
                            legacy,
                            reply,
                        } => {
                            let ok = backend.has(&canonical, legacy.as_deref());
                            reply(ok);
                        }
                        CredJob::Load {
                            canonical,
                            legacy,
                            reply,
                        } => {
                            let res = backend.load(&canonical, legacy.as_deref());
                            reply(res);
                        }
                        CredJob::Save {
                            canonical,
                            password,
                            reply,
                        } => {
                            let res = backend.save(&canonical, &password);
                            drop(password);
                            reply(res);
                        }
                        CredJob::Delete {
                            canonical,
                            legacy,
                            reply,
                        } => {
                            let res = backend.delete(&canonical, legacy.as_deref());
                            reply(res);
                        }
                        CredJob::DeleteAll { reply } => {
                            let res = backend.delete_all();
                            reply(res);
                        }
                    }
                }
            });
        match spawned {
            Ok(_) => Self { tx: Some(tx) },
            Err(err) => {
                tracing::error!("[device-cred] 启动凭据工作线程失败：{err}");
                Self { tx: None }
            }
        }
    }

    /// 归一化设备键并生成 `(canonical, legacy_fallback)` 键对。
    pub fn resolve_keys(
        device_key: &str,
        relay_target_id: Option<&str>,
    ) -> Option<(String, Option<String>)> {
        let canonical = canonical_device_cred_key(device_key, relay_target_id)?;
        let legacy = legacy_fallback_cred_key(device_key, &canonical);
        Some((canonical, legacy))
    }

    /// 异步检查是否存在已保存密码（兼容历史回退键）。
    pub fn has<F>(&self, device_key: &str, relay_target_id: Option<&str>, reply: F)
    where
        F: FnOnce(bool) + Send + 'static,
    {
        let Some((canonical, legacy)) = Self::resolve_keys(device_key, relay_target_id) else {
            reply(false);
            return;
        };
        let Some(tx) = self.tx.as_ref() else {
            reply(false);
            return;
        };
        if let Err(mpsc::SendError(CredJob::Has { reply, .. })) = tx.send(CredJob::Has {
            canonical,
            legacy,
            reply: Box::new(reply),
        }) {
            reply(false);
        }
    }

    /// 异步读取已保存密码（兼容历史回退键）。
    pub fn load<F>(&self, device_key: &str, relay_target_id: Option<&str>, reply: F)
    where
        F: FnOnce(Result<Option<Zeroizing<String>>, String>) + Send + 'static,
    {
        let Some((canonical, legacy)) = Self::resolve_keys(device_key, relay_target_id) else {
            reply(Ok(None));
            return;
        };
        let Some(tx) = self.tx.as_ref() else {
            reply(Err("凭据后台工作线程不可用".to_string()));
            return;
        };
        if let Err(mpsc::SendError(CredJob::Load { reply, .. })) = tx.send(CredJob::Load {
            canonical,
            legacy,
            reply: Box::new(reply),
        }) {
            reply(Err("凭据后台工作线程不可用".to_string()));
        }
    }

    /// 异步保存密码到规范设备键（覆盖旧密文）。
    pub fn save<F>(
        &self,
        device_key: &str,
        relay_target_id: Option<&str>,
        password: Zeroizing<String>,
        reply: F,
    ) where
        F: FnOnce(Result<(), String>) + Send + 'static,
    {
        let Some((canonical, _)) = Self::resolve_keys(device_key, relay_target_id) else {
            reply(Err("设备标识无效".to_string()));
            return;
        };
        let Some(tx) = self.tx.as_ref() else {
            reply(Err("凭据后台工作线程不可用".to_string()));
            return;
        };
        if let Err(mpsc::SendError(CredJob::Save { reply, .. })) = tx.send(CredJob::Save {
            canonical,
            password,
            reply: Box::new(reply),
        }) {
            reply(Err("凭据后台工作线程不可用".to_string()));
        }
    }

    /// 异步删除规范设备键及历史回退键对应的已保存密码。
    pub fn delete<F>(&self, device_key: &str, relay_target_id: Option<&str>, reply: F)
    where
        F: FnOnce(Result<(), String>) + Send + 'static,
    {
        let Some((canonical, legacy)) = Self::resolve_keys(device_key, relay_target_id) else {
            reply(Ok(()));
            return;
        };
        let Some(tx) = self.tx.as_ref() else {
            reply(Err("凭据后台工作线程不可用".to_string()));
            return;
        };
        if let Err(mpsc::SendError(CredJob::Delete { reply, .. })) = tx.send(CredJob::Delete {
            canonical,
            legacy,
            reply: Box::new(reply),
        }) {
            reply(Err("凭据后台工作线程不可用".to_string()));
        }
    }

    /// 异步清空本机所有已保存的设备系统密码。
    pub fn delete_all<F>(&self, reply: F)
    where
        F: FnOnce(Result<(), String>) + Send + 'static,
    {
        let Some(tx) = self.tx.as_ref() else {
            reply(Err("凭据后台工作线程不可用".to_string()));
            return;
        };
        if let Err(mpsc::SendError(CredJob::DeleteAll { reply })) = tx.send(CredJob::DeleteAll {
            reply: Box::new(reply),
        }) {
            reply(Err("凭据后台工作线程不可用".to_string()));
        }
    }
}

#[cfg(test)]
#[path = "device_cred_worker_tests.rs"]
mod tests;
