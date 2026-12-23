//! VeilLock 入口：
//! - 正常双击运行：默认管理员权限启动，自动继承旧版 PrivacyCuaLock 密码配置，打开现代深色主控界面并常驻系统托盘。
//! - 命令行支持 `--self-test`（验证当前 Windows 的 WDA_EXCLUDEFROMCAPTURE 截屏穿透与点击穿透）。

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod aa_draw;
mod autostart;
mod config;
mod crypto;
mod diag;
mod display_session;
mod input_hook;
mod keyboard_filter;
mod main_window;
mod messages;
mod notice_dialog;
mod overlay;
mod password_dialog;
mod self_test;
mod shell_flyout;
mod theme;
mod tray;
mod uiaccess;
mod unlock_state;
mod updater;
mod virtual_display;
mod win_l_takeover;
mod win_util;

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, PostMessageW, RegisterWindowMessageW,
};

use crate::autostart::has_start_minimized_arg;
use crate::config::{
    AppConfig, AppTheme, default_config_path, legacy_config_path, load_or_migrate_config,
    save_config,
};
use crate::crypto::zeroize_bytes;
use crate::password_dialog::prompt_initial_password;
use crate::self_test::run_live_capture_and_clickthrough_self_test;
use crate::theme::{resolve_effective_theme, set_active_ui_theme};
use crate::tray::{SHOW_MAIN_WINDOW_MSG_NAME, run_tray_app};
use crate::win_util::{
    enable_dpi_awareness, is_elevated, relaunch_as_admin, show_error_box, to_wide,
};

const SINGLE_INSTANCE_MUTEX: &str = "Local\\VeilLock_SingleInstance_v1";

struct MutexGuard(HANDLE);

impl Drop for MutexGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
            self.0 = null_mut();
        }
    }
}

fn acquire_single_instance() -> Result<Option<MutexGuard>, String> {
    let name = to_wide(SINGLE_INSTANCE_MUTEX);
    let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
    if handle.is_null() {
        return Err("创建单实例互斥锁失败".to_string());
    }
    let already_exists = unsafe { GetLastError() == ERROR_ALREADY_EXISTS };
    if already_exists {
        unsafe {
            CloseHandle(handle);
        }
        return Ok(None);
    }
    Ok(Some(MutexGuard(handle)))
}

fn notify_existing_instance_show_main() {
    let msg_name = to_wide(SHOW_MAIN_WINDOW_MSG_NAME);
    unsafe {
        let msg = RegisterWindowMessageW(msg_name.as_ptr());
        if msg != 0 {
            let _ = PostMessageW(HWND_BROADCAST, msg, 0, 0);
        }
    }
}

