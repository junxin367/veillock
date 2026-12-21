//! 方案 A：微软企业版原生内核驱动 Keyboard Filter（MsKeyboardFilter）动态联动模块。
//! - 毫秒级 Win32 SCM 查询服务状态（不拉起子进程），支持 Running / InstalledStopped / NotInstalled。
//! - 锁屏时通过 WMI (`root\standardcimv2\embedded` -> `WEKF_PredefinedKey`) 动态屏蔽
//!   `Ctrl+Alt+Del`、`Win+L` 与 `Ctrl+Shift+Esc`，并确保 `DisableKeyboardFilterForAdministrators = False`。
//! - 解锁、正常退出、系统关机及启动自检时自动解除屏蔽，防止意外断电导致系统组合键永久被锁。
//! - 不影响 AI CUA 与向日葵远程点击打开任务管理器（仅在内核键盘驱动层过滤物理组合键）。

use std::os::windows::process::CommandExt;
use std::process::Command;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QUERY_SERVICE_CONFIGW, QueryServiceConfigW,
    QueryServiceStatus, SC_MANAGER_CONNECT, SERVICE_DISABLED, SERVICE_QUERY_CONFIG,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_STATUS, StartServiceW,
};

use crate::win_util::to_wide;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const KEYBOARD_FILTER_SERVICE_NAME: &str = "MsKeyboardFilter";

/// Windows Keyboard Filter 服务状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyboardFilterStatus {
    /// `MsKeyboardFilter` 服务正在运行，可实时动态拦截 Ctrl+Alt+Del / Win+L。
    Running,
    /// 已启用组件（启动类型非 Disabled）但服务尚未运行（常见于刚开启功能尚未重启，或服务被手动停止）。
    InstalledStopped,
    /// 本机未启用 `Client-KeyboardFilter` 可选功能（含系统预置空壳服务处于 Disabled 状态，或非企业版/教育版）。
    NotInstalled,
}

impl KeyboardFilterStatus {
    pub const fn is_ready(self) -> bool {
        matches!(self, KeyboardFilterStatus::Running)
    }
}

/// 根据服务运行状态与启动类型归类 Keyboard Filter 真实状态。
/// Windows 企业版默认预置 `MsKeyboardFilter` 服务项但启动类型为 `SERVICE_DISABLED`，
/// 未启用 `Client-KeyboardFilter` 功能前必须判定为 `NotInstalled`。
pub fn classify_service_state(running: bool, start_type: Option<u32>) -> KeyboardFilterStatus {
    if running {
        return KeyboardFilterStatus::Running;
    }
    match start_type {
        Some(SERVICE_DISABLED) | None => KeyboardFilterStatus::NotInstalled,
        Some(_) => KeyboardFilterStatus::InstalledStopped,
    }
}

/// 通过 Win32 SCM 快速检测 `MsKeyboardFilter` 服务状态与启动类型（耗时 < 1ms）。
pub fn query_status() -> KeyboardFilterStatus {
    unsafe {
        let scm = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return KeyboardFilterStatus::NotInstalled;
        }
        let svc_name = to_wide(KEYBOARD_FILTER_SERVICE_NAME);
        let svc = OpenServiceW(
            scm,
            svc_name.as_ptr(),
            SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG,
        );
        if svc.is_null() {
            let _ = CloseServiceHandle(scm);
            return KeyboardFilterStatus::NotInstalled;
        }
        let mut status: SERVICE_STATUS = std::mem::zeroed();
        let running =
            QueryServiceStatus(svc, &mut status) != 0 && status.dwCurrentState == SERVICE_RUNNING;
        let start_type = if running {
            None
        } else {
            query_service_start_type(svc)
        };
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        classify_service_state(running, start_type)
    }
}

unsafe fn query_service_start_type(svc: *mut core::ffi::c_void) -> Option<u32> {
    let mut bytes_needed: u32 = 0;
    unsafe {
        let _ = QueryServiceConfigW(svc, null_mut(), 0, &mut bytes_needed);
    }
    if bytes_needed == 0 {
        return None;
    }
    let word_count = (bytes_needed as usize).div_ceil(std::mem::size_of::<u64>());
    let mut aligned_buf = vec![0u64; word_count];
    let cfg_ptr = aligned_buf.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW;
    let ok = unsafe { QueryServiceConfigW(svc, cfg_ptr, bytes_needed, &mut bytes_needed) };
    if ok == 0 {
        return None;
    }
    Some(unsafe { (*cfg_ptr).dwStartType })
}

