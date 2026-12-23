//! Windows 基础辅助能力：UTF-16 转换、DPI 感知、权限检测、图标加载、深色窗口边框与时钟格式化。

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND, MAX_PATH, SYSTEMTIME};
use windows_sys::Win32::Globalization::{CP_ACP, MultiByteToWideChar};
use windows_sys::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
use windows_sys::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_INFORMATION,
};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowThreadProcessId, HICON, ICON_BIG, ICON_SMALL, IDI_SHIELD, IDYES,
    IMAGE_ICON, LR_SHARED, LoadIconW, LoadImageW, MB_ICONERROR, MB_ICONINFORMATION,
    MB_ICONQUESTION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MessageBoxW, SW_SHOWNORMAL,
    SendMessageW, WM_SETICON,
};

/// 嵌入 PE 资源的应用图标 ID（对应 assets/app.rc 中的 `1 ICON "app.ico"`）。
pub const APP_ICON_RES_ID: usize = 1;

/// 将 Rust 字符串转为带结尾 `\0` 的 UTF-16 缓冲。
pub fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// 解码 Windows 外部子进程输出字节：优先严格按 UTF-8 解析，失败时自动回退系统本地代码页（如中文 Windows GBK/CP936），杜绝弹窗乱码。
pub fn decode_process_output(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return utf8.trim().to_string();
    }
    let len = bytes.len().min(i32::MAX as usize) as i32;
    let needed = unsafe { MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, null_mut(), 0) };
    if needed <= 0 {
        return String::from_utf8_lossy(bytes).trim().to_string();
    }
    let mut wide = vec![0u16; needed as usize];
    let written =
        unsafe { MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), needed) };
    if written <= 0 {
        return String::from_utf8_lossy(bytes).trim().to_string();
    }
    String::from_utf16_lossy(&wide[..written as usize])
        .trim()
        .to_string()
}

/// 启用 Per-Monitor V2 DPI 感知，确保高分屏下虚拟桌面坐标与物理像素一致。
pub fn enable_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// 从 PE 资源加载自定义品牌 Logo 图标（支持按目标像素尺寸选取清晰层级），缺失时回退系统盾牌。
pub fn load_app_icon(width: i32, height: i32) -> HICON {
    unsafe {
        let hinst = GetModuleHandleW(null());
        let icon = LoadImageW(
            hinst,
            APP_ICON_RES_ID as *const u16,
            IMAGE_ICON,
            width,
            height,
            LR_SHARED,
        ) as HICON;
        if !icon.is_null() {
            icon
        } else {
            LoadIconW(null_mut(), IDI_SHIELD)
        }
    }
}

/// 为原生 Win32 窗口应用 Windows 11 深色/浅色标题栏、圆角边框并绑定自定义应用图标。
pub fn apply_window_chrome(hwnd: HWND, dark_mode: bool) {
    if hwnd.is_null() {
        return;
    }
    unsafe {
        let dark: i32 = if dark_mode { 1 } else { 0 };
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            (&dark as *const i32).cast(),
            size_of::<i32>() as u32,
        );
        let corner: DWM_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&corner as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );

        let small_icon = load_app_icon(16, 16);
        let big_icon = load_app_icon(48, 48);
        if !small_icon.is_null() {
            SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, small_icon as isize);
        }
        if !big_icon.is_null() {
            SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, big_icon as isize);
        }
    }
}

/// 读取当前系统本地时间，返回 ("HH:MM", "M月D日 星期X")，用于待机时钟锁屏展示。
pub fn local_clock_strings() -> (String, String) {
    let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe {
        GetLocalTime(&mut st);
    }
    format_clock_from_parts(st.wHour, st.wMinute, st.wMonth, st.wDay, st.wDayOfWeek)
}

pub fn format_clock_from_parts(
    hour: u16,
    minute: u16,
    month: u16,
    day: u16,
    day_of_week: u16,
) -> (String, String) {
    const WEEKDAYS: [&str; 7] = [
        "星期日",
        "星期一",
        "星期二",
        "星期三",
        "星期四",
        "星期五",
        "星期六",
    ];
    let weekday = WEEKDAYS[(day_of_week as usize) % 7];
    (
        format!("{hour:02}:{minute:02}"),
        format!("{month}月{day}日 {weekday}"),
    )
}

