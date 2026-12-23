//! `UIAccess` 最高窗口段（`ZBID_UIACCESS = 2`）提权与建窗支持模块：
//! - Windows 11 中普通置顶窗口（`HWND_TOPMOST`）位于 `ZBID_DESKTOP (1)`，低于开始菜单（`ZBID_IMMERSIVE_MOGO = 6`）、
//!   通知/控制中心（`ZBID_IMMERSIVE_NOTIFICATION = 4`）与置顶任务管理器（`ZBID_SYSTEM_TOOLS = 16`）。
//! - 若通过 `SetDisplayConfig` 切换虚拟主屏来规避开始菜单泄露，每次切屏都会触发 Win11 `uDWM.dll` 约 1.5s 收缩动画
//!   （或禁用动画后的 2~3s 跨显卡交换链黑屏）以及全桌面窗口搬迁闪烁。
//! - 本模块参考 RustDesk 隐私屏验证方案（`TokenUIAccess = 1` + `CreateWindowInBand(..., ZBID_UIACCESS)`），
//!   在已具备管理员权限时通过同会话 `winlogon.exe` 的 `SeTcbPrivilege` 为当前用户主令牌打上 `TokenUIAccess = 1` 标记并自重启一次，
//!   无需商业 EV 签名证书、无需向系统进程注入 DLL，即可在不调用 `SetDisplayConfig`、不移动任何业务窗口的前提下，
//!   将隐私锁屏遮罩置于全系统最高层 `ZBID_UIACCESS (2)`，同时配合 `WDA_EXCLUDEFROMCAPTURE` 让远程桌面与 AI CUA 正常穿透操控。

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{CloseHandle, FALSE, HANDLE, HWND, LUID, TRUE};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, GetTokenInformation, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
    PRIVILEGE_SET, PrivilegeCheck, RevertToSelf, SecurityAnonymous, SecurityImpersonation,
    SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
    TOKEN_IMPERSONATE, TOKEN_QUERY, TokenImpersonation, TokenPrimary, TokenSessionId,
    TokenUIAccess,
};
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Environment::GetCommandLineW;
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleW, GetProcAddress,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessAsUserW, GetCurrentProcess, OpenMutexW, OpenProcess, OpenProcessToken,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW, SetThreadToken,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ChangeWindowMessageFilterEx, CreateWindowExW, HMENU, MSGFLT_ALLOW,
};

use crate::win_util::{is_elevated, to_wide};

pub const ZBID_DESKTOP: u32 = 1;
pub const ZBID_UIACCESS: u32 = 2;

const PRIVILEGE_SET_ALL_NECESSARY: u32 = 1;
const UIACCESS_ATTEMPTED_FLAG: &str = "--uiaccess-attempted";

type CreateWindowInBandFn = unsafe extern "system" fn(
    dw_ex_style: u32,
    lp_class_name: *const u16,
    lp_window_name: *const u16,
    dw_style: u32,
    x: i32,
    y: i32,
    n_width: i32,
    n_height: i32,
    h_wnd_parent: HWND,
    h_menu: HMENU,
    h_instance: *mut c_void,
    lp_param: *const c_void,
    dw_band: u32,
) -> HWND;

type GetWindowBandFn = unsafe extern "system" fn(h_wnd: HWND, pdw_band: *mut u32) -> i32;

struct User32BandApis {
    create_window_in_band: Option<CreateWindowInBandFn>,
    get_window_band: Option<GetWindowBandFn>,
}

static BAND_APIS: OnceLock<User32BandApis> = OnceLock::new();

fn band_apis() -> &'static User32BandApis {
    BAND_APIS.get_or_init(|| unsafe {
        let user32_name = to_wide("user32.dll");
        let hmod = GetModuleHandleW(user32_name.as_ptr());
        if hmod.is_null() {
            return User32BandApis {
                create_window_in_band: None,
                get_window_band: None,
            };
        }
        let create_ptr = GetProcAddress(hmod, c"CreateWindowInBand".as_ptr().cast());
        let get_ptr = GetProcAddress(hmod, c"GetWindowBand".as_ptr().cast());
        User32BandApis {
            create_window_in_band: create_ptr.map(|f| {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateWindowInBandFn>(f)
            }),
            get_window_band: get_ptr.map(|f| {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, GetWindowBandFn>(f)
            }),
        }
    })
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = null_mut();
        }
    }
}