/// 尝试直接启动 `MsKeyboardFilter` 服务（适用于组件已装好但服务被手动停止的场景）。
/// 若内核驱动尚未加载（需重启电脑）则会快速返回 `false`。
pub fn try_start_service() -> bool {
    unsafe {
        let scm = OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return false;
        }
        let svc_name = to_wide(KEYBOARD_FILTER_SERVICE_NAME);
        let svc = OpenServiceW(scm, svc_name.as_ptr(), SERVICE_START | SERVICE_QUERY_STATUS);
        if svc.is_null() {
            let _ = CloseServiceHandle(scm);
            return false;
        }
        let _ = StartServiceW(svc, 0, null());
        let deadline = Instant::now() + Duration::from_millis(2000);
        let mut started = false;
        while Instant::now() < deadline {
            let mut status: SERVICE_STATUS = std::mem::zeroed();
            if QueryServiceStatus(svc, &mut status) != 0 && status.dwCurrentState == SERVICE_RUNNING
            {
                started = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        started
    }
}

/// 构造用于启用/解除 `Ctrl+Alt+Del`、`Win+L` 与 `Shift+Ctrl+Esc` 屏蔽的 PowerShell CIM 脚本。
pub fn build_toggle_script(block: bool) -> String {
    let enabled_lit = if block { "$true" } else { "$false" };
    let admin_rule = if block {
        "$s = Get-CimInstance -Namespace $ns -ClassName WEKF_Settings -ErrorAction SilentlyContinue | Where-Object { $_.Name -eq 'DisableKeyboardFilterForAdministrators' }; \
         if ($s -and $s.Value -ne 'False') { $s | Set-CimInstance -Property @{ Value = 'False' } | Out-Null }; "
    } else {
        ""
    };
    format!(
        "$ns = 'root\\standardcimv2\\embedded'; \
         {admin_rule}\
         $targets = @('Ctrl+Alt+Del','Ctrl+Alt+Delete','Win+L','Windows+L','Shift+Ctrl+Esc','Ctrl+Shift+Esc'); \
         Get-CimInstance -Namespace $ns -ClassName WEKF_PredefinedKey -ErrorAction SilentlyContinue | \
         Where-Object {{ $targets -contains $_.Id }} | \
         ForEach-Object {{ $_ | Set-CimInstance -Property @{{ Enabled = {enabled_lit} }} | Out-Null }}"
    )
}

/// 构造启用 Windows 企业版 `Client-DeviceLockdown` + `Client-KeyboardFilter` 可选功能的脚本。
pub fn build_enable_feature_script() -> &'static str {
    "$r = Enable-WindowsOptionalFeature -Online -FeatureName Client-DeviceLockdown, Client-KeyboardFilter -All -NoRestart -ErrorAction Stop; \
     Set-Service -Name MsKeyboardFilter -StartupType Automatic -ErrorAction Stop; \
     $regPath = 'HKLM:\\SOFTWARE\\Microsoft\\Windows Embedded\\KeyboardFilter'; \
     if (Test-Path $regPath) { \
         Set-ItemProperty -Path $regPath -Name 'DisableKeyboardFilterForAdministrators' -Value 0 -ErrorAction SilentlyContinue \
     }; \
     if ($r -and -not $r.RestartNeeded) { \
         Start-Service -Name MsKeyboardFilter -ErrorAction SilentlyContinue \
     }"
}

/// 同步设置锁屏期的驱动级组合键拦截（仅当 `MsKeyboardFilter` 服务运行时执行，无黑框）。
pub fn set_system_cad_block_sync(block: bool) -> bool {
    if !query_status().is_ready() {
        return false;
    }
    run_hidden_powershell(&build_toggle_script(block)).is_ok()
}

/// 异步触发驱动级拦截开启/关闭，避免阻塞 UI 线程或锁屏首帧绘制。
pub fn set_system_cad_block_async(block: bool) {
    if !query_status().is_ready() {
        return;
    }
    let script = build_toggle_script(block);
    let _ = std::thread::Builder::new()
        .name("veillock-kbdfilter".to_string())
        .spawn(move || {
            let _ = run_hidden_powershell(&script);
        });
}