fn main() {
    enable_dpi_awareness();
    diag::init();

    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--restore-display") {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
        display_session::cleanup_legacy_dwm_mode_change_policy();
        let res = display_session::recover_display_if_needed();
        display_session::teardown_warm_vdd(true);
        match res {
            Ok(true) => println!("已恢复原有显示拓扑与窗口位置。"),
            Ok(false) => println!("未检测到待恢复的显示快照。"),
            Err(err) => {
                diag::flush();
                eprintln!("恢复显示配置失败: {err}");
                std::process::exit(1);
            }
        }
        diag::flush();
        return;
    }
    if args.iter().any(|a| a == "--setup-vdd") {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
        let enable_mode = !args.iter().any(|a| a == "--disable");
        if let Ok(cfg_path) = default_config_path() {
            let _ = config::set_config_virtual_display_mode_if_exists(&cfg_path, enable_mode);
        }
        display_session::cleanup_legacy_dwm_mode_change_policy();
        display_session::teardown_warm_vdd(true);
        if !enable_mode {
            println!("已关闭虚拟屏扩展模式。");
            diag::flush();
            return;
        }
        let outcome = match virtual_display::query_mtt_vdd_status() {
            virtual_display::VirtualDisplayDriverStatus::InstalledReady { .. } => Ok(()),
            virtual_display::VirtualDisplayDriverStatus::InstalledDisabled { .. } => {
                virtual_display::enable_mtt_vdd_device()
            }
            virtual_display::VirtualDisplayDriverStatus::NotInstalled => {
                virtual_display::install_mtt_vdd_driver()
            }
        };
        match outcome {
            Ok(()) => {
                println!("MttVDD 虚拟显示器驱动已就绪。");
                diag::flush();
            }
            Err(err) => {
                eprintln!("MttVDD 虚拟显示器驱动配置未完成: {err}");
                diag::flush();
                std::process::exit(1);
            }
        }
        return;
    }
    if args.iter().any(|a| a == "--self-test") {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
        match run_live_capture_and_clickthrough_self_test() {
            Ok(report) => {
                println!("{}", report.summary_text());
                if !report.all_passed() {
                    std::process::exit(2);
                }
            }
            Err(err) => {
                eprintln!("自检执行失败: {err}");
                std::process::exit(1);
            }
        }
        return;
    }

    if !is_elevated() && !args.iter().any(|a| a == "--no-elevate") {
        match relaunch_as_admin() {
            Ok(()) => return,
            Err(err) => {
                show_error_box(
                    null_mut(),
                    "需要管理员权限",
                    &format!(
                        "{err}\n\n请授予管理员权限，以确保锁屏能彻底拦截切换窗口快捷键并覆盖高权限窗口与任务栏。"
                    ),
                );
                return;
            }
        }
    }

    match uiaccess::ensure_uiaccess_relaunch_if_needed(&args, SINGLE_INSTANCE_MUTEX) {
        Ok(true) => return,
        Ok(false) => {}
        Err(err) => {
            diag::log(&format!(
                "uiaccess relaunch skipped (fallback to desktop band): {err}"
            ));
        }
    }

    let _instance_guard = match acquire_single_instance() {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            notify_existing_instance_show_main();
            return;
        }
        Err(err) => {
            show_error_box(null_mut(), "启动失败", &err);
            return;
        }
    };

    let config_path = match default_config_path() {
        Ok(p) => p,
        Err(err) => {
            show_error_box(null_mut(), "无法定位配置路径", &err);
            return;
        }
    };
    let legacy_path = legacy_config_path();

    let start_minimized = has_start_minimized_arg(&args);
    let config = match load_or_migrate_config(&config_path, legacy_path.as_deref()) {
        Ok(Some(cfg)) => {
            set_active_ui_theme(resolve_effective_theme(
                cfg.app_theme,
                cfg.follow_system_theme,
            ));
            cfg
        }
        Ok(None) => {
            let initial_theme = resolve_effective_theme(AppTheme::Dark, true);
            set_active_ui_theme(initial_theme);
            match prompt_initial_password(initial_theme) {
                Ok(Some(mut pwd)) => {
                    let res = AppConfig::from_new_password(&pwd)
                        .and_then(|cfg| save_config(&config_path, &cfg).map(|()| cfg));
                    unsafe {
                        zeroize_bytes(pwd.as_bytes_mut());
                    }
                    match res {
                        Ok(cfg) => cfg,
                        Err(err) => {
                            show_error_box(null_mut(), "保存密码配置失败", &err);
                            return;
                        }
                    }
                }
                Ok(None) => return,
                Err(err) => {
                    show_error_box(null_mut(), "初始化密码失败", &err);
                    return;
                }
            }
        }
        Err(err) => {
            show_error_box(
                null_mut(),
                "配置文件已损坏",
                &format!(
                    "{err}\n\n为确保安全不会绕过密码保护。请修复或删除配置文件后重启：\n{}",
                    config_path.display()
                ),
            );
            return;
        }
    };

    if let Err(err) = run_tray_app(config_path, config, start_minimized) {
        show_error_box(null_mut(), "运行异常", &err);
    }
}
