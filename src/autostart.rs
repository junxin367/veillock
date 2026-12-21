//! 管理员权限程序免 UAC 开机自动启动管理（基于 Windows 任务计划程序 `schtasks.exe`）。
//! - 普通注册表 `Run` 项会被 UAC 拦截无法自启；
//! - 使用 `/SC ONLOGON /RL HIGHEST` 并附加 `--minimized`，实现开机登录后免弹窗静默驻留托盘。

use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const AUTOSTART_TASK_NAME: &str = "VeilLock";
pub const START_MINIMIZED_ARG: &str = "--minimized";

/// 判断命令行参数是否包含静默启动标识 `--minimized`。
pub fn has_start_minimized_arg(args: &[String]) -> bool {
    args.iter()
        .any(|a| a.eq_ignore_ascii_case(START_MINIMIZED_ARG))
}

/// 构造任务计划程序的执行命令字符串（带双引号路径与 `--minimized`）。
pub fn build_task_run_command(exe_path: &Path) -> String {
    format!("\"{}\" {}", exe_path.display(), START_MINIMIZED_ARG)
}

/// 构造创建开机自启任务的 `schtasks.exe` 参数列表。
pub fn build_create_task_args(exe_path: &Path) -> Vec<String> {
    vec![
        "/Create".to_string(),
        "/TN".to_string(),
        AUTOSTART_TASK_NAME.to_string(),
        "/SC".to_string(),
        "ONLOGON".to_string(),
        "/RL".to_string(),
        "HIGHEST".to_string(),
        "/TR".to_string(),
        build_task_run_command(exe_path),
        "/F".to_string(),
    ]
}

/// 构造删除开机自启任务的 `schtasks.exe` 参数列表。
pub fn build_delete_task_args() -> Vec<String> {
    vec![
        "/Delete".to_string(),
        "/TN".to_string(),
        AUTOSTART_TASK_NAME.to_string(),
        "/F".to_string(),
    ]
}

/// 查询 `VeilLock` 开机自动启动任务是否存在。
pub fn is_autostart_enabled() -> bool {
    Command::new("schtasks.exe")
        .args(["/Query", "/TN", AUTOSTART_TASK_NAME])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// 开启或关闭 `VeilLock` 开机自动启动（指向当前可执行文件）。
pub fn set_autostart_enabled(enable: bool) -> Result<(), String> {
    if enable {
        let exe_path = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径：{e}"))?;
        let args = build_create_task_args(&exe_path);
        run_schtasks(&args)
    } else {
        if !is_autostart_enabled() {
            return Ok(());
        }
        let args = build_delete_task_args();
        run_schtasks(&args)
    }
}

fn run_schtasks(args: &[String]) -> Result<(), String> {
    let output = Command::new("schtasks.exe")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("无法调用任务计划程序：{e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        if detail.is_empty() {
            Err(format!(
                "设置开机自启失败（退出码 {:?}）",
                output.status.code()
            ))
        } else {
            Err(detail)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn create_task_args_include_highest_privilege_and_minimized_flag() {
        let path = PathBuf::from(r"C:\Program Files\VeilLock\veillock.exe");
        let args = build_create_task_args(&path);
        assert!(args.contains(&"/Create".to_string()));
        assert!(args.contains(&"ONLOGON".to_string()));
        assert!(args.contains(&"HIGHEST".to_string()));
        assert!(args.contains(&format!("\"{}\" --minimized", path.display())));
    }

    #[test]
    fn minimized_arg_detection_is_case_insensitive() {
        assert!(has_start_minimized_arg(&[
            "veillock.exe".to_string(),
            "--minimized".to_string()
        ]));
        assert!(has_start_minimized_arg(&[
            "veillock.exe".to_string(),
            "--MINIMIZED".to_string()
        ]));
        assert!(!has_start_minimized_arg(&["veillock.exe".to_string()]));
    }
}