/// 检查当前进程是否以管理员权限（Elevated）运行。
pub fn is_elevated() -> bool {
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut returned_len: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned_len,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

/// 当当前进程非管理员权限时，检测当前前台窗口是否属于更高权限（管理员）进程。
pub fn is_foreground_window_elevated() -> bool {
    if is_elevated() {
        return false;
    }
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return false;
        }
        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(fg, &mut pid);
        if pid == 0 || pid == std::process::id() {
            return false;
        }
        let h_proc = OpenProcess(PROCESS_QUERY_INFORMATION, 0, pid);
        if h_proc.is_null() {
            true
        } else {
            CloseHandle(h_proc);
            false
        }
    }
}

/// 通过 UAC 提权重启当前程序（用于覆盖管理员权限窗口与任务栏）。
pub fn relaunch_as_admin() -> Result<(), String> {
    let mut path_buf = vec![0u16; MAX_PATH as usize + 1];
    let len =
        unsafe { GetModuleFileNameW(null_mut(), path_buf.as_mut_ptr(), path_buf.len() as u32) };
    if len == 0 || len as usize >= path_buf.len() {
        return Err("无法获取当前可执行文件路径".to_string());
    }
    path_buf.truncate(len as usize + 1);
    let verb = to_wide("runas");
    let ret = unsafe {
        ShellExecuteW(
            null_mut(),
            verb.as_ptr(),
            path_buf.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if ret <= 32 {
        return Err(format!("提权启动失败或已被用户取消（错误码 {ret}）"));
    }
    Ok(())
}

/// 控制锁屏期间的系统防睡眠/防息屏状态，避免 Windows 自动进入睡眠或原生锁屏中断 CUA。
pub fn set_keep_awake(enable: bool) {
    let flags = if enable {
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    unsafe {
        SetThreadExecutionState(flags);
    }
}

pub fn show_info_box(parent: HWND, title: &str, text: &str) {
    if crate::notice_dialog::show_notice_dialog(
        parent,
        crate::notice_dialog::NoticeKind::Info,
        title,
        text,
        "我知道了",
        None,
        false,
    )
    .is_ok()
    {
        return;
    }
    let title_w = to_wide(title);
    let text_w = to_wide(text);
    unsafe {
        MessageBoxW(
            parent,
            text_w.as_ptr(),
            title_w.as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

pub fn show_error_box(parent: HWND, title: &str, text: &str) {
    if crate::notice_dialog::show_notice_dialog(
        parent,
        crate::notice_dialog::NoticeKind::Error,
        title,
        text,
        "确定",
        None,
        false,
    )
    .is_ok()
    {
        return;
    }
    let title_w = to_wide(title);
    let text_w = to_wide(text);
    unsafe {
        MessageBoxW(
            parent,
            text_w.as_ptr(),
            title_w.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

pub fn show_confirm_box_with_labels(
    parent: HWND,
    title: &str,
    text: &str,
    primary_label: &str,
    secondary_label: &str,
    topmost: bool,
) -> bool {
    if let Ok(confirmed) = crate::notice_dialog::show_notice_dialog(
        parent,
        crate::notice_dialog::NoticeKind::Confirm,
        title,
        text,
        primary_label,
        Some(secondary_label),
        topmost,
    ) {
        return confirmed;
    }
    let title_w = to_wide(title);
    let text_w = to_wide(text);
    let flags = if topmost {
        MB_YESNO | MB_ICONQUESTION | MB_TOPMOST | MB_SETFOREGROUND
    } else {
        MB_YESNO | MB_ICONQUESTION
    };
    unsafe { MessageBoxW(parent, text_w.as_ptr(), title_w.as_ptr(), flags) == IDYES }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_formatting_is_zero_padded_and_chinese_weekday() {
        let (t, d) = format_clock_from_parts(8, 5, 12, 18, 5);
        assert_eq!(t, "08:05");
        assert_eq!(d, "12月18日 星期五");
    }

    #[test]
    fn load_app_icon_returns_valid_handle() {
        let icon = load_app_icon(32, 32);
        assert!(!icon.is_null());
    }

    #[test]
    fn decode_process_output_handles_utf8_and_non_utf8_bytes_cleanly() {
        assert_eq!(decode_process_output(b""), "");
        assert_eq!(
            decode_process_output("  权限不足\r\n".as_bytes()),
            "权限不足"
        );
        let non_utf8 = [0xB4u8, 0xED, 0xCE, 0xF3];
        let decoded = decode_process_output(&non_utf8);
        assert!(!decoded.is_empty());
        assert!(!decoded.contains('\u{FFFD}'));
    }
}
