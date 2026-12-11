//! 为 `rc-daemon.exe` 嵌入 `PerMonitorV2` DPI 清单（复用 `crates/rc-ui/app.manifest`）。
//!
//! Session N `desktop-helper` 在高 DPI（125%/150%/200%）缩放屏上调用 `GetSystemMetrics`
//! 与 `SendInput` 时必须与主界面和被控进程共享同一套物理像素坐标系，彻底杜绝坐标偏移。

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("缺少 CARGO_MANIFEST_DIR"));
    let manifest = manifest_dir
        .parent()
        .map(|p| p.join("rc-ui").join("app.manifest"))
        .expect("rc-daemon 应位于 workspace 的 crates 目录下");
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_ENV");

    let posix = |p: &Path| p.to_string_lossy().replace('\\', "/");
    match env::var("CARGO_CFG_TARGET_ENV").as_deref() {
        Ok("msvc") => {
            println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
            println!(
                "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
                manifest.display()
            );
        }
        Ok("gnu") => {
            let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("缺少 OUT_DIR"));
            let rc_path = out_dir.join("daemon.rc");
            let obj_path = out_dir.join("daemon_resources.o");
            fs::write(&rc_path, format!("1 24 \"{}\"\n", posix(&manifest)))
                .expect("写入清单资源脚本失败");
            let status = Command::new("windres")
                .args(["-O", "coff", "-i"])
                .arg(&rc_path)
                .arg("-o")
                .arg(&obj_path)
                .status()
                .expect("调用 windres 失败");
            assert!(status.success(), "windres 编译清单资源失败");
            println!("cargo:rustc-link-arg-bins={}", obj_path.display());
        }
        _ => {}
    }
}
