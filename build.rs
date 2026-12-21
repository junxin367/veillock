use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn find_rc_exe() -> Option<PathBuf> {
    if let Ok(output) = Command::new("where").arg("rc.exe").output()
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        if let Some(first) = stdout.lines().map(str::trim).find(|l| !l.is_empty()) {
            return Some(PathBuf::from(first));
        }
    }

    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = std::fs::read_dir(kits_bin) {
        let mut candidates: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path().join("x64").join("rc.exe"))
            .filter(|p| p.is_file())
            .collect();
        candidates.sort();
        if let Some(latest) = candidates.pop() {
            return Some(latest);
        }
    }
    None
}

fn main() {
    println!("cargo::rerun-if-changed=app.manifest");
    println!("cargo::rerun-if-changed=assets/app.rc");
    println!("cargo::rerun-if-changed=assets/app.ico");
    println!("cargo::rerun-if-changed=build.rs");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let profile = env::var("PROFILE").unwrap_or_default();

    if target_os != "windows" || target_env != "msvc" {
        return;
    }

    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set"));

    // 1. 编译应用图标资源（ID=1）并嵌入主程序 veillock.exe
    let rc_path = manifest_dir.join("assets").join("app.rc");
    if rc_path.is_file() {
        let rc_exe = find_rc_exe().expect("Windows SDK rc.exe not found; cannot embed app.ico");
        let res_path = out_dir.join("app_icon.res");
        let status = Command::new(&rc_exe)
            .arg("/nologo")
            .arg("/fo")
            .arg(&res_path)
            .arg(&rc_path)
            .status()
            .expect("failed to execute rc.exe");
        assert!(status.success(), "rc.exe failed to compile assets/app.rc");
        println!("cargo::rustc-link-arg-bin=veillock={}", res_path.display());
    }

    // 2. 正式 release 产物内嵌 requireAdministrator 清单（debug/test 保持免 UAC，保证 cargo test 顺畅运行）
    if profile == "release" {
        let manifest_path = manifest_dir.join("app.manifest");
        println!("cargo::rustc-link-arg-bin=veillock=/MANIFEST:EMBED");
        println!("cargo::rustc-link-arg-bin=veillock=/MANIFESTUAC:NO");
        println!(
            "cargo::rustc-link-arg-bin=veillock=/MANIFESTINPUT:{}",
            manifest_path.display()
        );
    }
}