/// 一键开启 Windows 键盘筛选器组件后的生效结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnableFeatureOutcome {
    /// 组件与服务已立即运行，无需重启电脑即可直接使用。
    ReadyNow,
    /// 组件已配置完成，需要重启一次电脑加载内核驱动后生效。
    RestartRequired,
}

/// 一键启用 Windows 企业版 `Client-KeyboardFilter` 可选功能（完成后由上层弹窗提醒用户重启生效）。
pub fn enable_windows_keyboard_filter_feature() -> Result<EnableFeatureOutcome, String> {
    run_hidden_powershell(build_enable_feature_script())?;
    if query_status().is_ready() {
        Ok(EnableFeatureOutcome::ReadyNow)
    } else {
        Ok(EnableFeatureOutcome::RestartRequired)
    }
}

/// 构造系统重启命令参数。
pub const fn restart_command_args() -> &'static [&'static str] {
    &["/r", "/t", "0"]
}

/// 在用户明确确认后立即发起系统重启。
pub fn request_system_restart() -> Result<(), String> {
    let output = Command::new("shutdown.exe")
        .args(restart_command_args())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("无法调用系统重启命令：{e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.is_empty() {
            Err(format!("发起重启失败（退出码 {:?}）", output.status.code()))
        } else {
            Err(stderr)
        }
    }
}

fn run_hidden_powershell(script: &str) -> Result<(), String> {
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("无法调用 PowerShell：{e}"))?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.is_empty() {
            Err(format!("执行失败（退出码 {:?}）", output.status.code()))
        } else {
            Err(stderr)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Services::{SERVICE_AUTO_START, SERVICE_DEMAND_START};

    #[test]
    fn toggle_script_covers_cad_winl_taskmgr_and_admin_setting() {
        let on = build_toggle_script(true);
        assert!(on.contains("DisableKeyboardFilterForAdministrators"));
        assert!(on.contains("Ctrl+Alt+Del"));
        assert!(on.contains("Win+L"));
        assert!(on.contains("Shift+Ctrl+Esc"));
        assert!(on.contains("Ctrl+Shift+Esc"));
        assert!(on.contains("Enabled = $true"));

        let off = build_toggle_script(false);
        assert!(!off.contains("DisableKeyboardFilterForAdministrators"));
        assert!(off.contains("Enabled = $false"));
    }

    #[test]
    fn enable_script_includes_parent_feature_all_and_admin_setting() {
        let script = build_enable_feature_script();
        assert!(script.contains("Client-DeviceLockdown"));
        assert!(script.contains("Client-KeyboardFilter"));
        assert!(script.contains("-All"));
        assert!(script.contains("-NoRestart"));
        assert!(script.contains("StartupType Automatic"));
        assert!(script.contains("DisableKeyboardFilterForAdministrators"));
    }

    #[test]
    fn classify_service_state_treats_disabled_stub_as_not_installed() {
        assert_eq!(
            classify_service_state(true, Some(SERVICE_AUTO_START)),
            KeyboardFilterStatus::Running
        );
        assert_eq!(
            classify_service_state(false, Some(SERVICE_DISABLED)),
            KeyboardFilterStatus::NotInstalled
        );
        assert_eq!(
            classify_service_state(false, None),
            KeyboardFilterStatus::NotInstalled
        );
        assert_eq!(
            classify_service_state(false, Some(SERVICE_AUTO_START)),
            KeyboardFilterStatus::InstalledStopped
        );
        assert_eq!(
            classify_service_state(false, Some(SERVICE_DEMAND_START)),
            KeyboardFilterStatus::InstalledStopped
        );
    }

    #[test]
    fn ready_flag_matches_running_state_only() {
        assert!(KeyboardFilterStatus::Running.is_ready());
        assert!(!KeyboardFilterStatus::InstalledStopped.is_ready());
        assert!(!KeyboardFilterStatus::NotInstalled.is_ready());
    }

    #[test]
    fn scm_query_status_executes_without_error() {
        let _ = query_status();
    }

    #[test]
    fn restart_command_requests_immediate_reboot() {
        assert_eq!(restart_command_args(), &["/r", "/t", "0"]);
    }
}
