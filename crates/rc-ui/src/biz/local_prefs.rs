//! 只属于主界面、core 的 `AppPrefs` 里没有的本地偏好。
//!
//! 定义在 `rc-appcore`（后台被控进程也要读同一份文件，比如日志设置）；这里留个同名模块，
//! 让主界面这边一直用的路径 `crate::biz::local_prefs::LocalPrefs` 不变。

pub use rc_appcore::local_prefs::*;