struct RevertImpersonationGuard;

impl Drop for RevertImpersonationGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = RevertToSelf();
        }
    }
}

/// 检测当前进程令牌是否已具备 `TokenUIAccess = 1`。
pub fn has_uiaccess_token() -> bool {
    let mut token: HANDLE = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let _guard = HandleGuard(token);
    let mut flag: u32 = 0;
    let mut ret_len: u32 = 0;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUIAccess,
            (&mut flag as *mut u32).cast(),
            size_of::<u32>() as u32,
            &mut ret_len,
        )
    };
    ok != 0 && flag != 0
}

fn should_skip_uiaccess_relaunch_for_args(args: &[String]) -> bool {
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--no-elevate"
                | "--uiaccess-attempted"
                | "--restore-display"
                | "--setup-vdd"
                | "--self-test"
        )
    })
}

fn is_mutex_already_held(mutex_name: &str) -> bool {
    let wide = to_wide(mutex_name);
    let h = unsafe { OpenMutexW(SYNCHRONIZE, FALSE, wide.as_ptr()) };
    if h.is_null() {
        false
    } else {
        unsafe {
            let _ = CloseHandle(h);
        }
        true
    }
}

fn query_token_session_id(token: HANDLE) -> Result<u32, String> {
    let mut session_id: u32 = 0;
    let mut ret_len: u32 = 0;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenSessionId,
            (&mut session_id as *mut u32).cast(),
            size_of::<u32>() as u32,
            &mut ret_len,
        )
    };
    if ok == 0 {
        return Err("查询当前进程 TokenSessionId 失败".to_string());
    }
    Ok(session_id)
}

fn duplicate_same_session_winlogon_token(target_session_id: u32) -> Result<HandleGuard, String> {
    let priv_name = to_wide("SeTcbPrivilege");
    let mut tcb_luid = LUID {
        LowPart: 0,
        HighPart: 0,
    };
    if unsafe { LookupPrivilegeValueW(null(), priv_name.as_ptr(), &mut tcb_luid) } == 0 {
        return Err("LookupPrivilegeValueW(SeTcbPrivilege) 失败".to_string());
    }
    let mut priv_set = PRIVILEGE_SET {
        PrivilegeCount: 1,
        Control: PRIVILEGE_SET_ALL_NECESSARY,
        Privilege: [LUID_AND_ATTRIBUTES {
            Luid: tcb_luid,
            Attributes: 0,
        }],
    };

    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap.is_null() || snap == (-1isize as HANDLE) {
        return Err("CreateToolhelp32Snapshot 失败".to_string());
    }
    let _snap_guard = HandleGuard(snap);

    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
    if unsafe { Process32FirstW(snap, &mut entry) } == 0 {
        return Err("枚举系统进程列表失败".to_string());
    }

    loop {
        let end = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        let exe_name = String::from_utf16_lossy(&entry.szExeFile[..end]);
        if exe_name.eq_ignore_ascii_case("winlogon.exe") {
            let h_proc = unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION,
                    FALSE,
                    entry.th32ProcessID,
                )
            };
            if !h_proc.is_null() {
                let _proc_guard = HandleGuard(h_proc);
                let mut h_tok: HANDLE = null_mut();
                if unsafe { OpenProcessToken(h_proc, TOKEN_QUERY | TOKEN_DUPLICATE, &mut h_tok) }
                    != 0
                {
                    let _tok_guard = HandleGuard(h_tok);
                    let mut has_tcb: i32 = 0;
                    if query_token_session_id(h_tok).ok() == Some(target_session_id)
                        && unsafe { PrivilegeCheck(h_tok, &mut priv_set, &mut has_tcb) } != 0
                        && has_tcb != 0
                    {
                        let mut dup_imp: HANDLE = null_mut();
                        if unsafe {
                            DuplicateTokenEx(
                                h_tok,
                                TOKEN_IMPERSONATE,
                                null(),
                                SecurityImpersonation,
                                TokenImpersonation,
                                &mut dup_imp,
                            )
                        } != 0
                        {
                            return Ok(HandleGuard(dup_imp));
                        }
                    }
                }
            }
        }
        if unsafe { Process32NextW(snap, &mut entry) } == 0 {
            break;
        }
    }

    Err(format!(
        "未在当前会话（session={target_session_id}）找到可用的 winlogon.exe 令牌"
    ))
}

fn current_exe_wide() -> Result<Vec<u16>, String> {
    let mut buf = vec![0u16; 1024];
    let len = unsafe { GetModuleFileNameW(null_mut(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 || len as usize >= buf.len() {
        return Err("GetModuleFileNameW 获取当前可执行文件路径失败".to_string());
    }
    buf.truncate(len as usize);
    buf.push(0);
    Ok(buf)
}

fn build_relaunch_command_line() -> Result<Vec<u16>, String> {
    let raw_ptr = unsafe { GetCommandLineW() };
    if raw_ptr.is_null() {
        return Err("GetCommandLineW 返回空指针".to_string());
    }
    let mut len = 0usize;
    unsafe {
        while *raw_ptr.add(len) != 0 {
            len += 1;
        }
    }
    let base = unsafe { std::slice::from_raw_parts(raw_ptr, len) };
    let suffix = to_wide(&format!(" {UIACCESS_ATTEMPTED_FLAG}"));
    let mut out = Vec::with_capacity(base.len() + suffix.len());
    out.extend_from_slice(base);
    out.extend_from_slice(&suffix);
    Ok(out)
}

/// 若当前进程已提权为管理员但尚未持有 `TokenUIAccess = 1`，则自动复制同会话 `winlogon.exe` 权限为自身令牌打上
/// `TokenUIAccess = 1` 并拉起新实例：返回 `Ok(true)` 表示子进程已启动、当前引导进程应立即退出。
pub fn ensure_uiaccess_relaunch_if_needed(
    args: &[String],
    single_instance_mutex: &str,
) -> Result<bool, String> {
    if has_uiaccess_token() {
        crate::diag::log("uiaccess: active (TokenUIAccess=1)");
        return Ok(false);
    }
    if !is_elevated() || should_skip_uiaccess_relaunch_for_args(args) {
        return Ok(false);
    }
    // 若已有常驻托盘实例运行，无需二次提权，直接交由后续单实例逻辑唤醒主界面即可
    if is_mutex_already_held(single_instance_mutex) {
        return Ok(false);
    }

    let mut self_tok: HANDLE = null_mut();
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_DUPLICATE,
            &mut self_tok,
        )
    } == 0
    {
        return Err("OpenProcessToken(self) 失败".to_string());
    }
    let self_tok_guard = HandleGuard(self_tok);
    let session_id = query_token_session_id(self_tok_guard.0)?;
    let system_imp = duplicate_same_session_winlogon_token(session_id)?;

    if unsafe { SetThreadToken(null(), system_imp.0) } == 0 {
        return Err("SetThreadToken(winlogon) 失败".to_string());
    }
    let revert_guard = RevertImpersonationGuard;

    let mut ui_tok: HANDLE = null_mut();
    let dup_ok = unsafe {
        DuplicateTokenEx(
            self_tok_guard.0,
            TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT,
            null(),
            SecurityAnonymous,
            TokenPrimary,
            &mut ui_tok,
        )
    };
    if dup_ok == 0 {
        return Err("DuplicateTokenEx(TokenPrimary) 失败".to_string());
    }
    let ui_tok_guard = HandleGuard(ui_tok);

    let ui_flag: u32 = TRUE as u32;
    let set_ok = unsafe {
        SetTokenInformation(
            ui_tok_guard.0,
            TokenUIAccess,
            (&ui_flag as *const u32).cast(),
            size_of::<u32>() as u32,
        )
    };
    drop(revert_guard);
    if set_ok == 0 {
        return Err("SetTokenInformation(TokenUIAccess=1) 失败".to_string());
    }

    let exe_w = current_exe_wide()?;
    let mut cmd_w = build_relaunch_command_line()?;
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let spawned = unsafe {
        CreateProcessAsUserW(
            ui_tok_guard.0,
            exe_w.as_ptr(),
            cmd_w.as_mut_ptr(),
            null(),
            null(),
            FALSE,
            0,
            null(),
            null(),
            &si,
            &mut pi,
        )
    };
    if spawned == 0 {
        return Err("CreateProcessAsUserW 启动 UIAccess 实例失败".to_string());
    }
    let child_pid = pi.dwProcessId;
    unsafe {
        if !pi.hThread.is_null() {
            let _ = CloseHandle(pi.hThread);
        }
        if !pi.hProcess.is_null() {
            let _ = CloseHandle(pi.hProcess);
        }
    }
    crate::diag::log(&format!(
        "uiaccess: relaunched child_pid={child_pid} with TokenUIAccess=1"
    ));
    crate::diag::flush();
    Ok(true)
}

/// 查询窗口实际所处的 Windows Z-Order Band（失败时回退报告 `ZBID_DESKTOP = 1`）。
pub fn query_window_band(hwnd: HWND) -> u32 {
    if hwnd.is_null() {
        return ZBID_DESKTOP;
    }
    if let Some(get_band) = band_apis().get_window_band {
        let mut band: u32 = ZBID_DESKTOP;
        if unsafe { get_band(hwnd, &mut band) } != 0 && band != 0 {
            return band;
        }
    }
    ZBID_DESKTOP
}

/// 优先在 `ZBID_UIACCESS (2)` 最高窗口段创建隐私遮罩；若当前未持有 `UIAccess` 令牌（如非提权单测）则自动回退 `CreateWindowExW`。
#[allow(clippy::too_many_arguments)]
pub fn create_window_in_uiaccess_band(
    ex_style: u32,
    class_name: *const u16,
    window_name: *const u16,
    style: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    hinstance: *mut c_void,
) -> (HWND, u32) {
    if has_uiaccess_token()
        && let Some(create_in_band) = band_apis().create_window_in_band
    {
        let hwnd = unsafe {
            create_in_band(
                ex_style,
                class_name,
                window_name,
                style,
                x,
                y,
                width,
                height,
                null_mut(),
                null_mut(),
                hinstance,
                null(),
                ZBID_UIACCESS,
            )
        };
        if !hwnd.is_null() {
            return (hwnd, query_window_band(hwnd));
        }
    }

    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class_name,
            window_name,
            style,
            x,
            y,
            width,
            height,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        )
    };
    let band = query_window_band(hwnd);
    (hwnd, band)
}

/// 为 `UIAccess` 宿主窗口显式放行来自 `explorer.exe`（Medium IL）与普通提权实例的窗口消息（托盘点击、`TaskbarCreated`、单实例唤醒）。
pub fn allow_uipi_messages(hwnd: HWND, messages: &[u32]) {
    if hwnd.is_null() {
        return;
    }
    for &msg in messages {
        if msg != 0 {
            unsafe {
                let _ = ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, null_mut());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyWindow, WS_POPUP};

    #[test]
    fn relaunch_guard_skips_cli_and_attempted_flags() {
        assert!(should_skip_uiaccess_relaunch_for_args(&[
            "veillock.exe".to_string(),
            "--uiaccess-attempted".to_string()
        ]));
        assert!(should_skip_uiaccess_relaunch_for_args(&[
            "veillock.exe".to_string(),
            "--setup-vdd".to_string()
        ]));
        assert!(should_skip_uiaccess_relaunch_for_args(&[
            "veillock.exe".to_string(),
            "--restore-display".to_string()
        ]));
        assert!(should_skip_uiaccess_relaunch_for_args(&[
            "veillock.exe".to_string(),
            "--self-test".to_string()
        ]));
        assert!(should_skip_uiaccess_relaunch_for_args(&[
            "veillock.exe".to_string(),
            "--no-elevate".to_string()
        ]));
        assert!(!should_skip_uiaccess_relaunch_for_args(&[
            "veillock.exe".to_string(),
            "--minimized".to_string()
        ]));
    }

    #[test]
    fn user32_band_exports_resolve_and_desktop_window_reports_band() {
        let apis = band_apis();
        assert!(
            apis.create_window_in_band.is_some(),
            "user32!CreateWindowInBand should resolve on Windows 10/11"
        );
        assert!(
            apis.get_window_band.is_some(),
            "user32!GetWindowBand should resolve on Windows 10/11"
        );
        let cls = to_wide("STATIC");
        let title = to_wide("");
        let hinst = unsafe { GetModuleHandleW(null()) };
        let (hwnd, band) = create_window_in_uiaccess_band(
            0,
            cls.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            10,
            10,
            hinst,
        );
        assert!(!hwnd.is_null());
        assert!(band == ZBID_DESKTOP || band == ZBID_UIACCESS);
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}
